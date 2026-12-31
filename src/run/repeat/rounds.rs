//! Only the round owns the journals. Keep both locks from the client version
//! update through the last deploy, including while joining a cancelled round.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tracing::Instrument;

use super::{
    Interrupt, Notices, Turn, named, release, wake,
    word::{self, Word},
};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::id::Id;
use crate::{spawn, tokens};

/// Cancelling a facts report signals its blocking tools to stop. Let their
/// owners reap them before checking for remaining workers or replacing cm.
pub(super) async fn reap_tools() {
    if let Err(error) = spawn::tools().wait_for(|tools| tools.is_empty()).await {
        tracing::warn!("cm run: waiting for tools: {error}");
    }
}

#[derive(Default)]
struct Progress {
    releasers: BTreeMap<String, release::Releaser>,
    settled: release::Settled,
}

pub(super) type Locks = (Arc<FileLock>, Arc<FileLock>);

pub(super) struct Round {
    pub turn: Turn,
    pub locks: Locks,
    pub settings: Vec<release::Release>,
    pub files: release::Files,
    pub table: release::Table,
    pub tick: release::Tick,
    pub elapsed: Duration,
    pub closed: Vec<String>,
}

pub(super) struct Complete {
    turn: Turn,
    locks: Locks,
    pins: Option<(BTreeMap<String, String>, u64)>,
    reports: BTreeMap<String, release::Passed>,
    table: release::Table,
    elapsed: Duration,
    settings: Vec<release::Release>,
    closed: Vec<String>,
    running: release::Version,
}

#[derive(Default)]
enum Task {
    #[default]
    Idle,
    Running {
        task: JoinHandle<(Progress, Option<Complete>)>,
        control: Arc<release::Control>,
    },
    Reporting {
        turn: Turn,
        task: JoinHandle<word::Report>,
        _locks: Locks,
    },
}

#[derive(Default)]
pub(super) struct Rounds {
    progress: Progress,
    task: Task,
    // A paid turn has its own lock and durable answer across owners. Keep
    // waiting for its journal update even while the next round owns progress.
    unheard: bool,
}

pub(super) enum Finished {
    Round(Option<Complete>),
    Facts(Turn, word::Report),
}

impl Finished {
    pub(super) fn receive(
        self,
        word: &mut Word,
        schedule: &mut wake::Schedule,
    ) -> Option<Complete> {
        match self {
            Self::Round(done) => done,
            Self::Facts(turn, result) => {
                // A pull can become claimable without generating an event.
                if turn == Turn::Maintenance && matches!(result, Ok(true)) {
                    schedule.request_dispatch();
                }
                word.received(result);
                None
            }
        }
    }
}

impl Rounds {
    pub(super) fn idle(&self) -> bool {
        matches!(self.task, Task::Idle)
    }

    pub(super) fn finished(&self) -> bool {
        match &self.task {
            Task::Idle => false,
            Task::Running { task, .. } => task.is_finished(),
            Task::Reporting { task, .. } => task.is_finished(),
        }
    }

    pub(super) fn forget_tips(&mut self) {
        self.progress.settled = release::Settled::default();
    }

    pub(super) fn asking(&self) -> bool {
        self.progress
            .releasers
            .values()
            .any(release::Releaser::asking)
    }

    pub(super) fn unheard(&self) -> bool {
        self.unheard
    }

    pub(super) fn owner(&self, dir: &Path, pass: &Arc<FileLock>) -> Result<Option<Locks>, Error> {
        Ok(named::hold_pass(dir, "release.lock")?.map(|lock| (pass.clone(), Arc::new(lock))))
    }

    pub(super) fn report(&mut self, turn: Turn, locks: Locks, task: JoinHandle<word::Report>) {
        self.task = Task::Reporting {
            turn,
            task,
            _locks: locks,
        };
    }

    pub(super) fn start(&mut self, epoch: &Id, round: Round, interrupt: &Interrupt) {
        let mut progress = std::mem::take(&mut self.progress);
        let epoch = epoch.clone();
        let control = Arc::new(release::Control::new(
            interrupt.halt_background.clone(),
            interrupt.draining(),
        ));
        let background = control.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        let context = opentelemetry::Context::current();
        let task = tokio::task::spawn_blocking(move || {
            let _logging = tracing::dispatcher::set_default(&dispatch);
            let _span = span.enter();
            let _context = context.attach();
            let complete = tokio::runtime::Handle::current().block_on(round.run(
                &epoch,
                &mut progress,
                &background,
            ));
            (progress, complete)
        });
        self.task = Task::Running { task, control };
    }

