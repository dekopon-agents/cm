//! A green push can have no floor until a client built from the same document is out.
//! The retry belongs to one source. The clock and question belong to the whole wait.

use serde::{Deserialize, Serialize};

use super::condition::Read;
use super::{
    Answer, Basis, Gh, Id, MAIN, OwnerCard, Problem, Push, RUNS_PER_COMMIT, Release, Releaser, Run,
    Store, UNSEEN, Unfloored, Uploaded, now,
};

const HOUR: u64 = 60 * 60;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Wait {
    since: u64,
    source: String,
    commit: String,
    run: u64,
    retry: Option<Retry>,
    /// Once queued, this question covers every landing until the row gets a floor.
    question: Option<Id>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Retry {
    attempt: u32,
    at: u64,
}

impl Gh<'_> {
    /// A busy commit can hide the push even on our first look. Once chosen, follow it by ID.
    fn floor_push(
        &self,
        workflow: &str,
        commit: &str,
        runs: &[Run],
        pinned: Option<&Wait>,
    ) -> Result<Option<Run>, Problem> {
        if let Some(wait) = pinned {
            if wait.commit != commit {
                return Ok(None);
            }
            return match runs.iter().find(|run| run.id == wait.run) {
                Some(run) => Ok(Some(run.clone())),
                None => Ok(Some(self.run(wait.run)?)),
            };
        }
        let path = format!(".github/workflows/{workflow}");
        let eligible = |run: &Run| {
            run.path.as_ref() == Some(&path)
                && run.head_branch.as_deref() == Some(MAIN)
                && run.event.as_deref() == Some("push")
                && run.ended() == Some("success")
        };
        let listed = runs.iter().find(|run| eligible(run));
        if listed.is_none() && runs.len() == RUNS_PER_COMMIT {
            return Ok(self
                .push_run(workflow, commit, Push::GreenMain)?
                .filter(eligible));
        }
        Ok(listed.cloned())
    }
}

impl Releaser {
    /// Keep the usual floor and red-run rules across all testing runs. Pick the push from
    /// the same listings in source order so another workflow cannot take the retry.
    pub(super) fn paths_floor(
        &mut self,
        s: &Release,
        client: Option<&Release>,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        source: &str,
        from: &[String],
    ) -> Result<Result<Basis, Unfloored>, Problem> {
        let workflow = s.floor_workflow.as_deref();
        let pinned = store
            .kept
            .floor_wait
            .as_ref()
            .filter(|w| workflow.is_some() && w.source == source);
        if let Some(wait) = pinned {
            self.above.watch(&wait.commit);
        }
        let mut push = None;
        let found = self.above.floor(from, now(), |commit| {
            let mut runs = gh.runs_on(commit)?;
            // Above may scan again including quiet commits. Use that scan's first push.
            if commit == source {
                push = None;
            }
            if push.is_none()
                && let Some(workflow) = workflow
                && let Some(run) = gh.floor_push(workflow, commit, &runs, pinned)?
            {
                // Its status and any floor it uploaded count even when read separately.
                let at = runs.partition_point(|r| r.id > run.id);
                if runs.get(at).is_none_or(|r| r.id != run.id) {
                    runs.insert(at, run.clone());
                }
                push = Some((commit.to_owned(), run));
            }
            runs.retain(Run::tests);
            gh.seen(commit, commit == source, s.floor(), &runs)
        })?;
        match (&found, &mut store.kept.floor_wait) {
            (Ok(Basis::Floor { run, .. }), Some(wait)) => {
                // A later push can supply the floor before we see how our retry ended.
                if workflow.is_some() && wait.run != *run && wait.question.is_none() {
                    wait.retried(s, gh, &mut store.kept.cards, push.as_ref(), false)?;
                }
                store.kept.floor_wait = None;
                store.save()?;
            }
            (Err(why), _) if workflow.is_some() && !store.interrupt.halted() => {
                if let (Some(client), Some(deploy)) = (client, &s.deploy) {
                    store.wait_for_floor(s, gh, source, push, why, |store| {
                        self.documents.check(
                            deploy,
                            gh,
                            source,
                            client.ready(store.file),
                            store.interrupt,
                        )
                    })?;
                }
            }
            _ => {}
        }
        Ok(found)
    }
}

