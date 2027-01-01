//! The unit of dispatch and of rollback is the app. A row is the unit of
//! readiness, review and reporting. Only one row owns the shared flight.
use super::super::{self as release, Tags, state};
use super::*;
use pins::Snapshot;
use std::sync::Arc;

const HISTORY: usize = 300;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Review {
    flight: Flight,
    what: String,
    since: u64,
    attempt: Option<(u64, u32)>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Last {
    flight: Flight,
    attempt: Option<(u64, u32)>,
    green: bool,
    why: String,
}

struct Pass<'a> {
    rows: &'a [Release],
    tick: Tick,
    interrupt: &'a Control,
    file: &'a mut state::File<Kept>,
    released: &'a state::File<release::Kept>,
    workers: &'a mut BTreeMap<String, release::Releaser>,
    steps: BTreeMap<String, (Stood, u64)>,
    heads: BTreeMap<String, String>,
    snapshots: BTreeMap<(String, String), Arc<Snapshot>>,
}

#[derive(Clone, Copy)]
struct Target<'a> {
    row: &'a Release,
    s: &'a Settings,
    ready: Option<(&'a Tags, u64)>,
}

impl Target<'_> {
    fn store<'a>(self, pass: &'a mut Pass<'_>) -> Store<'a>
    where
        Self: 'a,
    {
        Store::new(
            &self.row.name,
            pass.file,
            pass.rows,
            pass.tick.running,
            pass.interrupt,
        )
    }

    fn past(&self, tag: &str) -> bool {
        self.s
            .past
            .is_some_and(|past| past.to_string() == self.row.bare(tag))
    }
}

pub(in crate::run) async fn deploy(
    tick: Tick,
    interrupt: &Control,
    epoch: &Id,
    rows: &[Release],
    files: &mut state::Files,
    workers: &mut BTreeMap<String, release::Releaser>,
    reports: &mut BTreeMap<String, release::Passed>,
) {
    let Some(file) = &mut files.deploys else {
        return;
    };
    // A different pass owner may already have recorded this loop's answer.
    for (name, worker) in workers.iter_mut() {
        let deployer = &mut worker.deployer;
        if let Some((id, _)) = &deployer.turn
            && !deployer.asking()
            && file.get(name).and_then(Kept::request) != Some(*id)
        {
            deployer.turn = None;
        }
    }
    let mut apps = BTreeMap::<_, Vec<_>>::new();
    for row in rows {
        let Some(s) = &row.deploy else { continue };
        if let Some(client) = s.client_row()
            && (reports.contains_key(&row.name) || reports.contains_key(client))
            && let Some(worker) = workers.get_mut(&row.name)
        {
            worker.deployer.minimum = None;
        }
        let ready = files.releases.get(&row.name).and_then(|k| {
            k.ended
                .iter()
                .rev()
                .find_map(|e| Some((e.tags.as_ref()?, e.at.unwrap_or_else(now))))
        });
        apps.entry((s.repository.to_ascii_lowercase(), s.argo_apps.app()))
            .or_default()
            .push(Target { row, s, ready });
    }
    let mut pass = Pass {
        rows,
        tick,
        interrupt,
        file,
        released: &files.releases,
        workers,
        steps: BTreeMap::new(),
        heads: BTreeMap::new(),
        snapshots: BTreeMap::new(),
    };
    for app in apps.values() {
        if interrupt.stopped() {
            return;
        }
        if let Err(problem) = pass.app(app).await {
            for target in app.iter().filter(|t| t.s.enabled) {
                pass.record(*target, Err(&problem));
            }
        }
        for &target in app.iter().filter(|t| t.s.enabled) {
            if interrupt.stopped() {
                return;
            }
            let row = target.row;
            let name = &row.name;
            if !reports.contains_key(name)
                && let Some(quiet) = pass.workers.get(name).and_then(|w| w.quiet.clone())
            {
                reports.insert(name.clone(), quiet);
            }
            let (mut stood, observed) = pass
                .steps
                .remove(name)
                .unwrap_or_else(|| (Stood::Stopping, now()));
            if let Some(report) = reports.get_mut(name) {
                report.deployed = Some(observed);
                report.live = match pass.live(target) {
                    Ok(version) => version,
                    Err(problem) => {
                        tracing::info!("cm run: deploy: {}: {problem}", row.repository);
                        None
                    }
                };
            }
            if interrupt.stopped() {
                return;
            }
            let mut store = target.store(&mut pass);
            tell(row, &mut store).await;
            file_cards(epoch, row, &mut store).await;
            let Some(report) = reports.get_mut(name) else {
                continue;
            };
            let kept = &store.kept;
            let failed = [kept.ended.last(), kept.raised.last()]
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    let failed = e.failed.as_ref().filter(|f| f.merged)?;
                    Some(stuck::Failed {
                        version: row.bare(&e.tag).to_owned(),
                        what: failed.line.clone(),
                        at: Some(failed.at),
                    })
                })
                .collect();
            let waits = kept.review.as_ref().map(|r| stuck::Waits {
                what: r.what.clone(),
                since: r.since,
            });
            let pin = kept.review.as_ref().map(|r| &r.flight.pin).or_else(|| {
                app.iter().find_map(|t| {
                    store
                        .file
                        .get(&t.row.name)?
                        .flight
                        .as_ref()?
                        .members()
                        .find(|p| p.name == *name)
                })
            });
            if let (Stood::Behind { since, .. }, Some((_, ready))) = (&mut stood, target.ready) {
                *since = ready;
            }
            if waits.is_some() {
                stood = Stood::Idle(None);
            } else if pin.is_none()
                && let Some((tag, id)) = &kept.omitted
                && let Some((ready, since)) = target.ready
                && ready.core() == tag
            {
                let what = format!(
                    "{tag} left out by https://github.com/{}/actions/runs/{id}, waiting for another release",
                    target.s.repository
                );
                tracing::info!("cm run: deploy: {}: {what}", row.repository);
                stood = Stood::Behind { what, since };
            }
            let version = pin
                .map(|p| {
                    p.raise
                        .map_or_else(|| row.bare(p.tag()).to_owned(), |v| v.to_string())
                })
                .or_else(|| {
                    target
                        .ready
                        .map(|(tags, _)| row.bare(tags.core()).to_owned())
                });
            report.row.deploy = Some(Report {
                failed,
                waits,
                stood,
                version,
            });
        }
    }
}

