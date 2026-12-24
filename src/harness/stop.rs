//! SIGINT and SIGTERM to a cm that has a command running: the command is stopped, and what it
//! spent is still recorded.

use std::path::{Path, PathBuf};

use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::Error;

/// Once made, neither signal ends cm by itself.
pub(crate) struct Stops {
    interrupt: Signal,
    terminate: Signal,
}

impl Stops {
    pub(crate) fn listen() -> Result<Self, Error> {
        let listen = |kind, name| {
            signal(kind).map_err(|e| Error::Input(format!("cannot listen for {name}: {e}")))
        };
        Ok(Self {
            interrupt: listen(SignalKind::interrupt(), "SIGINT")?,
            terminate: listen(SignalKind::terminate(), "SIGTERM")?,
        })
    }

    pub(crate) async fn next(&mut self) -> SignalKind {
        tokio::select! {
            _ = self.interrupt.recv() => SignalKind::interrupt(),
            _ = self.terminate.recv() => SignalKind::terminate(),
        }
    }

    /// Runs `work`, which waits on a harness given `cancel`, on a thread of its own, in the
    /// caller's trace. A signal makes the file `cancel`, and the work is still waited for: its
    /// supervisor has the command to reap and its usage to read. Returns the signal too.
    pub(crate) async fn during<T: Send + 'static>(
        &mut self,
        who: &'static str,
        cancel: &Path,
        work: impl FnOnce(PathBuf) -> T + Send + 'static,
    ) -> Result<(T, Option<SignalKind>), Error> {
        let context = opentelemetry::Context::current();
        let mut task = tokio::task::spawn_blocking({
            let cancel = cancel.to_owned();
            move || {
                let _guard = context.attach();
                work(cancel)
            }
        });
        let (done, stopped) = tokio::select! {
            done = &mut task => (done, None),
            kind = self.next() => {
                if let Err(error) = std::fs::write(cancel, []) {
                    eprintln!("{who}: cannot stop the command: {}", Error::io(cancel, error));
                }
                (task.await, Some(kind))
            }
        };
        let done = done.map_err(|error| Error::Input(format!("{who} task: {error}")))?;
        Ok((done, stopped))
    }
}
