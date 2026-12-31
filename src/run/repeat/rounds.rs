//! Only the round owns the journals. Keep both locks from the client version
//! update through the last deploy, including while joining a cancelled round.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tracing::Instrument;

use super::{
    Interrupt, Notices, release,
    word::{self, Word},
};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::id::Id;
use crate::tokens;

#[derive(Default)]
struct Progress {
    releasers: BTreeMap<String, release::Releaser>,
    settled: release::Settled,
}

pub(super) struct Round {
    pub locks: (Arc<FileLock>, FileLock),
    pub settings: Vec<release::Release>,
    pub files: release::Files,
    pub table: release::Table,
    pub tick: release::Tick,
    pub elapsed: Duration,
    pub closed: Option<Vec<String>>,
}

pub(super) struct Complete {
    locks: (Arc<FileLock>, FileLock),
    warnings: BTreeMap<String, String>,
    inspected: u64,
    reports: BTreeMap<String, release::Passed>,
    settings: Vec<release::Release>,
    closed: Option<Vec<String>>,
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
        task: JoinHandle<word::Report>,
        _locks: (Arc<FileLock>, FileLock),
    },
}

#[derive(Default)]
pub(super) struct Rounds {
    progress: Progress,
    task: Task,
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
        self.progress
            .releasers
            .values()
            .any(release::Releaser::unheard)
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
                // A zero count we never reported cannot stand in for the next read.
                self.forget_tips();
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
                if complete.is_none() {
                    self.forget_tips();
                }
                complete
            }
            Err(error) => {
                tracing::warn!("cm run: release round stopped: {error}");
                None
            }
        }
    }

    pub(super) async fn collect(&mut self, word: &mut Word) -> Option<Complete> {
        if let Task::Reporting { task, .. } = &mut self.task {
            let result = task.await.unwrap_or_else(|error| {
                Err(Error::Unreachable(format!("facts report stopped: {error}")))
            });
            self.task = Task::Idle;
            word.received(result);
            return None;
        }
        self.join().await
    }

    pub(super) async fn publish(
        &mut self,
        done: Complete,
        epoch: &Id,
        notices: &mut Notices,
        word: &mut Word,
        status: &Path,
        interrupt: &mut Interrupt,
    ) -> Result<(), Error> {
        let names: Vec<_> = done.settings.iter().map(|s| s.name.as_str()).collect();
        notices.status.releases.keep(&names);
        word.keep_with_pins(&done.settings, done.warnings, done.inspected);
        for (name, passed) in done.reports {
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
        if let Some(closed) = done.closed
            && !interrupt.stopped()
        {
            self.task = Task::Reporting {
                task: word.start_report(epoch, done.settings, done.running, closed),
                _locks: done.locks,
            };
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
            locks,
            mut settings,
            mut files,
            mut table,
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
        let warnings = if control.halted() {
            BTreeMap::new()
        } else {
            table.pins.inspect(&mut settings, None, &control.cancelled)
        };
        let inspected = tokens::now();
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
            if let Some(head) = &passed.counted_zero {
                settled.counted_zero(&release.name, head.clone(), &mut table.rows, elapsed);
            }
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
            locks,
            warnings,
            inspected,
            reports,
            settings,
            closed,
            running: tick.running,
        })
    }
}