enum Choice<'a> {
    Idle,
    Wait(Step),
    Earlier(Candidate<'a>),
    Ship(Candidate<'a>),
}

struct Candidate<'a> {
    target: Target<'a>,
    pin: Pin,
    config: Vec<String>,
    head: String,
    since: u64,
    omitted: bool,
}

impl Pass<'_> {
    fn record(&mut self, target: Target<'_>, result: Result<&Step, &Problem>) {
        let repo = &target.row.repository;
        let stood = match result {
            Ok(Step::Ended) => Stood::Idle(None),
            Ok(step) => {
                tracing::info!("cm run: deploy: {repo}: {step}");
                step.stood()
            }
            Err(problem) => {
                tracing::info!("cm run: deploy: {repo}: {problem}");
                problem.stood()
            }
        };
        self.steps.insert(target.row.name.clone(), (stood, now()));
    }

    // Clear all the holds from one deploy together. Older journals have
    // independent failures, one per row.
    fn blocked(&mut self, app: &[Target<'_>]) -> Result<bool, Problem> {
        let mut failed = BTreeMap::<_, Vec<_>>::new();
        for &t in app {
            if let Some((tag, failure)) = self.file.get(&t.row.name).and_then(Kept::fallen) {
                failed
                    .entry(failure.group.clone().unwrap_or_else(|| t.row.name.clone()))
                    .or_default()
                    .push((t, tag.to_owned()));
            }
        }
        for members in failed.into_values() {
            if !members.iter().any(|(t, tag)| !t.s.enabled || t.past(tag)) {
                let resume = until(members.iter().map(|(t, tag)| (t.row, tag.as_str())));
                for (t, tag) in members {
                    self.record(
                        t,
                        Ok(&Step::Stopped {
                            tag: t
                                .ready
                                .map_or_else(|| tag.clone(), |(tags, _)| tags.core().into()),
                            until: resume.clone(),
                            failed: tag,
                        }),
                    );
                }
                return Ok(true);
            }
            let mut changes = Vec::new();
            for (t, tag) in members {
                let mut kept = t.store(self).kept;
                if let Some(failed) = kept.ended.last_mut().and_then(|e| e.failed.as_mut()) {
                    failed.merged = false;
                }
                if t.past(&tag) {
                    kept.skipped = Some(tag);
                }
                changes.push((t.row.name.clone(), kept));
            }
            self.file.put_many(changes).map_err(state_error)?;
        }
        Ok(false)
    }

    async fn app(&mut self, app: &[Target<'_>]) -> Result<(), Problem> {
        let enabled = || app.iter().copied().filter(|t| t.s.enabled);
        let mut busy = false;
        // Eligibility applies to the next dispatch. Its owner may have
        // been switched off since the app started this one.
        for &t in app {
            if let Some(flight) = self.file.get(&t.row.name).and_then(|k| k.flight.clone()) {
                busy = true;
                self.follow(t, flight).await;
            }
        }
        if busy {
            return Ok(());
        }
        if self.interrupt.halted() {
            for t in enabled() {
                self.record(t, Ok(&Step::Stopping));
            }
            return Ok(());
        }

        if self.blocked(app)? {
            return Ok(());
        }

        // A person can dispatch the reviewed inputs or rerun a failed attempt.
        // Look before treating a matching pin on main as somebody else's.
        for t in enabled() {
            let Some(kept) = self.file.get(&t.row.name) else {
                continue;
            };
            if kept.last.is_none() && kept.review.is_none() {
                continue;
            }
            let gh = self.interrupt.forge(&t.s.repository);
            let runs = gh.runs(&t.s.workflow)?;
            for (f, attempt, reviewed) in kept
                .review
                .iter()
                .map(|r| (&r.flight, r.attempt, true))
                .chain(kept.last.iter().map(|l| (&l.flight, l.attempt, false)))
            {
                if let Some(run) = f.run(&gh, &runs, reviewed, attempt.map(|(id, _)| id))?
                    && attempt.is_none_or(|seen| (run.id, run.run_attempt) > seen)
                {
                    let mut flight = f.clone();
                    flight.run_id = Some(run.id);
                    if let (Stage::Ship { head, .. }, Some((_, _, base))) =
                        (&mut flight.stage, titled(&run))
                    {
                        *head = base.into();
                    }
                    t.store(self).keep(flight.clone())?;
                    self.follow(t, flight).await;
                    return Ok(());
                }
            }
        }
        let files = app.iter().map(|t| t.s.file.as_str()).collect();
        let mut groups = Vec::new();
        let mut ordinary = Vec::new();
        let mut earlier = Vec::new();
        for t in enabled() {
            match self.candidate(t, &files) {
                Ok(Choice::Earlier(c)) => earlier.push(c),
                Ok(Choice::Ship(c)) if c.pin.raise.is_none() && c.config.is_empty() => {
                    ordinary.push(c)
                }
                Ok(Choice::Ship(c)) if !c.omitted => groups.push(vec![c]),
                Ok(Choice::Ship(_)) => (),
                Ok(Choice::Wait(step)) => self.record(t, Ok(&step)),
                Err(problem) => self.record(t, Err(&problem)),
                Ok(Choice::Idle) => self.record(t, Ok(&Step::Ended)),
            }
        }
        if let Some(first) = earlier.first() {
            let t = first.target;
            let head = first.head.clone();
            let mut flight = Flight::new(
                earlier.into_iter().map(|c| c.pin).collect(),
                t.s,
                head.clone(),
                &[],
            );
            let merge = flight.introduced(&self.interrupt.forge(&t.s.repository), head)?;
            flight.stage = Stage::Earlier(Live::new(merge, now(), Duration::ZERO));
            t.store(self).keep(flight.clone())?;
            self.follow(t, flight).await;
            return Ok(());
        }
        if ordinary.iter().any(|c| !c.omitted) {
            groups.push(ordinary);
        }
        groups.sort_by_key(|g| g.iter().map(|c| c.since).min());
        for group in groups {
            let Some(first) = group.first() else { continue };
            let t = first.target;
            let flight = Flight::new(
                group.iter().map(|c| c.pin.clone()).collect(),
                t.s,
                first.head.clone(),
                &first.config,
            );
            // Settings, ordinary pins and raises can all wait independently.
            // Compare with the last attempt for these inputs, even if a
            // different group has been tried in the meantime.
            if let Some(last) = app
                .iter()
                .filter_map(|t| self.file.get(&t.row.name)?.last.as_ref())
                .find(|last| {
                    last.flight.branch == flight.branch
                        && (last.green || last.flight.head() == flight.head())
                })
                .cloned()
            {
                for c in group {
                    self.record(
                        c.target,
                        Ok(&Step::Behind {
                            what: last.why.clone(),
                            since: c.since,
                        }),
                    );
                }
                continue;
            }
            if self.interrupt.halted() {
                return Ok(());
            }
            let step = send(t, &mut t.store(self), flight, &first.config)?;
            for c in group {
                self.record(c.target, Ok(&step));
            }
            break;
        }
        Ok(())
    }

    fn snapshot(&mut self, s: &Settings) -> Result<Arc<Snapshot>, Problem> {
        match &s.installation {
            Installation::Installed(snapshot) => return Ok(snapshot.clone()),
            Installation::Unread(why) => return Err(Problem::File(why.clone())),
            _ => (),
        }
        let gh = self.interrupt.forge(&s.repository);
        let repo = s.repository.to_ascii_lowercase();
        let head = match self.heads.entry(repo.clone()) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(gh.main()?),
        };
        Ok(match self.snapshots.entry((repo, s.file.clone())) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(Arc::new(Snapshot {
                head: head.clone(),
                text: gh.file(&s.file, head)?.unwrap_or_default(),
            })),
        }
        .clone())
    }

    // A newer release may be waiting or a sibling may own this pass.
    // In either case a withdrawn release must stay off the owner's page.
    fn live(&mut self, t: Target<'_>) -> Result<Option<String>, Problem> {
        let Some(last) = self.file.get(&t.row.name).and_then(Kept::live) else {
            return Ok(None);
        };
        if t.s.absent() {
            return Ok(None);
        }
        let version = t.row.bare(&last.tag).to_owned();
        let lines = match &last.passed {
            Some(passed) => passed.lines(t.s, &version),
            // Older journals kept only the version.
            None => {
                t.s.lines
                    .iter()
                    .filter(|l| l.contains("{core}"))
                    .map(|l| l.replace("{core}", &version))
                    .collect()
            }
        };
        Ok(holds(&self.snapshot(t.s)?.text, &lines).then_some(version))
    }

    fn candidate<'a>(
        &mut self,
        t: Target<'a>,
        files: &BTreeSet<&str>,
    ) -> Result<Choice<'a>, Problem> {
        let Target { row, s, ready } = t;
        let Some((tags, since)) = ready else {
            return Ok(Choice::Idle);
        };
        let core = tags.core();
        if s.absent() {
            return Ok(Choice::Wait(Step::NotInstalled(s.file.clone())));
        }
        let source = self.interrupt.forge(&row.repository);
        let snapshot = self.snapshot(s)?;
        let mut store = Store::new(
            &row.name,
            self.file,
            self.rows,
            self.tick.running,
            self.interrupt,
        );
        let kept = &store.kept;
        if kept.skipped.as_deref() == Some(core) || t.past(core) {
            return Ok(Choice::Idle);
        }
        let worker = &mut self.workers.entry(row.name.clone()).or_default().deployer;
        if kept
            .ended
            .iter()
            .any(|e| e.tag == core && e.failed.is_none())
        {
            return Ok(match worker.raise(row, s, &source, &snapshot, &store)? {
                None => Choice::Idle,
                Some(Ok(pin)) => Choice::Ship(Candidate {
                    target: t,
                    pin,
                    config: vec![],
                    head: snapshot.head.clone(),
                    since: u64::MAX,
                    omitted: false,
                }),
                Some(Err(step)) => Choice::Wait(step),
            });
        }
        let chart = tags
            .names()
            .get(1)
            .zip(row.chart_tag_prefix.as_deref())
            .map(|(tag, prefix)| tag.strip_prefix(prefix).unwrap_or(tag));
        let pins = Pins {
            core: row.bare(core),
            chart,
            digest: "",
        };
        let image = pins.fill(&s.image);
        let digest = digest(&source.published(core)?, &image)
            .ok_or_else(|| Failed::Other(format!("{core} names no digest for {image}")))?;
        let pins = Pins {
            digest: &digest,
            ..pins
        };
        let lines = s.lines.iter().map(|line| pins.fill(line)).collect();
        let pin = Pin {
            name: row.name.clone(),
            file: s.file.clone(),
            core: core.into(),
            chart_version: chart.map(str::to_owned),
            digest,
            lines,
            raise: None,
            back: None,
        };
        let mut candidate = Candidate {
            target: t,
            pin,
            config: vec![],
            head: snapshot.head.clone(),
            since,
            omitted: kept.omitted.as_ref().is_some_and(|(tag, _)| tag == core),
        };
        if holds(&snapshot.text, &candidate.pin.lines) {
            return Ok(Choice::Earlier(candidate));
        }
        let client = row.client(self.rows).and_then(|r| {
            Some(Tagged {
                repository: &r.repository,
                tag: self.released.get(&r.name)?.ready()?.core(),
            })
        });
        let held = |hold| {
            Ok(Choice::Wait(Step::Held {
                tag: core.to_owned(),
                hold,
            }))
        };
        if let Some(why) = worker.held(s, &source, &mut store, core, client)? {
            return held(Hold::Client(why));
        }
        let config = match config::collect(
            row,
            s,
            &source,
            &self.interrupt.forge(&s.repository),
            core,
            &snapshot,
            files,
        )? {
            Ok(config) => config,
            Err(hold) => {
                // Inconclusive reads leave the original command and clock intact.
                if matches!(hold, Hold::Pin(_)) && store.kept.review.take().is_some() {
                    store.save()?;
                }
                return held(hold);
            }
        };
        candidate.config = config.commits;
        if !config.review.is_empty() {
            let flight = Flight::new(vec![candidate.pin], s, candidate.head, &candidate.config);
            if store
                .kept
                .review
                .as_ref()
                .is_none_or(|r| r.flight.branch != flight.branch)
            {
                let files = config.review.into_iter().collect::<Vec<_>>().join(", ");
                let command = flight.command(s, &candidate.config);
                let what = format!("Review {files} for {core}, then run {command}");
                store.kept.review = Some(Review {
                    flight,
                    what,
                    since: now(),
                    attempt: None,
                });
                store.save()?;
            }
            return Ok(Choice::Idle);
        }
        if store.kept.review.take().is_some() {
            store.save()?
        }
        Ok(Choice::Ship(candidate))
    }

    async fn follow(&mut self, t: Target<'_>, flight: Flight) {
        let name = &t.row.name;
        let worker = &mut self.workers.entry(name.clone()).or_default().deployer;
        let mut store = Store::new(
            name,
            self.file,
            self.rows,
            self.tick.running,
            self.interrupt,
        );
        worker.watch.begin(self.tick);
        let result = worker.advance(t, &mut store, flight.clone()).await;
        let silent = matches!(
            result,
            Ok(Step::Unanswered { .. } | Step::Unasked) | Err(Problem::Silent(_))
        );
        worker.watch.end(self.tick, !silent, store.kept.merging());
        self.record(t, result.as_ref());
        for p in flight.members() {
            if let Some(stood) = self.steps.get(name).cloned() {
                self.steps.insert(p.name.clone(), stood);
            }
        }
    }
}