impl Wait {
    fn ask(&mut self, s: &Release, cards: &mut Vec<OwnerCard>, why: &str) -> Result<(), Problem> {
        if self.question.is_some() {
            return Ok(());
        }
        let name = &s.name;
        let repo = &s.repository;
        let (source, commit, run, floor) = (&self.source, &self.commit, self.run, s.floor());
        let card: Id = format!("release-{name}-missing-floor-{run}")
            .parse()
            .map_err(|why| Problem::State(Box::new(super::Error::Input(why))))?;
        let text = format!(
            "+++\ntitle = \"How should {name} get its missing floor?\"\nrepo = \"{repo}\"\n\
             classes = [\"owner-question\"]\n+++\n\n\
             The release row {name} needed {floor} for {source}. \
             CI run {run} on {commit} did not supply it. {why}\n\n\
             Check the client and the run. The loop can release once CI uploads the floor.\n"
        );
        self.question = Some(card.clone());
        cards.push(OwnerCard { card, text });
        Ok(())
    }

    /// A listing can keep showing the original success after the write. When a landing
    /// has moved the run below the scan, follow it by ID until the attempt ends.
    fn retried(
        &mut self,
        s: &Release,
        gh: &Gh<'_>,
        cards: &mut Vec<OwnerCard>,
        push: Option<&(String, Run)>,
        missing: bool,
    ) -> Result<(), Problem> {
        let Some(retry) = &self.retry else {
            return Ok(());
        };
        let listed = push.map(|(_, run)| run).filter(|r| r.id == self.run);
        let latest;
        let run = match listed {
            Some(run) => run,
            None => {
                latest = gh.run(self.run)?;
                &latest
            }
        };
        if run.run_attempt <= retry.attempt {
            if now().saturating_sub(retry.at) >= UNSEEN.as_secs() {
                self.ask(
                    s,
                    cards,
                    "The forge has not shown the requested second run.",
                )?;
            }
            return Ok(());
        }
        let Some(ended) = run.ended() else {
            return Ok(());
        };
        if ended != "success" {
            self.ask(s, cards, &format!("The second run ended with {ended}."))?;
        } else if (listed.is_some() && missing)
            || matches!(
                gh.uploaded(std::slice::from_ref(run), s.floor())?,
                Uploaded::None(_)
            )
        {
            self.ask(s, cards, "The second run ended in success without a floor.")?;
        } else {
            // The retry produced an artifact, but a newer source needs its own.
            self.retry = None;
        }
        Ok(())
    }
}

impl Store<'_> {
    fn keep_wait(&mut self, wait: Wait) -> Result<(), Problem> {
        self.kept.floor_wait = Some(wait);
        self.save()
    }

    fn wait_for_floor(
        &mut self,
        s: &Release,
        gh: &Gh<'_>,
        source: &str,
        push: Option<(String, Run)>,
        why: &Unfloored,
        compare: impl FnOnce(&Self) -> Read,
    ) -> Result<(), Problem> {
        let missing = matches!(why, Unfloored::Missing);
        let mut previous = self.kept.floor_wait.clone();
        if let Some(wait) = &mut previous
            && wait.retry.is_some()
            && wait.question.is_none()
        {
            wait.retried(s, gh, &mut self.kept.cards, push.as_ref(), missing)?;
            if wait.question.is_some() {
                return self.keep_wait(wait.clone());
            }
            if wait.source == source || wait.retry.is_some() {
                return Ok(());
            }
        }
        let Some((commit, run)) = push else {
            return Ok(());
        };
        if !missing || run.ended() != Some("success") {
            return Ok(());
        }
        let mut wait = match previous {
            Some(wait) if wait.source == source => wait,
            old => {
                let wait = Wait {
                    since: old.as_ref().map_or_else(now, |w| w.since),
                    question: old.and_then(|w| w.question),
                    source: source.to_owned(),
                    commit,
                    run: run.id,
                    retry: None,
                };
                self.keep_wait(wait.clone())?;
                wait
            }
        };
        if wait.retry.is_some() {
            return Ok(());
        }
        let read = compare(self);
        tracing::info!(
            "cm run: release: {}: waiting for run {}: {}",
            s.repository,
            run.id,
            read.reason()
        );
        match read {
            Read::Met(_) if !self.interrupt.halted() => {
                wait.retry = Some(Retry {
                    attempt: run.run_attempt,
                    at: now(),
                });
                self.keep_wait(wait.clone())?;
                if let Err(failed) = gh.rerun(run.id, false) {
                    match Answer::of(&failed) {
                        Answer::Unmade => wait.retry = None,
                        Answer::Refused => wait.ask(
                            s,
                            &mut self.kept.cards,
                            &format!("The forge refused the second run: {failed}"),
                        )?,
                        Answer::Unclear => return Err(Problem::Forge(failed)),
                    }
                    self.keep_wait(wait)?;
                    return Err(Problem::Forge(failed));
                }
            }
            Read::Unmet(why)
                if wait.question.is_none() && now().saturating_sub(wait.since) >= HOUR =>
            {
                wait.ask(s, &mut self.kept.cards, &why)?;
                self.keep_wait(wait)?;
            }
            _ => {}
        }
        Ok(())
    }
}