    pub(super) async fn stop(&mut self) {
        match &mut self.task {
            Task::Idle => {}
            Task::Running { control, .. } => {
                control.stop();
                self.join().await;
            }
            Task::Reporting { task, .. } => {
                task.abort();
                match task.await {
                    Ok(Err(error)) => tracing::warn!("cm run: cannot report facts: {error}"),
                    Err(error) if !error.is_cancelled() => {
                        tracing::warn!("cm run: facts report stopped: {error}")
                    }
                    _ => {}
                }
                self.task = Task::Idle;
            }
        }
    }

    // Cancellation safe: a worker exit or timer can win while we wait.
    async fn join(&mut self) -> Option<Complete> {
        let Task::Running { task, .. } = &mut self.task else {
            return None;
        };
        let result = task.await;
        self.task = Task::Idle;
        match result {
            Ok((progress, complete)) => {
                self.progress = progress;
                self.unheard = self
                    .progress
                    .releasers
                    .values()
                    .any(release::Releaser::unheard);
                complete
            }
            Err(error) => {
                tracing::warn!("cm run: release round stopped: {error}");
                None
            }
        }
    }

    pub(super) async fn collect(&mut self) -> Finished {
        if let Task::Reporting { task, turn, .. } = &mut self.task {
            let result = task.await.unwrap_or_else(|error| {
                Err(Error::Unreachable(format!("facts report stopped: {error}")))
            });
            let finished = Finished::Facts(*turn, result);
            self.task = Task::Idle;
            return finished;
        }
        Finished::Round(self.join().await)
    }

    pub(super) async fn publish(
        &mut self,
        mut done: Complete,
        epoch: &Id,
        notices: &mut Notices,
        word: &mut Word,
        status: &Path,
        interrupt: &mut Interrupt,
    ) -> Result<(), Error> {
        let names: Vec<_> = done.settings.iter().map(|s| s.name.as_str()).collect();
        notices.status.releases.keep(&names);
        if let Some((warnings, inspected)) = done.pins {
            word.keep_with_pins(&done.settings, warnings, inspected);
        }
        for (name, passed) in done.reports {
            if let Some(head) = passed.counted_zero {
                self.progress
                    .settled
                    .counted_zero(&name, head, &mut done.table.rows, done.elapsed);
            }
            if let Some((stands, observed)) = notices.status.releases.observe_at(
                &name,
                passed.row,
                passed.observed,
                passed.deployed,
            ) {
                word.passed(&name, Some(stands), passed.newest, passed.live, observed);
            }
        }
        notices.publish(status)?;
        word.say(epoch, None, interrupt, true).await;
        if !interrupt.stopped() {
            self.report(
                done.turn,
                done.locks,
                word.start_report(epoch, done.settings, done.running, done.closed),
            );
        }
        Ok(())
    }
}

impl Round {
    async fn run(
        self,
        epoch: &Id,
        progress: &mut Progress,
        control: &release::Control,
    ) -> Option<Complete> {
        let Round {
            turn,
            locks,
            mut settings,
            mut files,
            table,
            tick,
            elapsed,
            closed,
        } = self;
        let Progress { settled, releasers } = progress;
        settled.begin(
            &settings,
            (!control.halted()).then_some(&table.rows),
            elapsed,
            &control.cancelled,
        );
        let pins = (!control.halted()).then(|| {
            let warnings = table.pins.inspect(&mut settings, None, &control.cancelled);
            (warnings, tokens::now())
        });
        let mut reports = BTreeMap::new();
        let mut reads = release::Reads::new(&settings);
        while let Some(read) = reads.next(&files, settled, control).await {
            let release = read.release;
            // Keep joining queued reads, even when their answers will be discarded.
            if control.stopped() || control.draining && !files.in_flight(&release.name) {
                continue;
            }
            let passed = releasers
                .entry(release.name.clone())
                .or_default()
                .pass(control, epoch, read, &mut files)
                .instrument(tracing::info_span!("release", name = %release.name))
                .await;
            reports.insert(release.name.clone(), passed);
        }
        if control.stopped() {
            return None;
        }
        release::deploy(
            tick,
            control,
            epoch,
            &settings,
            &mut files,
            releasers,
            &mut reports,
        )
        .await;
        (!control.stopped()).then_some(Complete {
            turn,
            locks,
            pins,
            reports,
            table,
            elapsed,
            settings,
            closed,
            running: tick.running,
        })
    }
}