impl Flight {
    fn new(mut pins: Vec<Pin>, s: &Settings, head: String, config: &[String]) -> Self {
        pins.sort_by_key(|p| p.chart_version.is_none());
        let mut flight = Self {
            pin: pins.remove(0),
            others: pins,
            branch: String::new(),
            stage: Stage::Ship { head, at: now() },
            pull: None,
            run_id: None,
        };
        let digest = Sha256::digest(
            serde_json::json!([flight.lines(), config, flight.revert()]).to_string(),
        );
        flight.branch = format!("{}-{}", s.argo_apps.app(), crate::hex(&digest[..6]));
        flight
    }

    fn head(&self) -> &str {
        match &self.stage {
            Stage::Ship { head, .. } | Stage::Run { head, .. } => head,
            _ => "",
        }
    }
    fn revert(&self) -> Option<&str> {
        self.pin.back.as_ref().map(|b| b.merge.as_str())
    }

    // A rollback's own lines are the target. Compare main with the lines
    // each row held when the original deploy failed.
    fn failed_deploy(&self) -> Result<Self, Problem> {
        let mut failed = self.clone();
        for pin in std::iter::once(&mut failed.pin).chain(&mut failed.others) {
            let back = pin
                .back
                .take()
                .ok_or_else(|| Problem::File(format!("missing failed deploy for {}", pin.name)))?;
            pin.core = back.core;
            pin.lines = back.lines;
        }
        Ok(failed)
    }

