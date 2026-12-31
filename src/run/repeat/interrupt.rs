//! What signals have told the loop. It looks between steps, never inside one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::error::Error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Told {
    Nothing,
    /// Start nothing new, and exit once what it started has ended.
    Drain,
    /// Exit now.
    Stop,
}

pub(in crate::run) struct Interrupt {
    interrupt: Signal,
    terminate: Signal,
    told: Told,
    pub(super) halt_background: Arc<AtomicBool>,
    _hooks: [Hook; 2],
}

// The foreground can be waiting on a reply or blocking the single-thread
// runtime in Git. Neither signal should have to wait for it to poll again
// before background work knows to stop. Tokio still handles the loop's drain.
struct Hook(signal_hook_registry::SigId);

impl Hook {
    #[allow(unsafe_code, reason = "only an atomic store in the signal handler")]
    fn install(signal: libc::c_int, halt: Arc<AtomicBool>) -> Result<Self, Error> {
        // SAFETY: The handler only stores to a live, lock-free atomic.
        unsafe {
            signal_hook_registry::register(signal, move || halt.store(true, Ordering::Relaxed))
        }
        .map(Self)
        .map_err(|e| Error::Input(format!("cannot listen for signal {signal}: {e}")))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        signal_hook_registry::unregister(self.0);
    }
}

impl Interrupt {
    pub(super) fn listen() -> Result<Self, Error> {
        let listen = |kind, name| {
            signal(kind).map_err(|e| Error::Input(format!("cannot listen for {name}: {e}")))
        };
        let halt_background = Arc::new(AtomicBool::new(false));
        Ok(Self {
            interrupt: listen(SignalKind::interrupt(), "SIGINT")?,
            terminate: listen(SignalKind::terminate(), "SIGTERM")?,
            told: Told::Nothing,
            _hooks: [
                Hook::install(libc::SIGINT, halt_background.clone())?,
                Hook::install(libc::SIGTERM, halt_background.clone())?,
            ],
            halt_background,
        })
    }

    pub(super) fn stopped(&self) -> bool {
        self.told == Told::Stop
    }

    pub(super) fn draining(&self) -> bool {
        self.told == Told::Drain
    }

    /// True once the loop is to stop now. A drain that begins doesn't cut the wait short.
    pub(super) async fn wait(&mut self, duration: Duration) -> bool {
        self.listen_for(duration, false).await
    }

    /// As [`Self::wait`], but a drain that begins ends the wait early.
    pub(super) async fn rest(&mut self, duration: Duration) -> bool {
        self.listen_for(duration, true).await
    }

    /// Whether nothing new may start: the loop is to stop now, or drains. Ask again after any
    /// slow read, just before the start it was for.
    pub(in crate::run) async fn halted(&mut self) -> bool {
        self.wait(Duration::ZERO).await || self.draining()
    }

    async fn listen_for(&mut self, duration: Duration, wake: bool) -> bool {
        if self.stopped() {
            return true;
        }
        let over = tokio::time::sleep(duration);
        tokio::pin!(over);
        loop {
            tokio::select! {
                biased;
                _ = self.interrupt.recv() => self.told = Told::Stop,
                _ = self.terminate.recv() => self.terminated(),
                () = &mut over => return false,
            }
            match self.told {
                Told::Stop => return true,
                Told::Drain if wake => return false,
                Told::Drain | Told::Nothing => {}
            }
        }
    }

    fn terminated(&mut self) {
        self.told = match self.told {
            Told::Nothing => {
                tracing::info!(
                    "cm run: draining: starting nothing new, and exiting once the work this loop \
                     started has ended. A second SIGTERM, or Ctrl-C, exits now"
                );
                Told::Drain
            }
            Told::Drain | Told::Stop => Told::Stop,
        };
    }
}