    fn run(
        &self,
        gh: &Gh<'_>,
        runs: &[Run],
        reviewed: bool,
        saved: Option<u64>,
    ) -> Result<Option<Run>, Problem> {
        let action = match &self.stage {
            Stage::Run { action, .. } => action.as_str(),
            _ => "ship",
        };
        // A queued run or a manual rerun may have fallen off the workflow page.
        let older = match saved {
            Some(id) if !runs.iter().any(|r| r.id == id) => {
                gh.find(&format!("repos/{}/actions/runs/{id}", gh.repo))?
            }
            _ => None,
        };
        Ok(runs
            .iter()
            .chain(older.iter())
            .filter(|r| {
                titled(r).is_some_and(|(branch, verb, head)| {
                    branch == self.branch && verb == action && (reviewed || head == self.head())
                })
            })
            .max_by_key(|r| r.id)
            .cloned())
    }

    fn inputs(&self, config: &[String]) -> Vec<(&'static str, String)> {
        let mut inputs = vec![
            ("action", "ship".into()),
            ("branch", self.branch.clone()),
            ("expected_head", self.head().into()),
            ("pins", serde_json::json!(self.lines()).to_string()),
        ];
        if let Some(merge) = self.revert() {
            inputs.push(("rollback", "true".into()));
            inputs.push(("revert", merge.into()));
        } else if !config.is_empty() {
            inputs.push(("config", serde_json::json!(config).to_string()));
        }
        inputs
    }

    fn command(&self, s: &Settings, config: &[String]) -> String {
        let quote = |word: &str| format!("'{}'", word.replace('\'', "'\"'\"'"));
        let mut command = format!(
            "gh workflow run {} -R {} --ref main",
            quote(&s.workflow),
            quote(&s.repository)
        );
        for (key, value) in self.inputs(config) {
            command.push_str(&format!(" -f {key}={}", quote(&value)));
        }
        command
    }

    // The probe runs on the change to the pins. Walk past unrelated
    // pushes on main until the parent no longer has the complete set.
    fn introduced(&self, gh: &Gh<'_>, mut at: String) -> Result<String, Problem> {
        for _ in 0..HISTORY {
            let commit: Commit = gh.api(&format!("repos/{}/commits/{at}", gh.repo))?;
            let Some(parent) = commit.parents.first() else {
                return Ok(at);
            };
            if !self.pinned_at(gh, &parent.sha)? {
                return Ok(at);
            }
            at = parent.sha.clone();
        }
        Err(Problem::File(format!(
            "could not trace the pins on {} to their commit in {HISTORY} commits",
            gh.repo
        )))
    }

    fn checks(&self, rows: &[Release]) -> Result<Settings, Problem> {
        let mut settings = self.pin.settings(rows)?.clone();
        settings.after.clear();
        settings.no_pod = true;
        for pin in self.members() {
            let s = pin.settings(rows)?;
            settings.no_pod &= s.no_pod;
            let pins = pin.pins(pin.row(rows)?);
            for mut after in s.after.clone() {
                if let After::Http(h) = &mut after {
                    h.url = pins.fill(&h.url);
                    h.equals = pins.fill(&h.equals);
                }
                if !settings.after.contains(&after) {
                    settings.after.push(after);
                }
            }
        }
        settings.after.sort_by_key(|a| a.kind() == Kind::Turn);
        Ok(settings)
    }
}

impl Pin {
    fn settings<'a>(&self, rows: &'a [Release]) -> Result<&'a Settings, Problem> {
        self.row(rows)?
            .deploy
            .as_ref()
            .ok_or_else(|| Problem::File(format!("missing deploy settings for {}", self.name)))
    }
}

fn send(
    t: Target<'_>,
    store: &mut Store<'_>,
    flight: Flight,
    config: &[String],
) -> Result<Step, Problem> {
    let inputs = flight.inputs(config);
    let inputs: Vec<_> = inputs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if store.interrupt.stopped() {
        return Ok(Step::Stopping);
    }
    let previous = store.kept.flight.clone();
    store.keep(flight.clone())?;
    if let Err(failed) = store
        .interrupt
        .forge(&t.s.repository)
        .dispatch(&t.s.workflow, &inputs)
    {
        return match Answer::of(&failed) {
            Answer::Unclear => Err(Problem::Unanswered(failed)),
            Answer::Unmade => {
                store.kept.flight = previous;
                store.save()?;
                Err(failed.into())
            }
            Answer::Refused => unmerged(t, store, flight, None, format!("ship refused: {failed}")),
        };
    }
    Ok(Step::Ship(format!("dispatched ship for {}", flight.branch)))
}

fn unmerged(
    t: Target<'_>,
    store: &mut Store<'_>,
    flight: Flight,
    completed: Option<(&Run, String)>,
    why: String,
) -> Result<Step, Problem> {
    if let Some(back) = &flight.pin.back {
        if flight.pin.raise.is_none()
            && let Some((_, main)) = completed
        {
            let failed = flight.failed_deploy()?;
            let gh = store.interrupt.forge(&t.s.repository);
            if !failed.pinned_at(&gh, &main)? {
                return restore(
                    t,
                    store,
                    &failed,
                    &back.merge,
                    &back.failed,
                    main,
                    How::Found,
                );
            }
        }
        return store.fail(t.row, &flight.pin.core, Failure::Ship(why));
    }
    let run = completed.map(|(run, _)| run);
    store.kept.flight = None;
    let attempt = run.map(|r| (r.id, r.run_attempt));
    if let Some(review) = &mut store.kept.review {
        review.attempt = attempt;
    }
    store.kept.last = Some(Last {
        flight,
        attempt,
        green: run.is_some_and(|r| r.ended() == Some("success")),
        why: why.clone(),
    });
    store.save()?;
    Ok(Step::Behind {
        what: why,
        since: t.ready.map_or_else(now, |(_, since)| since),
    })
}

impl Deployer {
    async fn advance(
        &mut self,
        t: Target<'_>,
        store: &mut Store<'_>,
        mut flight: Flight,
    ) -> Result<Step, Problem> {
        let gh = store.interrupt.forge(&t.s.repository);
        if flight.pin.name.is_empty() {
            flight.pin.name = t.row.name.clone();
            flight.pin.file = t.s.file.clone();
            store.keep(flight.clone())?;
        }
        match &flight.stage {
            Stage::Ship { .. } | Stage::Run { .. } | Stage::Abandoned {} => {
                let sent = match &flight.stage {
                    Stage::Ship { at, .. } => Some(*at),
                    Stage::Run { action, at, .. } if action == "merge" => Some(*at),
                    _ => None,
                };
                let run = if let Some(at) = sent {
                    match flight.run(&gh, &gh.runs(&t.s.workflow)?, false, flight.run_id)? {
                        Some(run) if run.ended().is_none() => {
                            if flight.run_id != Some(run.id) {
                                flight.run_id = Some(run.id);
                                store.keep(flight.clone())?;
                            }
                            return Ok(Step::Ship(format!("waiting for deploy run {}", run.id)));
                        }
                        None if now().saturating_sub(at) < UNSEEN.as_secs() => {
                            return Ok(Step::Ship(format!(
                                "waiting for the run of {}",
                                flight.branch
                            )));
                        }
                        run => run,
                    }
                } else {
                    None
                };
                let merged = if matches!(flight.stage, Stage::Ship { .. }) {
                    let Some(run) = run.as_ref() else {
                        let why = format!("no run listed for {}", flight.branch);
                        return unmerged(t, store, flight, None, why);
                    };
                    let main = gh.main()?;
                    let merged = landed(&gh, store, &mut flight, run, &main)?;
                    if merged.is_none() {
                        let why = format!(
                            "ship run {} ended {} without a deploy",
                            run.id,
                            run.ended().unwrap_or("unknown")
                        );
                        return unmerged(t, store, flight, Some((run, main)), why);
                    }
                    merged
                } else if flight.pull.is_some() || sent.is_some() {
                    gh.pulls(&flight.branch)?
                        .iter()
                        .find(|p| {
                            flight
                                .pull
                                .map_or(p.head.sha == flight.head(), |n| p.number == n)
                        })
                        .and_then(Pull::merged)
                } else {
                    None
                };
                let Some((merge, date)) = merged else {
                    return upgrade(t, store, flight);
                };
                let since = merged_since(gh.repo, &date);
                flight.stage = Stage::Live(Live::new(merge, since, self.watch.since_merge(since)));
                store.kept.last = None;
                store.keep(flight.clone())?;
            }
            Stage::Failed { merge, failed } => return rollback(t, store, &flight, merge, failed),
            _ => (),
        }
        let (Stage::Live(live) | Stage::Earlier(live)) = flight.stage.clone() else {
            return Err(Problem::File("missing live check".into()));
        };
        let row = flight.pin.row(store.rows)?;
        self.live(row, &flight.checks(store.rows)?, &gh, store, flight, live)
            .await
    }
}

// The squash alone owns its diff. A run can end red after it landed, or
// green without having changed every pin requested.
fn landed(
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    flight: &mut Flight,
    run: &Run,
    main: &str,
) -> Result<Option<(String, String)>, Problem> {
    let mut at = main.to_owned();
    let marker = format!("Deploy run: {}", run.id);
    for _ in 0..HISTORY {
        if at == flight.head() {
            return Ok(None);
        }
        let commit: Commit = gh.api(&format!("repos/{}/commits/{at}", gh.repo))?;
        let Some(parent) = commit.parents.first() else {
            return Ok(None);
        };
        let message = commit
            .commit
            .ok_or_else(|| Failed::Other(format!("missing commit message for {at}")))?;
        if !message.message.lines().any(|line| line == marker) {
            at = parent.sha.clone();
            continue;
        }
        let mut files = BTreeMap::new();
        let mut changed = Vec::new();
        for p in flight.members() {
            let (before, after, current) = match files.entry(&p.file) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let read = |sha: &str| gh.file(&p.file, sha).map(Option::unwrap_or_default);
                    let after = read(&at)?;
                    let current = if at == main {
                        after.clone()
                    } else {
                        read(main)?
                    };
                    e.insert((read(&parent.sha)?, after, current))
                }
            };
            if holds(after, &p.lines) && !holds(before, &p.lines) {
                changed.push(p.clone());
            } else if !holds(current, &p.lines) && p.back.is_none() {
                let mut kept = store.file.get(&p.name).cloned().unwrap_or_default();
                kept.omitted = Some((p.core.clone(), run.id));
                store.file.put(&p.name, kept.clone()).map_err(state_error)?;
                if p.name == store.name {
                    store.kept = kept;
                }
            }
        }
        if changed.is_empty() {
            return Ok(None);
        }
        flight.pin = changed.remove(0);
        flight.others = changed;
        return Ok(Some((at, message.committer.date)));
    }
    Err(Problem::File(format!(
        "could not trace main to {} in {HISTORY} commits",
        flight.head()
    )))
}

fn upgrade(t: Target<'_>, store: &mut Store<'_>, flight: Flight) -> Result<Step, Problem> {
    if let Some(back) = &flight.pin.back {
        let failed = flight.failed_deploy()?;
        return rollback(t, store, &failed, &back.merge, &back.failed);
    }
    store.kept.flight = None;
    store.save()?;
    Ok(Step::Ended)
}

fn rollback(
    t: Target<'_>,
    store: &mut Store<'_>,
    flight: &Flight,
    merge: &str,
    failed: &str,
) -> Result<Step, Problem> {
    let gh = store.interrupt.forge(&t.s.repository);
    let main = gh.main()?;
    let how = if flight.pinned_at(&gh, &main)? {
        How::Rollback
    } else {
        How::Found
    };
    restore(t, store, flight, merge, failed, main, how)
}

fn restore(
    t: Target<'_>,
    store: &mut Store<'_>,
    flight: &Flight,
    merge: &str,
    failed: &str,
    main: String,
    how: How,
) -> Result<Step, Problem> {
    let gh = store.interrupt.forge(&t.s.repository);
    let found = matches!(how, How::Found);
    let before = if found {
        main.clone()
    } else {
        gh.parent(merge)?
    };
    let mut pins = Vec::new();
    for pin in flight.members() {
        let row = pin.row(store.rows)?;
        let s = pin.settings(store.rows)?;
        let back = Back {
            core: pin.core.clone(),
            merge: merge.into(),
            failed: failed.into(),
            lines: pin.lines.clone(),
            how,
        };
        let text = gh.file(&pin.file, &before)?.unwrap_or_default();
        let merged = gh.file(&pin.file, merge)?.unwrap_or_default();
        let mut known = pin.lines.clone();
        if pin.raise.is_some() {
            // Old raises saved just the minimum, alongside the deployed versions.
            known.extend(s.lines.iter().map(|line| pin.pins(row).fill(line)));
        }
        let Some(previous) = Pinned::read(row, s, &text, &merged, &known) else {
            let why = if found && pin.raise.is_none() {
                format!(
                    "The pins on main at {before} do not read as a release. Nothing was checked and the app needs the owner."
                )
            } else {
                format!(
                    "No rollback: the pins at {before} do not read as a release. {} stays up and needs the owner.",
                    back.core
                )
            };
            return store.end(Some(back.told(&row.repository, pin.raise, &why)), "");
        };
        if !found && let Some(path) = &s.store_schema {
            let source = store.interrupt.forge(&row.repository);
            let was = source.file(path, &previous.tag)?;
            let is = source.file(path, &back.core)?;
            if let Some(moved) =
                schema_move(&previous.tag, was.as_deref(), &back.core, is.as_deref())
            {
                let (card, owner) = match owner_card(row, &back, &moved) {
                    Ok(owner) => (
                        format!("owner card {}", owner.card),
                        Some((row.name.as_str(), owner)),
                    ),
                    Err(why) => (format!("no owner card could be named: {why}"), None),
                };
                let why = format!(
                    "No rollback: {moved}, and a release refuses a newer store at start. {} stays up; {card}.",
                    back.core
                );
                return store.end_with_card(
                    Some(back.told(&row.repository, None, &why)),
                    "",
                    owner,
                );
            }
        }
        let mut restored = previous.restore(s, pin, back);
        if pin.raise.is_some() {
            let Some(line) = raise::previous(s, &text) else {
                return store.end(
                    Some(format!(
                        "{failed}. No rollback: cannot read the previous client at {before}"
                    )),
                    "",
                );
            };
            restored.lines.push(line);
        }
        pins.push(restored);
    }
    let mut rollback = Flight::new(pins, t.s, main.clone(), &[]);
    if found {
        let pins = rollback
            .members()
            .map(|p| format!("{} {}", p.name, p.restores()))
            .collect::<Vec<_>>()
            .join(", ");
        let at = rollback.introduced(&gh, main.clone())?;
        rollback.stage = Stage::Live(Live::new(at, now(), Duration::ZERO));
        store.keep(rollback)?;
        return Ok(Step::Found { main, pins });
    }
    if let Some(back) = &rollback.pin.back {
        tracing::info!(
            "cm run: deploy: {}: putting back {} after {}",
            t.row.repository,
            rollback.pin.restores(),
            back.stays(rollback.pin.raise)
        );
    }
    send(t, store, rollback, &[])
}
