//! The deploy of the loop's newest release, once it is ready: no one approves it, and there is
//! no window. The deploy repository's own workflow makes every write there: `open` a pull
//! request pinning the release, `update` it when it lacks current `main`, and `merge` it at its
//! head once its render check passed. cm only dispatches it and reads the forge back.
//!
//! The live check has [`DEADLINE`] from the pull request's merge, counting only the time the
//! loop spent looking: not while it was stopped, nor while Argo CD or the forge gave no answer
//! at all. Each Argo app must be Synced at the merge or a later first-parent commit of `main`
//! that still holds the pin lines; a deployed app whose every source is a chart must instead be
//! Synced on the pinned chart version, last compared with the sources its spec names now.
//! The parent is refreshed once after a minute if needed. The deployed app must be Healthy
//! and its last operation must have succeeded, on the new chart if any. An operation stuck on the old
//! chart for two minutes is terminated once. Unless `no_pod` is true, every pod image from the
//! release's own repository must be the pinned digest, with at least one. Then come the checks in
//! `after`, each read by the driver of its kind ([`condition`]): a value in an HTTP answer, a
//! workflow's push run for the merge commit, and last at most one signed turn to the gateway's
//! check transport, sent once every other check holds and within the time left. A turn cut off
//! because the loop stopped is asked once more.
//!
//! A release can need config beside its pins, which its cards name ([`config`]). The workflow
//! takes those branches along, and cm merges such a pull request only when every file it changes
//! is the pin file or in `config_free`. Any other waits for a person to merge it, told at once.
//!
//! With a `client` table, a deploy opens nothing until the newest ready release of the row it
//! names can read every answer in the API document this release serves. A rollback waits for no
//! client. On a mismatch, the optional client workflow fetches the document. With `line` and
//! `branch`, the loop then raises the oldest client the app accepts in a deploy of its own that
//! changes that one pin line ([`raise`]).
//!
//! When the first lookup after an open finds only an earlier merge, cm checks its pins and
//! those on main and runs the live check, but never rolls that merge back.
//! Otherwise a failed live check puts the previous release back and tells the owner after in
//! one line. The previous release is the one whose pin lines the failed deploy's merge
//! replaced. cm opens and merges a rollback of it through the same workflow, with `rollback`
//! set, and runs the same live check on the rollback's merge. The rollback of a deploy that carried
//! config reverts its merge commit, and waits for no one. It opens none when `main` no longer
//! pins the failed release (the probe or a person put something back first: what `main` pins is
//! checked instead), or when the two releases do not declare the same store schema: the failed
//! release stays up and an owner card says why. A rollback that fails is not tried again, and a
//! release that was rolled back is never deployed again.
//!
//! A deploy that merged and then failed, put back or not, may have a fault the next release
//! still has. So nothing more is deployed until the settings say `past` that version. One that
//! failed before its merge holds nothing back.
//!
//! Each pass makes at most one write, a dispatch, a refresh, a terminate or the turn, and reads
//! the rest back. `deploy.json` in the state directory keeps the deploy in flight, each write
//! for that deploy recorded before it is made, where each condition stands, and the deploys that
//! ended, with any line the webhook has not taken yet. Only GitHub tracks the document runs.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::utf8_percent_encode;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::task::JoinHandle;

use self::config::Carried;
use self::raise::Ran;
use super::condition::{self, After, Condition, Kind, Read, headers, key, secret};
use super::turn::{self, Heard};
use super::{
    Answer, Failed, Gh, GitRef, Interrupt, PART, Report, Run, Runs, Stood, Tick, UNSEEN, Unread,
    Version, forge, now, post, stuck,
};
use crate::compat;
use crate::error::Error;
use crate::git::Oid;
use crate::id::Id;

mod config;
mod pins;
mod raise;

use pins::Installation;
pub(in crate::run) use pins::PinFiles;

pub(super) use raise::ran;

/// The live check, in time spent looking from the pull request's merge, and any wait for its
/// render check.
const DEADLINE: Duration = Duration::from_secs(30 * 60);
/// The parent app is refreshed once if its sync check has not passed by then.
const REFRESH: Duration = Duration::from_secs(60);
/// An operation on the old chart while the spec names the new one is terminated once after this.
const STUCK: Duration = Duration::from_secs(2 * 60);
/// The ended deploys `deploy.json` keeps.
const ENDED: usize = 20;
/// The most of a client's refusals a reason names.
const NAMED: usize = 5;
/// The keys the `after` list replaced, each with the kind of check and its key that took over.
const RETIRED: [(&str, &str, &str); 4] = [
    ("probe_workflow", "probe", "workflow"),
    ("check_url", "turn", "url"),
    ("check_secret_file", "turn", "secret_file"),
    ("check_text", "turn", "text"),
];

/// The `[release.<name>.deploy]` table. Off unless `enabled = true`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    #[serde(default)]
    pub(super) enabled: bool,
    #[serde(skip)]
    installation: Installation,
    /// The deploy repository, `owner/name`.
    pub(super) repository: String,
    /// Its deploy workflow, which takes `action`, `file`, `branch`, `lines`, `expected_head`,
    /// `rollback` and, only for a deploy with config or its rollback, `config` or `revert`. It
    /// names its runs `deploy <branch> <action> <expected_head>`.
    workflow: String,
    /// The pin file the workflow writes.
    file: String,
    /// The branch, and each new pin line: templates filled with `{core}`, `{chart}` and
    /// `{digest}`.
    branch: String,
    pub(super) lines: Vec<String>,
    /// The name of the check that renders the pull request's head.
    render_check: String,
    /// The image tag whose digest the release names under "Container images", a template
    /// filled with `{core}` and `{chart}`.
    image: String,
    /// The app fetches this image itself, so no pod runs it.
    #[serde(default)]
    no_pod: bool,
    argo_url: String,
    /// A file holding the Argo CD token.
    argo_token_file: PathBuf,
    /// Files each holding one more header for Argo CD, `Name: value`, for an access proxy.
    #[serde(default)]
    argo_header_files: Vec<PathBuf>,
    /// The parent app, then the deployed app.
    argo_apps: [String; 2],
    /// The file in the release repository, at a core tag, naming the store schema that release
    /// runs on. A rollback crosses no schema move.
    store_schema: Option<String>,
    /// The version whose deploy merged and failed that later releases may be deployed past.
    #[serde(default, deserialize_with = "past")]
    past: Option<Version>,
    /// The live checks after Argo CD's and the pods', in order.
    #[serde(default)]
    after: Vec<After>,
    /// Holds a deploy until a released client can read what it serves.
    client: Option<Client>,
    /// Path prefixes in the deploy repository: a deploy with config merges by itself when it
    /// changes nothing else but the pin file.
    #[serde(default)]
    config_free: Vec<String>,
}

/// Reads `past`, whose refusal says which key it is and how the version is written.
fn past<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Version>, D::Error> {
    let text = String::deserialize(from)?;
    Version::parse(&text).map(Some).ok_or_else(|| {
        D::Error::custom(format!(
            "past takes the version whose deploy failed as X.Y.Z, without a tag's prefix, not \
             {text:?}"
        ))
    })
}

/// `[release.<name>.deploy.client]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    /// The client's own row in these settings.
    row: String,
    /// The API document that client is built from, a path in its row's repository.
    document: String,
    /// The API document this release serves, a path in its own repository.
    serves: String,
    /// Fetches the newest document in the client's repository on a confirmed mismatch.
    workflow: Option<String>,
    /// The pin line that names the oldest client the app accepts, a template filled with
    /// `{client}`, and the branch of the deploy that raises it: both or neither.
    line: Option<String>,
    branch: Option<String>,
}

/// Takes the keys `after` replaced out of the `deploy` table of the release `name`, and says for
/// each what to write instead.
pub(super) fn retired(name: &str, deploy: &mut toml::Table) -> Vec<String> {
    RETIRED
        .iter()
        .filter(|(old, ..)| deploy.remove(*old).is_some())
        .map(|(old, kind, key)| {
            format!(
                "[release.{name}.deploy]: {old} is gone: write it as `{key}` of a check of kind \
                 \"{kind}\" in [[release.{name}.deploy.after]]"
            )
        })
        .collect()
}

impl Settings {
    pub(super) fn absent(&self) -> bool {
        matches!(self.installation, Installation::Absent)
    }

    /// What no deploy of the release `name` could run with, `rows` being every row's name.
    pub(super) fn problems(&self, name: &str, rows: &BTreeSet<String>) -> Vec<String> {
        let mut problems = Vec::new();
        let turns = self.after.iter().filter(|a| a.kind() == Kind::Turn).count();
        if turns > 1 {
            problems.push(format!(
                "[release.{name}.deploy]: after has {turns} checks of kind \"turn\": a turn spends \
                 money, so a list holds at most one"
            ));
        }
        if turns > 0 && self.after.last().map(After::kind) != Some(Kind::Turn) {
            problems.push(format!(
                "[release.{name}.deploy]: the check of kind \"turn\" must come last in after: it is \
                 sent once the others hold"
            ));
        }
        // `paths` takes both: here one would free every file, and the other exclude none.
        let bad = |prefix: &String| prefix.is_empty() || prefix.starts_with('!');
        if self.config_free.iter().any(bad) {
            problems.push(format!(
                "[release.{name}.deploy]: config_free takes path prefixes, such as \
                 \"apps/example/\", none empty and none that starts with \"!\""
            ));
        }
        if let Some(client) = &self.client
            && (client.row == name || !rows.contains(&client.row))
        {
            problems.push(format!(
                "[release.{name}.deploy.client]: row {:?} names no other release in these settings",
                client.row
            ));
        }
        problems.extend(self.client.iter().flat_map(|client| client.problems(name)));
        problems
    }

    /// The row whose release a deploy waits for.
    pub(super) fn client_row(&self) -> Option<&str> {
        self.client.as_ref().map(|client| client.row.as_str())
    }

    /// The declared checks, in order.
    fn checks(&self) -> impl Iterator<Item = (Check, &After)> {
        self.after
            .iter()
            .enumerate()
            .map(|(at, after)| (Check::After(at, after.kind()), after))
    }

    fn argo_steps(&self) -> impl Iterator<Item = Check> {
        Check::ARGO
            .into_iter()
            .filter(|check| *check != Check::Pods || !self.no_pod)
    }

    /// Every step of the live check, in order: Argo CD's, then the declared checks.
    fn steps(&self) -> impl Iterator<Item = Check> {
        let after = self.checks().map(|(check, _)| check);
        self.argo_steps().chain(after)
    }

    fn turn(&self) -> Option<(Check, &condition::Turn)> {
        self.checks().find_map(|(check, after)| match after {
            After::Turn(turn) => Some((check, turn)),
            After::Http(_) | After::Probe(_) => None,
        })
    }
}

/// A release's core tag, in its repository.
pub(super) struct Tagged<'a> {
    pub(super) repository: &'a str,
    pub(super) tag: &'a str,
}

/// The newest ready releases a pass goes by.
pub(super) struct Newest<'a> {
    /// The row's own.
    pub(super) released: Option<&'a super::Tags>,
    /// The one of the row its `client` table names.
    pub(super) client: Option<Tagged<'a>>,
    /// That row itself.
    pub(super) row: Option<&'a super::Release>,
}

/// What the deploy fills its templates with.
struct Pins<'a> {
    core: &'a str,
    chart: Option<&'a str>,
    digest: &'a str,
}

impl Pins<'_> {
    fn fill(&self, template: &str) -> String {
        template
            .replace("{core}", self.core)
            .replace("{chart}", self.chart.unwrap_or_default())
            .replace("{digest}", self.digest)
    }
}

/// The repository an image reference names, without its tag and digest. A colon before the last
/// slash is a registry's port.
fn repository(image: &str) -> &str {
    let name = image.split_once('@').map_or(image, |(name, _)| name);
    match name.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => repository,
        _ => name,
    }
}

/// What a template's holes are filled with, in [`Pins`] order.
const HOLES: [&str; 3] = ["{core}", "{chart}", "{digest}"];

/// The holes `template` reads off `line`, each with its index in [`HOLES`]: every literal part
/// of the template matches, and each hole is at least one character, up to the next literal or
/// the template's end.
/// None when the line is another, or two holes touch and cannot be told apart.
fn unfill(template: &str, line: &str) -> Option<Vec<(usize, String)>> {
    unfill_with(template, line, None)
}

fn unfill_with(template: &str, line: &str, extra: Option<&str>) -> Option<Vec<(usize, String)>> {
    let next = |text: &str| {
        HOLES
            .into_iter()
            .chain(extra)
            .enumerate()
            .filter_map(|(i, hole)| Some((text.find(hole)?, i, hole.len())))
            .min()
    };
    let (mut template, mut line) = (template, line);
    let mut found = Vec::new();
    while let Some((at, i, len)) = next(template) {
        line = line.strip_prefix(&template[..at])?;
        template = &template[at + len..];
        let after = next(template).map(|(at, ..)| at);
        let literal = &template[..after.unwrap_or(template.len())];
        let value = match after {
            // The last hole runs to the template's end.
            None => line.strip_suffix(literal)?.len(),
            Some(_) if literal.is_empty() => return None,
            Some(_) => line.find(literal)?,
        };
        if value == 0 {
            return None;
        }
        found.push((i, line[..value].to_owned()));
        line = &line[value..];
    }
    (line == template).then_some(found)
}

/// A release a pin file names, read back through the templates that wrote it.
struct Pinned {
    /// Its core tag.
    tag: String,
    /// What the templates were filled with: the core and chart versions and the digest.
    core: String,
    chart: Option<String>,
    digest: String,
}

/// The holes the pin file `text` fills through `templates`, in [`HOLES`] order: each template
/// matches one of its lines, trimmed, and every hole reads the same wherever it is. A template
/// that reads two ways takes the lines absent from the other release's file, when given.
/// Reading a file alone, only a version can fill a chart pin. None when a template matches
/// no line or the pins still read two ways. A missing hole stays empty.
fn pinned(
    templates: &[String],
    text: &str,
    unchanged: Option<&str>,
) -> Option<[Option<String>; 3]> {
    let mut holes: [Option<String>; 3] = Default::default();
    for template in templates {
        let matches = |left: Option<&str>| {
            let mut read: Vec<Vec<(usize, String)>> = text
                .lines()
                .filter(|line| left.is_none_or(|other| !holds(other, &[(*line).to_owned()])))
                .filter_map(|line| unfill(template.trim(), line.trim()))
                .collect();
            read.sort();
            read.dedup();
            read
        };
        let mut read = matches(None);
        if let Some(other) = unchanged {
            if read.len() > 1 {
                read = matches(Some(other));
            }
        } else {
            // Argo's targetRevision also names Git branches. Keep every competing
            // chart version and never discard a conflicting image digest.
            read.retain(|fields| match fields.as_slice() {
                [(i, value)] if HOLES[*i] == "{chart}" => Version::parse(value).is_some(),
                _ => true,
            });
        }
        let [found] = <[_; 1]>::try_from(read).ok()?;
        for (i, value) in found {
            match &holes[i] {
                Some(seen) if *seen != value => return None,
                _ => holes[i] = Some(value),
            }
        }
    }
    Some(holes)
}

impl Pinned {
    /// The release the pin file `text` pins, as [`pinned`] reads it.
    fn read(release: &super::Release, s: &Settings, text: &str, unchanged: &str) -> Option<Self> {
        let [Some(core), chart, Some(digest)] = pinned(&s.lines, text, Some(unchanged))? else {
            return None;
        };
        if chart.is_some() != release.chart_tag_prefix.is_some() {
            return None;
        }
        Some(Self {
            tag: format!("{}{core}", release.tag_prefix),
            core,
            chart,
            digest,
        })
    }

    fn pins(&self) -> Pins<'_> {
        Pins {
            core: &self.core,
            chart: self.chart.as_deref(),
            digest: &self.digest,
        }
    }

    /// The flight that puts it back after `back`, at `stage`, with `carried`.
    fn flight(&self, s: &Settings, stage: Stage, back: Back, carried: Carried) -> Flight {
        let pins = self.pins();
        Flight {
            core: self.tag.clone(),
            raise: None,
            chart_version: pins.chart.map(str::to_owned),
            digest: pins.digest.to_owned(),
            branch: pins.fill(&s.branch),
            lines: s.lines.iter().map(|line| pins.fill(line)).collect(),
            stage,
            back: Some(back),
            carried,
            pull: None,
            waits: None,
        }
    }
}

/// Every one of `lines` is a line of `text`, both trimmed.
fn holds(text: &str, lines: &[String]) -> bool {
    lines
        .iter()
        .all(|line| text.lines().any(|had| had.trim() == line.trim()))
}

fn is_digest(word: &str) -> bool {
    word.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The digest the release names for `image` under its "Container images" heading: on the line
/// with a word that is exactly `image`, the `sha256:` digest written after it or beside it. A
/// tag that only starts with `image` is another image.
fn digest(body: &str, image: &str) -> Option<String> {
    body.lines()
        .skip_while(|line| !line.contains("Container images"))
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('#'))
        .find_map(|line| {
            let words: Vec<&str> = line
                .split(|c: char| c.is_whitespace() || "`|,;()[]<>*".contains(c))
                .filter(|word| !word.is_empty())
                .collect();
            let named = words
                .iter()
                .any(|word| word.split('@').next() == Some(image));
            named
                .then(|| {
                    words
                        .iter()
                        .filter_map(|word| word.rsplit('@').next())
                        .find(|word| is_digest(word))
                })
                .flatten()
                .map(str::to_owned)
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Open,
    Update,
    Merge,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Update => "update",
            Self::Merge => "merge",
        }
    }

    /// The action a run's name gives.
    fn named(word: &str) -> Option<Self> {
        [Self::Open, Self::Update, Self::Merge]
            .into_iter()
            .find(|action| action.as_str() == word)
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A run of the deploy workflow, as its name tells it: `deploy <branch> <action> <head>`.
fn titled(run: &Run) -> Option<(&str, &str, &str)> {
    let mut words = run.display_title.split_whitespace();
    if words.next()? != "deploy" {
        return None;
    }
    let named = (words.next()?, words.next()?, words.next()?);
    words.next().is_none().then_some(named)
}

/// A run of the workflow for `branch` that is queued or running.
fn in_flight<'a>(runs: &'a [Run], branch: &str) -> Option<&'a Run> {
    runs.iter()
        .filter(|run| run.ended().is_none())
        .find(|run| titled(run).is_some_and(|(b, ..)| b == branch))
}

/// The deploy of one release, kept until it ends.
#[derive(Clone, Deserialize, Serialize)]
struct Flight {
    /// The release's core tag.
    core: String,
    /// The client version this deploy raises the app's oldest accepted one to, or puts back
    /// from: its release is already deployed, and `lines` is the client's line alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raise: Option<Version>,
    /// The chart version the deployed app must run on.
    #[serde(skip_serializing_if = "Option::is_none")]
    chart_version: Option<String>,
    /// `sha256:<hex>`, the image the pods must run.
    digest: String,
    branch: String,
    lines: Vec<String>,
    stage: Stage,
    /// The deploy whose live check failed, when this flight puts the previous release back.
    #[serde(default)]
    back: Option<Back>,
    /// What its branch takes beside the pins: every action sends it.
    #[serde(default)]
    carried: Carried,
    /// Its pull request, once one was seen open.
    #[serde(default)]
    pull: Option<u64>,
    /// The wait for a person to merge it, until it merges.
    #[serde(default)]
    waits: Option<Waits>,
}

/// A pull request with a green render check that a person must merge.
#[derive(Clone, Deserialize, Serialize)]
struct Waits {
    pull: u64,
    /// What it changes that is neither the pin file nor in `config_free`.
    files: Vec<String>,
    /// Since when, in Unix seconds.
    since: u64,
}

impl Waits {
    fn told(&self, repository: &str) -> String {
        format!(
            "waiting for a person to merge pull request {} of {repository}: its render check \
             passed, and it changes files not in config_free: {}",
            self.pull,
            self.files.join(", ")
        )
    }
}

impl Flight {
    /// Whether it merged, or puts something back after a deploy that did.
    fn went_live(&self) -> bool {
        self.back.is_some()
            || matches!(
                self.stage,
                Stage::Live(_) | Stage::Earlier(_) | Stage::Failed { .. }
            )
    }

    /// Its pull request's merge commit and when it merged, at whatever head; none when it did
    /// not. An older pull request of the same branch is another deploy's.
    fn merged(&self, pulls: &[Pull]) -> Option<(String, String)> {
        pulls.iter().find(|p| Some(p.number) == self.pull)?.merged()
    }

    /// A branch can be reused. Only consider its newest pull, and require the release's
    /// pins including the digest at both the merge and main, even if Argo shows the merge.
    fn earlier(&self, pulls: &[Pull], gh: &Gh<'_>, s: &Settings) -> Result<Option<Live>, Unread> {
        if self.pull.is_some() || self.back.is_some() || self.raise.is_some() {
            return Ok(None);
        }
        let Some(pull) = pulls.iter().max_by_key(|p| p.number) else {
            return Ok(None);
        };
        let ("closed", Some(merge), Some(at)) =
            (pull.state.as_str(), &pull.merge_commit_sha, &pull.merged_at)
        else {
            return Ok(None);
        };
        if !self.pinned_at(gh, s, merge)? || !self.pinned_at(gh, s, &gh.main()?)? {
            return Ok(None);
        }
        let since = merged_since(&s.repository, at);
        Ok(Some(Live::new(merge.clone(), since, Duration::ZERO)))
    }

    fn pinned_at(&self, gh: &Gh<'_>, s: &Settings, commit: &str) -> Result<bool, Unread> {
        // A nested image can still have the expected digest after the app's pin changed.
        // With no known pull, refuse a file whose templates read more than one way.
        let matches = gh.file(&s.file, commit)?.is_some_and(|text| {
            holds(&text, &self.lines)
                && matches!(pinned(&s.lines, &text, None), Some([_, _, Some(digest)]) if digest == self.digest)
        });
        if !matches {
            tracing::info!(
                "cm run: deploy: {} at {commit} does not unambiguously pin {} with {}",
                s.file,
                self.core,
                self.digest
            );
        }
        Ok(matches)
    }

    /// Goes on to the live check of `merge`, with `spent` of its time gone.
    fn live(&mut self, merge: String, since: u64, spent: Duration) {
        self.waits = None;
        self.stage = Stage::Live(Live::new(merge, since, spent));
    }

    /// What a rollback puts back, as its line names it.
    fn restores(&self) -> String {
        match self.raise {
            None => self.core.clone(),
            Some(_) => quoted(&self.lines),
        }
    }

    fn pins<'a>(&'a self, release: &super::Release) -> Pins<'a> {
        Pins {
            core: release.bare(&self.core),
            chart: self.chart_version.as_deref(),
            digest: &self.digest,
        }
    }
}

/// The deploy of the release `core`, or its raise to the client `raise`, as a line names it.
fn subject(core: &str, raise: Option<Version>) -> String {
    match raise {
        None => format!("the deploy of {core}"),
        Some(client) => format!("the raise of its oldest accepted client to {client}"),
    }
}

/// Pin lines, as a line of the log names them.
fn quoted(lines: &[String]) -> String {
    format!("`{}`", lines.join("`, `"))
}

/// A deploy whose live check failed, and how the release before it came back.
#[derive(Clone, Deserialize, Serialize)]
struct Back {
    /// The failed release's core tag: it ends with the rollback, and is not deployed again.
    core: String,
    /// The failed deploy's merge commit.
    merge: String,
    /// Where its live check failed: `at step N (...): what it saw`.
    failed: String,
    /// The failed release's pin lines: while `main` holds them, it is what runs.
    #[serde(default)]
    lines: Vec<String>,
    how: How,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum How {
    /// cm opened and merged a rollback.
    Rollback,
    /// `main` no longer pinned the failed release: what it pins is checked instead.
    Found,
}

impl Back {
    /// The pin file at `main` if it no longer holds the failed deploy's lines.
    fn changed_pins(
        &self,
        gh: &Gh<'_>,
        s: &Settings,
        main: &str,
    ) -> Result<Option<String>, Unread> {
        let pinned = gh.file(&s.file, main)?.unwrap_or_default();
        Ok((!holds(&pinned, &self.lines)).then_some(pinned))
    }

    /// The one line the owner is told: what failed, a release's deploy or its raise to `raise`,
    /// then `outcome`.
    fn told(&self, repo: &str, raise: Option<Version>, outcome: &str) -> String {
        format!(
            "{repo}: {} failed {}; it merged as {}. {outcome}",
            subject(&self.core, raise),
            self.failed,
            self.merge
        )
    }

    /// What was put back, for the line.
    fn put(&self, restored: &str, merge: &str) -> String {
        match self.how {
            How::Rollback => format!("Rolled back to {restored}, merged as {merge}"),
            How::Found => format!("main had already gone back to {restored}, at {merge}"),
        }
    }

    /// What stays when nothing is put back: the failed release, or the raised line.
    fn stays(&self, raise: Option<Version>) -> String {
        match raise {
            None => self.core.clone(),
            Some(_) => quoted(&self.lines),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// A dispatch of `action` with `head` as `expected_head`, recorded at `at` before it is
    /// made. `base` is the tip of `main` seen for the last open or update.
    Run {
        action: Action,
        head: String,
        base: String,
        at: u64,
    },
    /// The pull request waits for its render check. Its branch may include a newer
    /// `main` than the `base` seen at dispatch.
    Pull {
        base: String,
        since: u64,
        /// A followed update can also reach this stage without a known pull number.
        #[serde(default)]
        after: Option<Action>,
    },
    Live(Live),
    /// An earlier merge found after open. A separate stage keeps older runners from
    /// mistaking it for a merge they may roll back.
    Earlier(Live),
    /// The live check after the merge failed: the next pass puts the previous release back.
    Failed {
        merge: String,
        /// `at step N (...): what it saw`.
        failed: String,
    },
}

/// The live check after the merge.
#[derive(Clone, Deserialize, Serialize)]
struct Live {
    merge: String,
    /// When the pull request merged.
    since: u64,
    /// The time from the merge the loop spent looking: it ends at [`DEADLINE`].
    #[serde(default)]
    spent: Duration,
    /// The parent app's one refresh was made.
    refreshed: bool,
    /// Since when the deployed app's operation was seen stuck on the old chart.
    stuck: Option<u64>,
    /// Its one terminate was made.
    terminated: bool,
    #[serde(default)]
    asked: Asked,
    /// Where each check stood at the last look, in order.
    #[serde(default)]
    checks: Vec<Condition>,
}

/// Where the check's one turn stands. Only a turn the loop's own stop cut off is asked again.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Asked {
    #[default]
    No,
    /// Open since `sent`, in Unix seconds.
    Once { sent: u64 },
    /// The loop stopped while it was open: the next one is the last.
    Cut,
    /// The last one, open since `sent`.
    Again { sent: u64 },
    /// The turn succeeded. Only the final pin check on main remains.
    Answered,
}

impl Live {
    fn new(merge: String, since: u64, spent: Duration) -> Self {
        Self {
            merge,
            since,
            spent,
            refreshed: false,
            stuck: None,
            terminated: false,
            asked: Asked::No,
            checks: Vec::new(),
        }
    }

    /// Keeps where each check stands: as `looks` found those looked at, and `unknown` for the
    /// rest of the settings' own, which wait for these.
    fn stand(&mut self, s: &Settings, looks: &[(Check, Read)]) {
        let was = std::mem::take(&mut self.checks);
        self.checks = s
            .steps()
            .map(|check| {
                let name = check.to_string();
                let was = was.iter().find(|was| was.is(&name));
                match looks.iter().find(|(looked, _)| *looked == check) {
                    Some((_, read)) => Condition::new(was, name, read),
                    None => {
                        let waits = "not looked at: it waits for the checks before it";
                        Condition::new(was, name, &Read::Unread(waits.to_owned()))
                    }
                }
            })
            .collect();
    }

    /// Keeps where `check` alone stands.
    fn note(&mut self, check: Check, read: &Read) {
        let name = check.to_string();
        if let Some(kept) = self.checks.iter_mut().find(|kept| kept.is(&name)) {
            *kept = Condition::new(Some(kept), name, read);
        }
    }

    /// The last checks to hold, when all do and the minutes ran out before they did.
    fn late(&self, s: &Settings) -> Unmet {
        let last = self.checks.iter().map(Condition::since).max();
        let late = s
            .steps()
            .zip(&self.checks)
            .filter(|(_, kept)| Some(kept.since()) == last)
            .map(|(check, _)| (check, format!("it holds, but {}", ran_out())));
        Unmet(late.collect())
    }

    /// What is spent once `look` counts too, but no more of it than has passed since the merge.
    fn with(&self, look: Duration) -> Duration {
        self.spent + since(self.since, now(), look)
    }

    /// What is left of the [`DEADLINE`] this far into the look `watch` times.
    fn left(&self, watch: &Watch) -> Duration {
        DEADLINE.saturating_sub(self.with(watch.time()))
    }
}

/// Why a live check fails with nothing left to wait for.
fn ran_out() -> String {
    format!(
        "the {} minutes of looking from the merge ran out first",
        DEADLINE.as_secs() / 60
    )
}

/// A step of the live check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Parent,
    App,
    Pods,
    /// The check at this place, from 0, of the settings' `after` list.
    After(usize, Kind),
}

impl Check {
    /// The numbers of the Argo CD steps stay reserved even when one is skipped.
    const ARGO: [Self; 3] = [Self::Parent, Self::App, Self::Pods];
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parent => f.write_str("step 1 (the parent app)"),
            Self::App => f.write_str("step 2 (the deployed app)"),
            Self::Pods => f.write_str("step 3 (the pods)"),
            Self::After(at, kind) => write!(f, "step {} ({kind})", Self::ARGO.len() + 1 + at),
        }
    }
}

/// Every check looked at that does not hold, each with what it showed.
struct Unmet(Vec<(Check, String)>);

impl Unmet {
    fn one(check: Check, saw: String) -> Self {
        Self(vec![(check, saw)])
    }
}

impl fmt::Display for Unmet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, (check, saw)) in self.0.iter().enumerate() {
            let and = if at > 0 { "; " } else { "" };
            write!(f, "{and}{check}: {saw}")?;
        }
        Ok(())
    }
}

/// Why a deploy ended without the new version serving.
enum Failure {
    NoDigest {
        tag: String,
        image: String,
    },
    /// The forge refused a dispatch.
    Rejected {
        action: Action,
        why: String,
    },
    Unseen {
        action: Action,
        head: String,
    },
    Ended {
        action: Action,
        run: u64,
        conclusion: String,
        carried: Carried,
    },
    NoPull {
        branch: String,
    },
    PinsMoved {
        main: String,
    },
    Render {
        head: String,
        conclusion: String,
    },
    RenderLate {
        head: String,
    },
    Unmerged {
        branch: String,
    },
    Live(Unmet),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDigest { tag, image } => write!(
                f,
                "the release {tag} names no digest for {image} under Container images"
            ),
            Self::Rejected { action, why } => {
                write!(f, "the forge refused the {action} dispatch: {why}")
            }
            Self::Unseen { action, head } => write!(
                f,
                "the {action} dispatch at {head} showed no run in {} minutes",
                UNSEEN.as_secs() / 60
            ),
            Self::Ended {
                action,
                run,
                conclusion,
                carried,
            } => write!(f, "the {action} run {run} ended {conclusion}{carried}"),
            Self::NoPull { branch } => write!(f, "no pull request is open from {branch}"),
            Self::PinsMoved { main } => {
                write!(f, "main at {main} no longer confirms the release's pins")
            }
            Self::Render { head, conclusion } => write!(
                f,
                "the render check on {head} ended {conclusion}; the release may need a config \
                 change in the deploy repository, whose branch a card names on a line `Deploy \
                 config: <branch>`"
            ),
            Self::RenderLate { head } => write!(
                f,
                "the render check on {head} did not finish in {} minutes",
                DEADLINE.as_secs() / 60
            ),
            Self::Unmerged { branch } => {
                write!(
                    f,
                    "the merge run succeeded and no pull request from {branch} is merged"
                )
            }
            Self::Live(unmet) => write!(f, "at {unmet}"),
        }
    }
}

/// Why nothing is opened yet.
enum Hold {
    /// No released client is known to read what the release serves.
    Client(String),
    /// The config the release's cards name is not all there.
    Config(String),
}

/// Where a pass stopped.
enum Step {
    NotInstalled(String),
    Held {
        tag: String,
        hold: Hold,
    },
    /// The newest deploy, of the release `failed`, merged and failed, and the settings do not go
    /// past it.
    Stopped {
        tag: String,
        failed: String,
        until: String,
    },
    /// Every release is deployed, and the oldest accepted client stays as it is.
    Unraised(String),
    /// The raise to `client` is open, and the loop has not run that long enough to go on with it.
    Unsettled {
        client: Version,
    },
    InFlight {
        run: u64,
        branch: String,
    },
    Dispatched {
        action: Action,
        branch: String,
        head: String,
    },
    Unlisted {
        action: Action,
        head: String,
    },
    /// A run of the dispatch it would make was already made, and is followed instead.
    Made {
        action: Action,
        run: u64,
    },
    Running {
        action: Action,
        run: u64,
    },
    Merging(String),
    Render {
        head: String,
    },
    /// Only a person merges the pull request.
    Person(String),
    Waiting(Unmet),
    /// Argo CD or the forge gave no answer: the pass's time does not count. `others` are the
    /// other checks that do not hold.
    Unanswered {
        check: Check,
        saw: String,
        others: Unmet,
    },
    Refreshed(String),
    Terminated {
        app: String,
        chart: String,
    },
    /// All but the turn holds, and a loop told to stop does not ask it.
    Unasked,
    Sent,
    Answering {
        seconds: u64,
    },
    /// The live check failed; the next pass puts the previous release back.
    Failing {
        subject: String,
        failed: String,
    },
    /// `main` no longer pins the failed release: the release it pins is checked instead.
    Found {
        main: String,
        tag: String,
    },
    /// Nothing is in flight, and a loop told to stop begins nothing.
    Stopping,
    /// The deploy ended, and its line was logged.
    Ended,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled(file) => write!(f, "not installed in {file}"),
            Self::Held { tag, hold } => {
                write!(
                    f,
                    "holding the deploy of {tag}, with nothing opened, until "
                )?;
                match hold {
                    Hold::Client(why) => write!(f, "a released client can read it: {why}"),
                    Hold::Config(why) => write!(f, "the config its cards need is known: {why}"),
                }
            }
            Self::Stopped { tag, failed, until } => write!(
                f,
                "not deploying {tag}: the deploy of {failed} merged and then failed. {until}"
            ),
            Self::Unraised(why) => write!(f, "not raising the oldest accepted client: {why}"),
            Self::Unsettled { client } => write!(
                f,
                "the raise to {client} waits unmerged: this loop has not run cm {client} or newer \
                 for {} hours since it last ran an older one; close its pull request to let the \
                 next release go first",
                raise::SETTLED_HOURS
            ),
            Self::InFlight { run, branch } => write!(
                f,
                "deploy run {run} for {branch} is queued or running; waiting for it"
            ),
            Self::Dispatched {
                action,
                branch,
                head,
            } => write!(f, "dispatched {action} of {branch} at {head}"),
            Self::Unlisted { action, head } => write!(
                f,
                "made the {action} dispatch at {head}, and the forge does not show it yet"
            ),
            Self::Made { action, run } => {
                write!(f, "the {action} run {run} was already made; following it")
            }
            Self::Running { action, run } => write!(f, "waiting for the {action} run {run}"),
            Self::Merging(row) => write!(
                f,
                "waiting for {row} to merge its change to the same pin file"
            ),
            Self::Render { head } => write!(f, "waiting for the render check on {head}"),
            Self::Person(what) => f.write_str(what),
            Self::Waiting(unmet) => write!(f, "waiting at {unmet}"),
            Self::Unanswered { check, saw, others } => {
                write!(
                    f,
                    "no answer at {check}, and the time until there is one does not count: {saw}"
                )?;
                if others.0.is_empty() {
                    return Ok(());
                }
                write!(f, "; waiting at {others}")
            }
            Self::Refreshed(app) => write!(f, "refreshed the parent app {app}"),
            Self::Terminated { app, chart } => {
                write!(
                    f,
                    "terminated the operation of {app} stuck on chart {chart}"
                )
            }
            Self::Unasked => f.write_str(
                "every other check holds, and this loop is stopping, so the next one asks the turn",
            ),
            Self::Stopping => {
                f.write_str("this loop is stopping, so the next one begins the deploy")
            }
            Self::Sent => f.write_str("sent the check's turn; waiting for its answer"),
            Self::Answering { seconds } => {
                write!(
                    f,
                    "waiting for the check's answer, sent {seconds} seconds ago"
                )
            }
            Self::Failing { subject, failed } => write!(f, "{subject} failed {failed}"),
            Self::Found { main, tag } => write!(
                f,
                "main at {main} no longer pins the failed release; checking the release it pins, \
                 {tag}"
            ),
            Self::Ended => f.write_str("the deploy ended"),
        }
    }
}

/// Why a pass could not tell where the deploy stands, or could not move it.
enum Problem {
    Forge(Failed),
    /// Argo CD or the forge gave no answer at all.
    Silent(String),
    /// A dispatch that may have been made: its run is waited for.
    Unanswered {
        action: Action,
        failed: Failed,
    },
    Argo(String),
    /// A file the settings name.
    File(String),
    State(Box<Error>),
}

impl From<Failed> for Problem {
    fn from(failed: Failed) -> Self {
        Self::Forge(failed)
    }
}

impl From<Unread> for Problem {
    fn from(unread: Unread) -> Self {
        match unread {
            Unread::Silent(why) => Self::Silent(why),
            Unread::Failed(failed) => Self::Forge(failed),
        }
    }
}

impl Step {
    fn stood(&self) -> Stood {
        let what = self.to_string();
        match self {
            // The pass saw nothing, so the step's clock goes on behind the outage.
            Self::Unanswered { .. } => Stood::Error {
                key: "silent",
                what,
            },
            // Each client release, or branch pushed, changes the reason, not the hold.
            Self::Held { hold, .. } => Stood::Step {
                key: match hold {
                    Hold::Client(_) => "held",
                    Hold::Config(_) => "config",
                }
                .to_owned(),
                what,
            },
            // The report says it at once.
            Self::Person(_) => Stood::Idle(None),
            // The failed deploy is told, with the key to set, for as long as it holds.
            Self::Stopped { .. } => Stood::Idle(None),
            // A raise can wait for hours, or for a later release: nothing stands still.
            Self::Unraised(_) => Stood::Idle(None),
            // The next loop goes on with it.
            Self::Unasked | Self::NotInstalled(_) => Stood::Idle(Some(what)),
            Self::Stopping => Stood::Stopping,
            // The seconds since it was sent are for the log: the step is the same one.
            Self::Answering { .. } => {
                let what = "waiting for the check's answer".to_owned();
                Stood::Step {
                    key: what.clone(),
                    what,
                }
            }
            _ => Stood::Step {
                key: what.clone(),
                what,
            },
        }
    }
}

impl Problem {
    fn stood(&self) -> Stood {
        Stood::Error {
            key: match self {
                Self::Forge(_) => "forge",
                Self::Silent(_) => "silent",
                Self::Unanswered { .. } => "unanswered",
                Self::Argo(_) => "argo",
                Self::File(_) => "file",
                Self::State(_) => "state",
            },
            what: self.to_string(),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Silent(why) => f.write_str(why),
            Self::Forge(failed) => write!(f, "{failed}"),
            Self::Unanswered { action, failed } => write!(
                f,
                "the {action} dispatch got no clear answer ({failed}); waiting for its run"
            ),
            Self::Argo(why) => write!(f, "Argo CD: {why}"),
            Self::File(why) => f.write_str(why),
            Self::State(error) => write!(f, "{error}"),
        }
    }
}

/// What `deploy.json` in the state directory keeps.
#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Kept {
    flight: Option<Flight>,
    /// The newest deploys that ended, newest last.
    #[serde(default)]
    ended: Vec<Ended>,
    /// The newest raises of the oldest accepted client that ended, newest last, each `tag` the
    /// client's version.
    #[serde(default)]
    raised: Vec<Ended>,
    /// The versions of cm this loop ran, for the raise.
    #[serde(default)]
    ran: Vec<Ran>,
    /// Owner cards not filed yet, each tried again every pass until it is.
    #[serde(default)]
    cards: Vec<OwnerCard>,
    /// Whether a released client reads the newest release, as last looked at before its deploy.
    #[serde(default)]
    client: Option<Condition>,
}

impl Kept {
    pub(super) fn in_flight(&self) -> bool {
        self.flight.is_some()
    }

    fn merging(&self) -> bool {
        self.flight.as_ref().is_some_and(|flight| {
            matches!(
                flight.stage,
                Stage::Run {
                    action: Action::Merge,
                    ..
                }
            )
        })
    }

    /// The core tag of the newest deploy that did not fail. It runs unless a later one failed
    /// after its merge and could not be rolled back.
    pub(super) fn live(&self) -> Option<&str> {
        let deployed = self.ended.iter().rev().find(|e| e.failed.is_none())?;
        Some(&deployed.tag)
    }

    /// The core tag of the newest deploy when it merged and then failed. Nothing is deployed
    /// after it until the settings go past it, so no newer entry hides it.
    fn fallen(&self) -> Option<&str> {
        let last = self.ended.last()?;
        let fallen = last.failed.as_ref()?;
        fallen.merged.then_some(last.tag.as_str())
    }
}

/// How the row goes on after the deploy of `version` merged and failed.
fn until(release: &super::Release, version: &str) -> String {
    format!(
        "Nothing more is deployed until [release.{}.deploy] says past = \"{version}\".",
        release.name
    )
}

/// An owner card to file in `owner_cards`.
#[derive(Clone, Deserialize, Serialize)]
struct OwnerCard {
    card: Id,
    /// Its file's text, less the `name` and `relies_on` it is given when it is filed.
    text: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Ended {
    /// The core tag of the release.
    tag: String,
    /// The line the webhook has not taken yet.
    untold: Option<String>,
    /// How a deploy that did not leave this release running ended, a rolled back one included.
    #[serde(default)]
    failed: Option<Fallen>,
    /// What passed the live check. None in a journal from before it was kept, too.
    #[serde(default)]
    passed: Option<Passed>,
}

/// What a deploy that passed its live check runs beside its core version.
#[derive(Clone, Deserialize, Serialize)]
struct Passed {
    chart_version: Option<String>,
    digest: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Fallen {
    line: String,
    at: u64,
    /// It failed after its merge. False in a journal from before it was kept, too.
    #[serde(default)]
    merged: bool,
}

/// How a deploy ended, for `deploy.json`.
enum Ending {
    Deployed(Passed),
    Failed,
    /// A raise `main` moved past: nothing was written, and it may be opened again.
    Dropped,
}

struct Store<'a> {
    file: &'a mut super::state::File<Kept>,
    rows: &'a [super::Release],
    name: &'a str,
    kept: Kept,
    /// The cm that makes the pass.
    running: Version,
    /// Asked just before anything new begins, since the reads that lead there are slow.
    interrupt: &'a mut Interrupt,
}

impl Store<'_> {
    /// The newest client the loop has run long enough for the app to refuse older ones.
    fn settled(&self) -> Option<Version> {
        raise::settled(&self.kept.ran, self.running, now())
    }

    fn save(&mut self) -> Result<(), Problem> {
        self.file
            .put(self.name, self.kept.clone())
            .map_err(|e| Problem::State(Box::new(e)))
    }

    fn keep(&mut self, flight: Flight) -> Result<(), Problem> {
        self.kept.flight = Some(flight);
        self.save()
    }

    /// Save a live check without changing which merges can be rolled back.
    fn keep_live(&mut self, flight: &Flight, live: &Live) -> Result<(), Problem> {
        let stage = match flight.stage {
            Stage::Earlier(_) => Stage::Earlier(live.clone()),
            _ => Stage::Live(live.clone()),
        };
        self.keep(Flight {
            stage,
            ..flight.clone()
        })
    }

    /// Ends the deploy of `tag`, or the raise in flight: logs its line, and keeps it for the
    /// webhook when there is one.
    fn end(
        &mut self,
        release: &super::Release,
        tag: &str,
        ending: Ending,
        mut line: String,
    ) -> Result<Step, Problem> {
        let flight = self.kept.flight.take();
        let merged = flight.as_ref().is_some_and(Flight::went_live);
        let raise = flight.and_then(|flight| flight.raise);
        let failed = matches!(ending, Ending::Failed);
        // Said once, here: the status file and the webhook show this line as it is.
        if failed && merged && raise.is_none() {
            line = format!("{line} {}", until(release, release.bare(tag)));
        }
        tracing::info!("cm run: deploy: {line}");
        let untold = release.tells(failed).then(|| line.clone());
        let (tag, ended) = match raise {
            Some(client) => (client.to_string(), &mut self.kept.raised),
            None => (tag.to_owned(), &mut self.kept.ended),
        };
        let (passed, failed) = match ending {
            Ending::Deployed(passed) => (Some(passed), None),
            Ending::Failed => {
                let at = now();
                (None, Some(Fallen { line, at, merged }))
            }
            Ending::Dropped => (None, None),
        };
        ended.push(Ended {
            tag,
            untold,
            failed,
            passed,
        });
        let over = ended.len().saturating_sub(ENDED);
        ended.drain(..over);
        self.save()?;
        Ok(Step::Ended)
    }

    /// Ends the deploy of `tag` as failed. A failed live check is kept for the rollback instead,
    /// and a rollback that fails ends the release it would have put back after, never tried
    /// again.
    fn fail(
        &mut self,
        release: &super::Release,
        tag: &str,
        failure: Failure,
    ) -> Result<Step, Problem> {
        let repo = &release.repository;
        let raise = self.kept.flight.as_ref().and_then(|flight| flight.raise);
        if let Some(flight) = self.kept.flight.clone() {
            let merged = match &flight.stage {
                Stage::Live(live) => Some(live.merge.clone()),
                _ => None,
            };
            if let Some(back) = &flight.back {
                // Merged, what was put back is what runs; else the failed release still is.
                let outcome = match merged {
                    Some(merge) => format!(
                        "{}: its live check failed {failure}. Nothing more is tried: the app is \
                         down and needs the owner.",
                        back.put(&flight.restores(), &merge)
                    ),
                    None => format!(
                        "The rollback to {} failed: {failure}. Nothing more is tried: {} stays up \
                         and needs the owner.",
                        flight.restores(),
                        back.stays(raise)
                    ),
                };
                return self.end(
                    release,
                    &back.core,
                    Ending::Failed,
                    back.told(repo, raise, &outcome),
                );
            }
            if let (Some(merge), Failure::Live(_)) = (merged, &failure) {
                let failed = failure.to_string();
                self.keep(Flight {
                    stage: Stage::Failed {
                        merge,
                        failed: failed.clone(),
                    },
                    ..flight
                })?;
                return Ok(Step::Failing {
                    subject: subject(tag, raise),
                    failed,
                });
            }
        }
        let subject = subject(tag, raise);
        let mut line = match failure {
            Failure::Live(unmet) => format!("{repo}: {subject} failed at {unmet}"),
            other => format!("{repo}: {subject} failed: {other}"),
        };
        if let Some(Stage::Earlier(live)) = self.kept.flight.as_ref().map(|f| &f.stage) {
            line = format!(
                "{line}. No rollback was attempted for earlier merge {}.",
                live.merge
            );
        }
        self.end(release, tag, Ending::Failed, line)
    }
}

/// When a pull request merged, in Unix seconds and never later than now. A time that does not
/// read counts from now, and the log says so.
fn merged_since(repo: &str, merged_at: &str) -> u64 {
    let now = now();
    match OffsetDateTime::parse(merged_at, &Rfc3339) {
        Ok(at) => u64::try_from(at.unix_timestamp()).map_or(0, |at| at.min(now)),
        Err(e) => {
            tracing::info!(
                "cm run: deploy: {repo}: the merge time {merged_at:?} does not read ({e}); \
                 the live check's minutes run from now"
            );
            now
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Published {
    body: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Pull {
    number: u64,
    state: String,
    merged_at: Option<String>,
    merge_commit_sha: Option<String>,
    head: Head,
}

impl Pull {
    fn merged(&self) -> Option<(String, String)> {
        Some((self.merge_commit_sha.clone()?, self.merged_at.clone()?))
    }
}

#[derive(Deserialize, Serialize)]
struct Head {
    sha: String,
}

#[derive(Deserialize, Serialize)]
struct Contents {
    encoding: String,
    content: String,
}

#[derive(Deserialize, Serialize)]
struct Commit {
    sha: String,
    parents: Vec<Parent>,
}

#[derive(Deserialize, Serialize)]
struct Parent {
    sha: String,
}

#[derive(Deserialize, Serialize)]
struct CheckRuns {
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize, Serialize)]
struct CheckRun {
    id: u64,
    name: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct DocumentRun {
    status: String,
    created_at: String,
}

impl DocumentRun {
    fn blocks_dispatch(&self, now: i64) -> Result<bool, Failed> {
        let created = OffsetDateTime::parse(&self.created_at, &Rfc3339)
            .map_err(|e| Failed::Other(format!("invalid created_at {:?}: {e}", self.created_at)))?;
        Ok(self.status != "completed" || now - created.unix_timestamp() <= 10 * 60)
    }
}

impl Gh<'_> {
    /// Count every trigger, including a run after CI. GitHub keeps the clock across restarts.
    async fn fetch_document(
        &self,
        workflow: &str,
        interrupt: &mut Interrupt,
    ) -> Result<(), Failed> {
        let name = utf8_percent_encode(workflow, PART);
        let path = format!(
            "repos/{}/actions/workflows/{name}/runs?per_page={}",
            self.repo,
            super::RUNS
        );
        let runs: Runs<DocumentRun> = self.api(&path)?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        for run in runs.workflow_runs {
            if run.blocks_dispatch(now)? {
                return Ok(());
            }
        }
        if !interrupt.halted().await {
            self.dispatch(workflow, &[])?;
        }
        Ok(())
    }

    /// The body of the GitHub release of `tag`.
    fn published(&self, tag: &str) -> Result<String, Unread> {
        let release: Published = self.api(&self.release_path(tag))?;
        Ok(release.body.unwrap_or_default())
    }

    /// Whether `tag` has a GitHub release.
    fn has_release(&self, tag: &str) -> Result<bool, Unread> {
        let release: Option<Published> = self.find(&self.release_path(tag))?;
        Ok(release.is_some())
    }

    fn release_path(&self, tag: &str) -> String {
        let tag = utf8_percent_encode(tag, PART);
        format!("repos/{}/releases/tags/{tag}", self.repo)
    }

    /// What is at `path`; none when the forge has nothing there.
    fn find<T: DeserializeOwned + Serialize>(&self, path: &str) -> Result<Option<T>, Unread> {
        match self.api(path) {
            Ok(found) => Ok(Some(found)),
            Err(Unread::Failed(Failed::Other(why))) if why.contains("HTTP 404") => Ok(None),
            Err(failed) => Err(failed),
        }
    }

    fn main(&self) -> Result<String, Unread> {
        self.main_with(super::Class::Local)
    }

    fn main_with(&self, class: super::Class) -> Result<String, Unread> {
        let path = format!("repos/{}/git/ref/heads/{}", self.repo, super::MAIN);
        Ok(self.api_with::<GitRef>(&path, class)?.object.sha)
    }

    fn contains_main(&self, head: &str, main: &str) -> Result<bool, Failed> {
        let head = Oid::parse(head).map_err(Failed::Other)?;
        let main = Oid::parse(main).map_err(Failed::Other)?;
        forge::holds(self.dir, self.repo, head.as_str(), &main)
    }

    /// The text of the file at `path` at the commit, branch or tag `at`; none when the forge has
    /// no such file there.
    fn file(&self, path: &str, at: &str) -> Result<Option<String>, Unread> {
        let path = self.contents_path(path, at);
        self.find::<Contents>(&path)?
            .map(|c| Self::decode(c, &path))
            .transpose()
    }

    fn contents_path(&self, path: &str, at: &str) -> String {
        let at = utf8_percent_encode(at, PART);
        format!("repos/{}/contents/{path}?ref={at}", self.repo)
    }

    fn decode(contents: Contents, path: &str) -> Result<String, Unread> {
        let unread = |why: &dyn fmt::Display| Unread::from(Failed::Other(format!("{path}: {why}")));
        if contents.encoding != "base64" {
            return Err(unread(&format!("encoded {}", contents.encoding)));
        }
        let packed: String = contents.content.split_whitespace().collect();
        let bytes = STANDARD.decode(packed).map_err(|e| unread(&e))?;
        String::from_utf8(bytes).map_err(|e| unread(&e))
    }

    /// The commit the tag `tag` comes to.
    fn tagged(&self, tag: &str) -> Result<Commit, Unread> {
        let tag = utf8_percent_encode(tag, PART);
        self.api(&format!("repos/{}/commits/refs/tags/{tag}", self.repo))
    }

    /// The first parent of `sha`: `main` before a pull request's merge.
    fn parent(&self, sha: &str) -> Result<String, Unread> {
        let path = format!("repos/{}/commits/{sha}", self.repo);
        let commit: Commit = self.api(&path)?;
        commit
            .parents
            .into_iter()
            .next()
            .map(|parent| parent.sha)
            .ok_or_else(|| Failed::Other(format!("{path}: the commit has no parent")).into())
    }

    /// The newest pull requests from `branch`, open or not.
    fn pulls(&self, branch: &str) -> Result<Vec<Pull>, Unread> {
        let owner = self
            .repo
            .split_once('/')
            .map_or(self.repo, |(owner, _)| owner);
        let head = utf8_percent_encode(branch, PART);
        let path = format!(
            "repos/{}/pulls?head={owner}:{head}&state=all&per_page=10",
            self.repo
        );
        self.api(&path)
    }

    /// The newest check run named `name` on `sha`.
    fn check_run(&self, sha: &str, name: &str) -> Result<Option<CheckRun>, Unread> {
        let encoded = utf8_percent_encode(name, PART);
        let path = format!(
            "repos/{}/commits/{sha}/check-runs?check_name={encoded}&per_page=100",
            self.repo
        );
        let runs: CheckRuns = self.api(&path)?;
        Ok(runs
            .check_runs
            .into_iter()
            .filter(|run| run.name == name)
            .max_by_key(|run| run.id))
    }

    /// The newest push run of `workflow` for `sha`.
    fn push_run(&self, workflow: &str, sha: &str) -> Result<Option<Run>, Unread> {
        let workflow = utf8_percent_encode(workflow, PART);
        let path = format!(
            "repos/{}/actions/workflows/{workflow}/runs?event=push&head_sha={sha}&per_page=10",
            self.repo
        );
        let runs: Runs = self.api(&path)?;
        Ok(runs.workflow_runs.into_iter().max_by_key(|run| run.id))
    }
}

#[derive(Deserialize, Serialize)]
struct App {
    spec: Sources,
    status: Option<Status>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Source {
    chart: Option<String>,
    target_revision: Option<String>,
    /// Every other key, its values included, to tell one source from another.
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

impl Source {
    /// The chart it names and the version of it; none for a source of another kind.
    fn chart(&self) -> Option<(&str, &str)> {
        let name = self.chart.as_deref().filter(|name| !name.is_empty())?;
        Some((name, self.target_revision.as_deref().unwrap_or_default()))
    }
}

/// Each chart `sources` name, with its version.
fn charts(sources: &[Source]) -> impl Iterator<Item = (&str, &str)> {
    sources.iter().filter_map(Source::chart)
}

/// The versions of the charts `sources` name, for a notice.
fn versions(sources: &[Source]) -> String {
    let versions: Vec<&str> = charts(sources).map(|(_, version)| version).collect();
    if versions.is_empty() {
        "none".to_owned()
    } else {
        versions.join(" and ")
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    sync: Option<Sync>,
    health: Option<Health>,
    operation_state: Option<OperationState>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Sync {
    status: String,
    /// The sources Argo CD last compared the app with.
    compared_to: Option<Sources>,
    revision: Option<String>,
    #[serde(default)]
    revisions: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Health {
    status: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationState {
    phase: String,
    operation: Option<Operation>,
    sync_result: Option<Sources>,
}

impl OperationState {
    /// The sources the operation runs on: its own when they name a chart, else its result's.
    fn sources(&self) -> &[Source] {
        let own = self.operation.as_ref().and_then(|o| o.sync.as_ref());
        let own = own.map_or(&[][..], Sources::all);
        if charts(own).next().is_some() {
            own
        } else {
            self.sync_result.as_ref().map_or(&[], Sources::all)
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Operation {
    sync: Option<Sources>,
}

/// One source or several, as the spec, a comparison and an operation each give them.
#[derive(Deserialize, Serialize)]
struct Sources {
    source: Option<Source>,
    #[serde(default)]
    sources: Vec<Source>,
}

impl Sources {
    /// The sources in effect: Argo CD reads the one only when the list is empty.
    fn all(&self) -> &[Source] {
        match self.sources.as_slice() {
            [] => self.source.as_slice(),
            sources => sources,
        }
    }
}

impl App {
    fn sync(&self) -> Option<&Sync> {
        self.status.as_ref()?.sync.as_ref()
    }

    fn operation(&self) -> Option<&OperationState> {
        self.status.as_ref()?.operation_state.as_ref()
    }

    /// A later sync counts only if its own pin file still holds the release's lines.
    /// Walk from main all the way to the merge to prove the revision is between them.
    fn synced_at(
        &self,
        merge: &str,
        gh: &Gh,
        file: &str,
        lines: &[String],
    ) -> Result<bool, Unread> {
        let Some(sync) = self.sync().filter(|sync| sync.status == "Synced") else {
            return Ok(false);
        };
        let at = |sha: &str| {
            sync.revision.as_deref() == Some(sha) || sync.revisions.iter().any(|r| r == sha)
        };
        if at(merge) {
            return Ok(true);
        }
        let mut commit = gh.main()?;
        let mut pinned = false;
        while commit != merge {
            if !pinned && at(&commit) {
                pinned = gh
                    .file(file, &commit)?
                    .is_some_and(|text| holds(&text, lines));
            }
            commit = gh.parent(&commit)?;
        }
        Ok(pinned)
    }

    /// It has sources and each is a chart, so Argo CD shows it synced at no commit.
    fn chart_only(&self) -> bool {
        let sources = self.spec.all();
        !sources.is_empty() && charts(sources).count() == sources.len()
    }

    /// Argo CD last compared it with the sources its spec names now.
    fn compared(&self) -> bool {
        let compared = self.sync().and_then(|sync| sync.compared_to.as_ref());
        compared.is_some_and(|to| to.all() == self.spec.all())
    }

    /// The release's own charts: those the spec names at `version`, wherever it lists them.
    fn own(&self, version: &str) -> Vec<&str> {
        charts(self.spec.all())
            .filter(|(_, at)| *at == version)
            .map(|(name, _)| name)
            .collect()
    }

    /// Synced on chart `version`: a source of the spec names it, the synced revision of each
    /// that does is it, and the comparison is of the sources as they are now.
    fn synced_on(&self, version: &str) -> bool {
        let Some(sync) = self.sync().filter(|sync| sync.status == "Synced") else {
            return false;
        };
        let revisions = if self.spec.sources.is_empty() {
            sync.revision.as_slice()
        } else {
            sync.revisions.as_slice()
        };
        let mut own = self
            .spec
            .all()
            .iter()
            .zip(revisions)
            .filter(|(source, _)| source.chart().is_some_and(|(_, at)| at == version))
            .peekable();
        self.compared() && own.peek().is_some() && own.all(|(_, revision)| revision == version)
    }

    fn healthy(&self) -> bool {
        let health = self.status.as_ref().and_then(|s| s.health.as_ref());
        health.is_some_and(|h| h.status == "Healthy")
    }

    /// Its last operation succeeded, with the release's own charts at `chart` when it has one. A
    /// spec that names no chart leaves the operation's to say it.
    fn ran(&self, chart: Option<&str>) -> bool {
        self.operation().is_some_and(|op| {
            let on = |version: &str| {
                let ran = || charts(op.sources()).filter(|(_, at)| *at == version);
                if charts(self.spec.all()).next().is_none() {
                    return ran().next().is_some();
                }
                let own = self.own(version);
                !own.is_empty() && own.iter().all(|own| ran().any(|(name, _)| name == *own))
            };
            op.phase == "Succeeded" && chart.is_none_or(on)
        })
    }

    /// The version of the release's own chart that an operation still running is stuck on,
    /// while the spec names it at `version`.
    fn stuck(&self, version: &str) -> Option<&str> {
        let op = self.operation().filter(|op| op.phase == "Running")?;
        self.own(version).into_iter().find_map(|own| {
            let on: Vec<&str> = charts(op.sources())
                .filter(|(name, _)| *name == own)
                .map(|(_, at)| at)
                .collect();
            (!on.contains(&version)).then(|| on.first().copied())?
        })
    }

    /// What it shows, for a notice.
    fn saw(&self, name: &str) -> String {
        let sync = self.sync();
        let revisions = sync.map_or_else(Vec::new, |s| {
            s.revision.iter().chain(&s.revisions).cloned().collect()
        });
        let health = self.status.as_ref().and_then(|s| s.health.as_ref());
        let op = self.operation();
        format!(
            "{name} is {} at {}, {}; its last operation {} on chart {}; the spec names chart {}{}",
            sync.map_or("unsynced", |s| s.status.as_str()),
            if revisions.is_empty() {
                "no revision".to_owned()
            } else {
                revisions.join(" and ")
            },
            health.map_or("no health", |h| h.status.as_str()),
            op.map_or("none", |o| o.phase.as_str()),
            versions(op.map_or(&[], OperationState::sources)),
            versions(self.spec.all()),
            if self.chart_only() && !self.compared() {
                "; Argo CD has not compared it with the sources the spec names now"
            } else {
                ""
            },
        )
    }
}

#[derive(Deserialize, Serialize)]
struct Tree {
    #[serde(default)]
    nodes: Vec<Node>,
}

#[derive(Deserialize, Serialize)]
struct Node {
    kind: String,
    name: String,
    #[serde(default)]
    images: Vec<String>,
}

impl Tree {
    /// Why the pods do not run the release: the first image from `repository` that is not at
    /// `digest`, or that no pod runs one. None when they do. Images from elsewhere, a helper's
    /// or a job's, say nothing of the release.
    fn unpinned(&self, app: &str, repository: &str, digest: &str) -> Option<String> {
        let pinned = format!("@{digest}");
        let mut own = self
            .nodes
            .iter()
            .filter(|node| node.kind == "Pod")
            .flat_map(|pod| pod.images.iter().map(move |image| (pod, image)))
            .filter(|(_, image)| self::repository(image) == repository)
            .peekable();
        if own.peek().is_none() {
            return Some(format!(
                "no pod in {app}'s resource tree runs an image from {repository}"
            ));
        }
        own.find(|(_, image)| !image.ends_with(&pinned))
            .map(|(pod, image)| format!("pod {} runs {image}, not {digest}", pod.name))
    }
}

/// Argo CD's REST API, with the bearer token and any headers the settings name.
struct Argo {
    http: reqwest::Client,
    base: String,
}

impl Argo {
    fn new(s: &Settings) -> Result<Self, Problem> {
        let token = secret(&s.argo_token_file).map_err(Problem::File)?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|e| Problem::File(format!("{}: {e}", s.argo_token_file.display())))?;
        let mut headers = headers(&s.argo_header_files).map_err(Problem::File)?;
        bearer.set_sensitive(true);
        headers.entry(AUTHORIZATION).or_insert(bearer);
        // The token and headers go to `argo_url` alone: a redirect is an answer, not followed.
        let http = reqwest::Client::builder()
            .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Problem::Argo(e.to_string()))?;
        Ok(Self {
            http,
            base: s.argo_url.trim_end_matches('/').to_owned(),
        })
    }

    fn path(app: &str, rest: &str) -> String {
        format!(
            "/api/v1/applications/{}{rest}",
            utf8_percent_encode(app, PART)
        )
    }

    async fn send(&self, request: reqwest::RequestBuilder, path: &str) -> Result<Vec<u8>, Problem> {
        let silent =
            |e: reqwest::Error| Problem::Silent(format!("Argo CD: {path}: {}", e.without_url()));
        let response = request.send().await.map_err(silent)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Problem::Argo(format!(
                "{path} answered HTTP {}",
                status.as_u16()
            )));
        }
        // An answer that stops short, or does not end in time, is none.
        Ok(response.bytes().await.map_err(silent)?.to_vec())
    }

    async fn get<T: DeserializeOwned + Serialize>(&self, path: &str) -> Result<T, Problem> {
        let body = self
            .send(self.http.get(format!("{}{path}", self.base)), path)
            .await?;
        crate::strict::subset(&body)
            .map_err(|e| Problem::Argo(format!("{path} answered what does not read: {e}")))
    }

    async fn app(&self, app: &str) -> Result<App, Problem> {
        self.get(&Self::path(app, "")).await
    }

    async fn tree(&self, app: &str) -> Result<Tree, Problem> {
        self.get(&Self::path(app, "/resource-tree")).await
    }

    async fn refresh(&self, app: &str) -> Result<(), Problem> {
        let path = Self::path(app, "?refresh=normal");
        let url = format!("{}{path}", self.base);
        self.send(self.http.get(url), &path).await.map(drop)
    }

    async fn terminate(&self, app: &str) -> Result<(), Problem> {
        let path = Self::path(app, "/operation");
        let url = format!("{}{path}", self.base);
        self.send(self.http.delete(url), &path).await.map(drop)
    }
}

/// How much of the time `look`, which ended at `ended`, came after `merged`: both in Unix seconds.
fn since(merged: u64, ended: u64, look: Duration) -> Duration {
    look.min(Duration::from_secs(ended.saturating_sub(merged)))
}

/// The time the loop spends looking at the deploy, one look a pass. A look counts from the end of
/// the one before it when that was the pass before and was answered, else from its own start: a
/// stop, a hold or a silence between them counts nothing. It runs on [`Instant`], which stands
/// still while the machine sleeps.
struct Watch {
    /// The pass whose look was answered last, and when that look ended.
    last: Option<(u64, Instant)>,
    /// The wait before this look that counts with it.
    waited: Duration,
    /// When this look began, or was last taken.
    began: Instant,
    /// The looks at a merge run still going, for the time from its merge: when each ended, in
    /// Unix seconds, and its time.
    merging: Vec<(u64, Duration)>,
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            last: None,
            waited: Duration::ZERO,
            began: Instant::now(),
            merging: Vec::new(),
        }
    }
}

impl Watch {
    /// Begins the look of `tick`. The wait before it counts up to the loop's own interval: for
    /// anything past that the loop was busy elsewhere.
    fn begin(&mut self, tick: Tick) {
        self.waited = match self.last.take() {
            Some((pass, ended)) if pass + 1 == tick.pass => ended.elapsed().min(tick.every),
            _ => Duration::ZERO,
        };
        self.began = Instant::now();
    }

    /// The time of this look so far that is not taken yet.
    fn time(&self) -> Duration {
        self.waited + self.began.elapsed()
    }

    /// Takes the time of this look so far, to be counted.
    fn take(&mut self) -> Duration {
        let time = self.time();
        self.waited = Duration::ZERO;
        self.began = Instant::now();
        time
    }

    /// Ends the look of `tick`. One with no answer counts nothing, and nor does the wait to the
    /// next.
    fn end(&mut self, tick: Tick, answered: bool, merging: bool) {
        if !merging {
            self.merging.clear();
        }
        if answered {
            if merging {
                let look = (now(), self.time());
                self.merging.push(look);
            }
            self.last = Some((tick.pass, Instant::now()));
        }
    }

    /// The time of the looks at the merge run that came after `merged`.
    fn since_merge(&self, merged: u64) -> Duration {
        let look = |&(ended, look)| since(merged, ended, look);
        self.merging.iter().map(look).sum()
    }
}

/// The turn this loop asked. An answer stays until `deploy.json` holds what it changed, so a
/// write that fails is made again and the turn is not.
enum Turn {
    Open(JoinHandle<Heard>),
    Ended(Heard),
}

/// What the loop keeps between passes besides `deploy.json`: the turn it asked, for the
/// release's core tag, and the time it spent looking.
#[derive(Default)]
pub(super) struct Deployer {
    turn: Option<(String, Turn)>,
    watch: Watch,
    /// Why each client's document cannot read a release's, none when it can. A tag's file does
    /// not change, so each pair is read and judged once.
    judged: BTreeMap<Pair, Vec<String>>,
    /// The repository and tag of each client's release seen on the forge.
    published: BTreeSet<[String; 2]>,
}

/// The repository, tag and path of a client's document, then of a release's.
type Pair = [[String; 3]; 2];

impl Deployer {
    /// Whether the turn was asked and has no answer yet.
    pub(super) fn asking(&self) -> bool {
        matches!(&self.turn, Some((_, Turn::Open(handle))) if !handle.is_finished())
    }

    /// Whether the turn was asked and `deploy.json` does not hold how it ended.
    pub(super) fn unheard(&self) -> bool {
        self.turn.is_some()
    }

    /// One pass of the deploy of the newest release: reads, at most one write, and a line in the
    /// log saying where it stopped. An ended deploy is logged once and posted to the webhook
    /// until it takes it. With no `[release.<name>.deploy]` enabled, nothing.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn pass(
        &mut self,
        tick: Tick,
        interrupt: &mut Interrupt,
        epoch: &Id,
        release: &super::Release,
        rows: &[super::Release],
        dir: &Path,
        newest: Newest<'_>,
        file: &mut super::state::File<Kept>,
    ) -> Option<Report> {
        let s = release.deploy.as_ref().filter(|s| s.enabled)?;
        self.watch.begin(tick);
        let repo = &release.repository;
        let name = &release.name;
        let kept = file.get(name).cloned().unwrap_or_default();
        let mut store = Store {
            file,
            rows,
            name,
            kept,
            running: tick.running,
            interrupt,
        };
        let bare = |tag: &str| release.bare(tag).to_owned();
        // A rollback is still the deploy of the release that failed.
        let version = match &store.kept.flight {
            Some(Flight {
                raise: Some(client),
                ..
            }) => Some(client.to_string()),
            Some(Flight {
                back: Some(back), ..
            }) => Some(bare(&back.core)),
            Some(flight) => Some(bare(&flight.core)),
            None => newest.released.map(|tags| bare(tags.core())),
        };
        let stopped = self.step(release, s, dir, &mut store, newest).await;
        let silent = matches!(
            stopped,
            Ok(Some(Step::Unanswered { .. } | Step::Unasked)) | Err(Problem::Silent(_))
        );
        self.watch.end(tick, !silent, store.kept.merging());
        let stood = match stopped {
            Ok(Some(Step::Ended) | None) => Stood::Idle(None),
            Ok(Some(step)) => {
                tracing::info!("cm run: deploy: {repo}: {step}");
                step.stood()
            }
            Err(problem) => {
                tracing::info!("cm run: deploy: {repo}: {problem}");
                problem.stood()
            }
        };
        tell(release, &mut store).await;
        file_cards(epoch, release, &mut store).await;
        let last = [store.kept.ended.last(), store.kept.raised.last()];
        // Both, so the one ended first is not forgotten and then told again as new.
        let failed = last.into_iter().flatten().filter_map(|e| {
            let failed = e.failed.as_ref()?;
            Some(stuck::Failed {
                version: bare(&e.tag),
                what: failed.line.clone(),
                at: Some(failed.at),
            })
        });
        let failed = failed.collect();
        let waits = store.kept.flight.as_ref().and_then(|flight| {
            let waits = flight.waits.as_ref()?;
            Some(stuck::Waits {
                what: waits.told(&s.repository),
                since: waits.since,
            })
        });
        Some(Report {
            failed,
            waits,
            stood,
            version,
        })
    }

    async fn step(
        &mut self,
        release: &super::Release,
        s: &Settings,
        dir: &Path,
        store: &mut Store<'_>,
        newest: Newest<'_>,
    ) -> Result<Option<Step>, Problem> {
        let gh = Gh {
            dir,
            repo: &s.repository,
        };
        let source = Gh {
            dir,
            repo: &release.repository,
        };
        let Some(mut flight) = store.kept.flight.clone() else {
            if store.interrupt.halted().await {
                return Ok(Some(Step::Stopping));
            }
            // A missing pin is visible even after the deploy ended. Before the
            // first release, leave the release's own wait on the progress page.
            if s.absent() && (newest.released.is_some() || !store.kept.ended.is_empty()) {
                return Ok(Some(Step::NotInstalled(s.file.clone())));
            }
            let ended = |tags: &super::Tags| store.kept.ended.iter().any(|e| e.tag == tags.core());
            let (core, chart) = match newest.released.filter(|tags| !ended(tags)) {
                Some(super::Tags::Core([core])) => (core, None),
                Some(super::Tags::WithChart([core, chart])) => (core, Some(chart.as_str())),
                None => {
                    let raise = self.raise(release, s, &source, &gh, store, newest.row);
                    return raise.await;
                }
            };
            if let Installation::Unread(why) = &s.installation {
                return Err(Problem::File(why.clone()));
            }
            if let Some(failed) = store.kept.fallen() {
                let version = release.bare(failed);
                if s.past.is_none_or(|past| past.to_string() != version) {
                    return Ok(Some(Step::Stopped {
                        tag: core.clone(),
                        failed: failed.to_owned(),
                        until: until(release, version),
                    }));
                }
            }
            if let Some(why) = self.held(s, &source, store, core, newest.client).await? {
                return Ok(Some(Step::Held {
                    tag: core.clone(),
                    hold: Hold::Client(why),
                }));
            }
            return match config::collect(release, s, &source, &gh, core)? {
                Ok(carried) => start(release, s, &source, &gh, store, core, chart, carried).await,
                Err(why) => Ok(Step::Held {
                    tag: core.clone(),
                    hold: Hold::Config(why),
                }),
            }
            .map(Some);
        };
        let tag = flight.core.clone();
        // Each stage either moves on, reading only, or stops the pass.
        loop {
            match flight.stage.clone() {
                Stage::Run {
                    action,
                    head,
                    base,
                    at,
                } => {
                    let runs = gh.runs(&s.workflow)?;
                    let wanted = (flight.branch.as_str(), action.as_str(), head.as_str());
                    let run = runs
                        .iter()
                        .filter(|run| titled(run) == Some(wanted))
                        .max_by_key(|run| run.id);
                    let failure = match run.map(|run| (run.id, run.ended())) {
                        Some((_, Some("success"))) => None,
                        Some((run, None)) => return Ok(Some(Step::Running { action, run })),
                        Some((run, Some(conclusion))) => Some(Failure::Ended {
                            action,
                            run,
                            conclusion: conclusion.to_owned(),
                            carried: flight.carried.clone(),
                        }),
                        None if now().saturating_sub(at) < UNSEEN.as_secs() => {
                            return Ok(Some(Step::Unlisted { action, head }));
                        }
                        None => Some(Failure::Unseen {
                            action,
                            head: head.clone(),
                        }),
                    };
                    if let Some(failure) = failure {
                        // A person can merge the pull request while a run for it is queued, and
                        // then the run finds none open.
                        let merged = match flight.pull {
                            Some(_) => flight.merged(&gh.pulls(&flight.branch)?),
                            None => None,
                        };
                        let Some((merge, merged_at)) = merged else {
                            if let (Some(back), None) = (flight.back, flight.raise) {
                                let main = gh.main()?;
                                if let Some(pinned) = back.changed_pins(&gh, s, &main)? {
                                    tracing::info!(
                                        "cm run: deploy: {}: {failure}, and main moved off {}",
                                        release.repository,
                                        back.core
                                    );
                                    return found(release, s, &gh, store, main, &pinned, back)
                                        .map(Some);
                                }
                            }
                            return store.fail(release, &tag, failure).map(Some);
                        };
                        tracing::info!(
                            "cm run: deploy: {}: {failure}, and the pull request is merged",
                            release.repository
                        );
                        let since = merged_since(&s.repository, &merged_at);
                        flight.live(merge, since, self.watch.since_merge(since));
                        store.keep(flight.clone())?;
                        continue;
                    }
                    match action {
                        Action::Open | Action::Update => {
                            flight.stage = Stage::Pull {
                                base,
                                since: now(),
                                after: Some(action),
                            };
                        }
                        Action::Merge => {
                            let pulls = gh.pulls(&flight.branch)?;
                            // The workflow can rebuild the branch before merging. Only a loop
                            // following a merge before seeing its pull has just the run's head.
                            let merged = match flight.pull {
                                Some(_) => flight.merged(&pulls),
                                None => pulls
                                    .iter()
                                    .filter(|p| p.head.sha == head)
                                    .find_map(Pull::merged),
                            };
                            let Some((merge, merged_at)) = merged else {
                                let failure = Failure::Unmerged {
                                    branch: flight.branch.clone(),
                                };
                                return store.fail(release, &tag, failure).map(Some);
                            };
                            let since = merged_since(&s.repository, &merged_at);
                            // This look counts with the live check's own, below.
                            flight.live(merge, since, self.watch.since_merge(since));
                        }
                    }
                    store.keep(flight.clone())?;
                }
                Stage::Pull { base, since, after } => {
                    let pulls = gh.pulls(&flight.branch)?;
                    let open = pulls
                        .iter()
                        .filter(|p| p.state == "open")
                        .max_by_key(|p| p.number);
                    let Some(pull) = open else {
                        // A person merged it, or open found the release already deployed.
                        if let Some((merge, merged_at)) = flight.merged(&pulls) {
                            let since = merged_since(&s.repository, &merged_at);
                            flight.live(merge, since, Duration::ZERO);
                        } else if after == Some(Action::Open)
                            && let Some(live) = flight.earlier(&pulls, &gh, s)?
                        {
                            flight.stage = Stage::Earlier(live);
                        } else {
                            let failure = Failure::NoPull {
                                branch: flight.branch.clone(),
                            };
                            return store.fail(release, &tag, failure).map(Some);
                        }
                        store.keep(flight.clone())?;
                        continue;
                    };
                    if flight.pull != Some(pull.number) {
                        flight.pull = Some(pull.number);
                        store.keep(flight.clone())?;
                    }
                    let head = pull.head.sha.clone();
                    let main = gh.main()?;
                    if main != base {
                        // A rollback is brought up to `main` only while `main` still runs the
                        // failed release: else someone was first, and what it pins is checked.
                        if let Some(back) = flight.back.clone() {
                            if let Some(pinned) = back.changed_pins(&gh, s, &main)? {
                                if flight.raise.is_some() {
                                    return raise::gone(release, store, &flight, &back, &main)
                                        .map(Some);
                                }
                                tracing::info!(
                                    "cm run: deploy: {}: main moved off {} while the rollback \
                                     pull request {} was open; leaving it as it is",
                                    release.repository,
                                    back.core,
                                    pull.number
                                );
                                return found(release, s, &gh, store, main, &pinned, back)
                                    .map(Some);
                            }
                        } else if let Some(client) = flight.raise {
                            // The line never goes down: a newer one on `main` stays. And the
                            // value is of the release it was opened for alone.
                            let pinned = gh.file(&s.file, &main)?.unwrap_or_default();
                            if !raise::raises(s, &pinned, &flight.pins(release), client) {
                                let pull = pull.number;
                                return raise::overtaken(
                                    release, store, &flight, client, pull, &main,
                                )
                                .map(Some);
                            }
                        }
                        // Open or update may have picked up the newer main while queued.
                        if !gh.contains_main(&head, &main)? {
                            return dispatch(
                                release,
                                s,
                                &gh,
                                store,
                                flight,
                                Action::Update,
                                head,
                                main,
                            )
                            .await
                            .map(Some);
                        }
                    }
                    let render = gh.check_run(&head, &s.render_check)?;
                    match render.as_ref().and_then(|r| {
                        (r.status == "completed")
                            .then(|| r.conclusion.as_deref().unwrap_or("no conclusion"))
                    }) {
                        Some("success") => {
                            let files = match flight.carried {
                                Carried::Config(_) => {
                                    gh.outside(pull.number, &s.file, &s.config_free)?
                                }
                                Carried::Nothing | Carried::Revert(_) => Vec::new(),
                            };
                            if !files.is_empty() {
                                let waits = match flight.waits.take() {
                                    Some(was) if was.pull == pull.number && was.files == files => {
                                        was
                                    }
                                    _ => Waits {
                                        pull: pull.number,
                                        files,
                                        since: now(),
                                    },
                                };
                                let told = waits.told(&s.repository);
                                flight.waits = Some(waits);
                                store.keep(flight)?;
                                return Ok(Some(Step::Person(told)));
                            }
                            flight.waits = None;
                            return dispatch(
                                release,
                                s,
                                &gh,
                                store,
                                flight,
                                Action::Merge,
                                head,
                                base,
                            )
                            .await
                            .map(Some);
                        }
                        Some(conclusion) => {
                            let failure = Failure::Render {
                                head,
                                conclusion: conclusion.to_owned(),
                            };
                            return store.fail(release, &tag, failure).map(Some);
                        }
                        // Run again while a person is waited for, it is not late.
                        None if flight.waits.is_none()
                            && now().saturating_sub(since) >= DEADLINE.as_secs() =>
                        {
                            let failure = Failure::RenderLate { head };
                            return store.fail(release, &tag, failure).map(Some);
                        }
                        None => return Ok(Some(Step::Render { head })),
                    }
                }
                Stage::Live(live) | Stage::Earlier(live) => {
                    return self
                        .live(release, s, &gh, store, flight, live)
                        .await
                        .map(Some);
                }
                Stage::Failed { merge, failed } => {
                    let back = Back {
                        core: tag,
                        merge,
                        failed,
                        lines: flight.lines.clone(),
                        how: How::Rollback,
                    };
                    return if flight.raise.is_some() {
                        raise::lower(release, s, &gh, store, flight, back).await
                    } else {
                        roll_back(release, s, &gh, &source, store, flight, back).await
                    }
                    .map(Some);
                }
            }
        }
    }

    /// Why the release `core` waits for its client, kept with its status; none when it does not:
    /// `client`, the newest ready release of the row the settings name, reads every answer in
    /// the document `core` serves, or they name none.
    async fn held(
        &mut self,
        s: &Settings,
        source: &Gh<'_>,
        store: &mut Store<'_>,
        core: &str,
        client: Option<Tagged<'_>>,
    ) -> Result<Option<String>, Problem> {
        let Some(settings) = &s.client else {
            store.kept.client = None;
            return Ok(None);
        };
        let mut read = match &client {
            Some(client) => self.reads(settings, source, core, client),
            None => Read::Unread(format!("{} has no ready release yet", settings.row)),
        };
        if let (Read::Unmet(why), Some(workflow), Some(client)) =
            (&mut read, &settings.workflow, client)
        {
            let gh = Gh {
                dir: source.dir,
                repo: client.repository,
            };
            if let Err(failed) = gh.fetch_document(workflow, store.interrupt).await {
                why.push_str(&format!(
                    "; fetching the document with {workflow}: {failed}"
                ));
            }
        }
        let name = format!("a client that reads {core}");
        let stands = Some(Condition::new(store.kept.client.as_ref(), name, &read));
        if store.kept.client != stands {
            store.kept.client = stands;
            store.save()?;
        }
        Ok(match read {
            Read::Met(_) => None,
            _ => Some(read.reason()),
        })
    }

    /// Whether `client` reads every answer in the document the release `core` serves.
    fn reads(
        &mut self,
        settings: &Client,
        source: &Gh<'_>,
        core: &str,
        client: &Tagged<'_>,
    ) -> Read {
        let refusals = match self.judge(settings, source, core, client) {
            Ok(refusals) => refusals,
            Err(unusable) => {
                let why: Vec<String> = unusable.iter().flatten().map(Unusable::to_string).collect();
                return Read::Unread(why.join("; "));
            }
        };
        let tag = client.tag;
        if refusals.is_empty() {
            Read::Met(format!("{tag} reads every answer {core} sends"))
        } else {
            let named = refusals.iter().take(NAMED).cloned().collect::<Vec<_>>();
            let more = match refusals.len().saturating_sub(NAMED) {
                0 => String::new(),
                more => format!("; and {more} more"),
            };
            Read::Unmet(format!(
                "{tag}, the newest ready release of {}, cannot read {core}: {}{more}",
                settings.row,
                named.join("; ")
            ))
        }
    }

    /// Why `client` cannot read the document the release `core` serves, none when it can. The
    /// error is what is wrong with the client's document, then with the release's.
    fn judge(
        &mut self,
        settings: &Client,
        source: &Gh<'_>,
        core: &str,
        client: &Tagged<'_>,
    ) -> Result<&[String], [Option<Unusable>; 2]> {
        let theirs = Gh {
            dir: source.dir,
            repo: client.repository,
        };
        let pair: Pair = [
            [client.repository, client.tag, &settings.document],
            [source.repo, core, &settings.serves],
        ]
        .map(|file| file.map(str::to_owned));
        // Only the newest release looked at is asked for again.
        self.judged.retain(|[_, serves], _| *serves == pair[1]);
        match self.judged.entry(pair) {
            Entry::Occupied(judged) => Ok(judged.into_mut()),
            Entry::Vacant(unjudged) => {
                let ours = document(&theirs, &settings.document, client.tag);
                let live = document(source, &settings.serves, core);
                match (ours, live) {
                    (Ok(ours), Ok(live)) => Ok(unjudged.insert(compat::refusals(&ours, &live))),
                    (ours, live) => Err([ours.err(), live.err()]),
                }
            }
        }
    }

    /// The live check after the merge: Argo CD's steps and then the declared checks, read again
    /// each pass until all hold, then the one turn if the settings declare one.
    async fn live(
        &mut self,
        release: &super::Release,
        s: &Settings,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        flight: Flight,
        mut live: Live,
    ) -> Result<Step, Problem> {
        let tag = flight.core.clone();
        if let Some((turn, Turn::Open(handle))) = &mut self.turn
            && *turn == tag
            && handle.is_finished()
        {
            let heard = handle
                .await
                .unwrap_or_else(|e| Heard::NoAnswer(format!("the turn's task ended: {e}")));
            self.turn = Some((tag.clone(), Turn::Ended(heard)));
        }
        // A turn's own limit bounds it: the time it is open is not taken from the minutes, so a
        // turn asked again has as long as the one cut off.
        let asked = match live.asked {
            Asked::Once { sent } => Some((sent, false)),
            Asked::Again { sent } => Some((sent, true)),
            Asked::No | Asked::Cut => None,
            Asked::Answered => return passed(release, s, gh, store, flight, &live),
        };
        // A turn the settings no longer declare is not waited for.
        if let Some((sent, again)) = asked
            && let Some((check, _)) = s.turn()
        {
            let turn = self.turn.as_ref().filter(|(turn, _)| *turn == tag);
            let failed = |heard: &Heard| Failure::Live(Unmet::one(check, heard.to_string()));
            match turn.map(|(_, turn)| turn) {
                Some(Turn::Open(_)) => {
                    return Ok(Step::Answering {
                        seconds: now().saturating_sub(sent),
                    });
                }
                Some(Turn::Ended(heard)) => {
                    live.spent = live.with(self.watch.take());
                    let step = if again && *heard == Heard::Busy && live.spent < DEADLINE {
                        // The gateway still runs the turn cut off, and did not take this one.
                        live.asked = Asked::Cut;
                        let saw = format!("{heard} after the loop stopped while a turn was open");
                        live.note(check, &Read::Unmet(saw.clone()));
                        store.keep_live(&flight, &live)?;
                        Step::Waiting(Unmet::one(check, saw))
                    } else if *heard == Heard::Answered {
                        if matches!(flight.stage, Stage::Earlier(_)) {
                            // A drain can end on this pass even if the forge refuses a read.
                            live.asked = Asked::Answered;
                            live.note(check, &Read::Met(heard.to_string()));
                            store.keep_live(&flight, &live)?;
                            self.turn = None;
                        }
                        passed(release, s, gh, store, flight, &live)?
                    } else {
                        store.fail(release, &tag, failed(heard))?
                    };
                    self.turn = None;
                    return Ok(step);
                }
                None if again => {
                    let heard = Heard::NoAnswer(
                        "the loop stopped again while the turn was open".to_owned(),
                    );
                    return store.fail(release, &tag, failed(&heard));
                }
                None => {
                    tracing::info!(
                        "cm run: deploy: {}: the loop stopped while the turn was open; asking it \
                         once more",
                        release.repository
                    );
                    live.asked = Asked::Cut;
                    store.keep_live(&flight, &live)?;
                }
            }
        }
        let mut looks: Vec<(Check, Read)> = Vec::new();
        let mut wrote = None;
        let mut key = None;
        let argo = self.argo(release, s, gh, store, &flight, &mut live).await;
        // The steps before the one it stopped at hold.
        let hold = |stopped: Option<Check>| {
            s.argo_steps()
                .take_while(move |check| Some(*check) != stopped)
                .map(|check| (check, Read::Met("it holds".to_owned())))
        };
        let state = match argo {
            Ok(()) => {
                looks.extend(hold(None));
                let (after, read) = after(s, gh, &flight.pins(release), &live.merge).await;
                looks.extend(after);
                key = read;
                None
            }
            Err(Unheld::Stopped { check, read, step }) => {
                looks.extend(hold(Some(check)));
                looks.push((check, read));
                wrote = step;
                None
            }
            Err(Unheld::State(problem)) => Some(problem),
        };
        let before = live.spent;
        // The minutes are read after the checks, so a slow read carries nothing past them, and
        // stay as they were when Argo CD or the forge did not answer.
        if !looks
            .iter()
            .any(|(_, read)| matches!(read, Read::Silent(_)))
        {
            live.spent = live.with(self.watch.take());
        }
        // The saved list survives a restart. It can still include the pods if the settings
        // changed while this live check was waiting.
        let skipping = s.no_pod && {
            let pods = Check::Pods.to_string();
            live.checks.is_empty() || live.checks.iter().any(|check| check.is(&pods))
        };
        if state.is_none() {
            live.stand(s, &looks);
        }
        store.keep_live(&flight, &live)?;
        if let Some(problem) = state {
            return Err(problem);
        }
        if skipping {
            tracing::info!(
                "cm run: deploy: {}: {tag}: skipping {} because no_pod is true",
                release.repository,
                Check::Pods
            );
        }
        if let Some(step) = wrote {
            return Ok(step);
        }
        looks.retain(|(_, read)| !matches!(read, Read::Met(_)));
        // One that ended without holding ends the deploy, and one with no answer stops the
        // clock: each is named before the others that do not hold.
        let place = |wanted: fn(&Read) -> bool| looks.iter().position(|(_, read)| wanted(read));
        let ended = place(|read| matches!(read, Read::Ended(_)));
        let silent = place(|read| matches!(read, Read::Silent(_)));
        let mut unmet: Vec<(Check, String)> = looks
            .iter()
            .map(|(check, read)| (*check, read.reason()))
            .collect();
        let left = DEADLINE.saturating_sub(live.spent);
        if let Some(ended) = ended {
            let ended = unmet.remove(ended);
            unmet.insert(0, ended);
            return store.fail(release, &tag, Failure::Live(Unmet(unmet)));
        }
        if let Some(silent) = silent {
            let (check, saw) = unmet.remove(silent);
            let others = Unmet(unmet);
            return Ok(Step::Unanswered { check, saw, others });
        }
        if !unmet.is_empty() {
            let unmet = Unmet(unmet);
            return if left.is_zero() {
                store.fail(release, &tag, Failure::Live(unmet))
            } else {
                Ok(Step::Waiting(unmet))
            };
        }

        // Every check but the turn holds, and its key was read when there is one. Holding once the
        // minutes ran out is too late, with a turn or without.
        if left.is_zero() {
            let late = match s.turn() {
                Some((check, _)) => Unmet::one(check, format!("not sent: {}", ran_out())),
                None => live.late(s),
            };
            return store.fail(release, &tag, Failure::Live(late));
        }
        // The one turn, held no longer than the minutes left.
        let Some(((check, turn), key)) = s.turn().zip(key) else {
            return passed(release, s, gh, store, flight, &live);
        };
        if store.interrupt.halted().await {
            // A drain can last longer than the minutes, so a wait for the next loop takes none.
            live.spent = before;
            store.keep_live(&flight, &live)?;
            return Ok(Step::Unasked);
        }
        let sent = now();
        live.asked = match live.asked {
            Asked::Cut => Asked::Again { sent },
            _ => Asked::Once { sent },
        };
        live.note(check, &Read::Unread("sent; no answer yet".to_owned()));
        store.keep_live(&flight, &live)?;
        let handle = tokio::spawn(turn::ask(
            turn.url.clone(),
            key,
            turn.text.clone(),
            sent,
            left.min(turn::LIMIT),
        ));
        self.turn = Some((tag, Turn::Open(handle)));
        Ok(Step::Sent)
    }

    /// Argo CD's steps, 1 to 3, read again each pass. Stops at the first that does not hold, with
    /// what it showed or why it could not be read, or at the pass's one write: the parent's
    /// refresh or the stuck operation's terminate, neither made once the minutes ran out by the
    /// time it would be.
    async fn argo(
        &self,
        release: &super::Release,
        s: &Settings,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        flight: &Flight,
        live: &mut Live,
    ) -> Result<(), Unheld> {
        let [parent_app, app_name] = &s.argo_apps;
        let argo = Argo::new(s).map_err(unread(Check::Parent, ""))?;

        let parent = argo
            .app(parent_app)
            .await
            .map_err(unread(Check::Parent, ""))?;
        if !parent
            .synced_at(&live.merge, gh, &s.file, &flight.lines)
            .map_err(unread(Check::Parent, ""))?
        {
            if !live.refreshed
                && now().saturating_sub(live.since) >= REFRESH.as_secs()
                && !live.left(&self.watch).is_zero()
            {
                live.refreshed = true;
                store.keep_live(flight, live).map_err(Unheld::State)?;
                argo.refresh(parent_app)
                    .await
                    .map_err(unread(Check::Parent, "the refresh failed: "))?;
                let step = Step::Refreshed(parent_app.clone());
                return Err(wrote(Check::Parent, step));
            }
            return Err(at(Check::Parent)(parent.saw(parent_app)));
        }

        let app = argo.app(app_name).await.map_err(unread(Check::App, ""))?;
        let stuck = flight
            .chart_version
            .as_deref()
            .and_then(|v| app.stuck(v))
            .map(str::to_owned);
        let since = stuck.as_ref().map(|_| live.stuck.unwrap_or_else(now));
        if since != live.stuck {
            live.stuck = since;
            store.keep_live(flight, live).map_err(Unheld::State)?;
        }
        if let (Some(chart), Some(since)) = (stuck, since)
            && !live.terminated
            && now().saturating_sub(since) >= STUCK.as_secs()
            && !live.left(&self.watch).is_zero()
        {
            live.terminated = true;
            store.keep_live(flight, live).map_err(Unheld::State)?;
            argo.terminate(app_name)
                .await
                .map_err(unread(Check::App, "the terminate failed: "))?;
            let app = app_name.clone();
            return Err(wrote(Check::App, Step::Terminated { app, chart }));
        }
        let pins = flight.pins(release);
        let synced = if app.chart_only() {
            app.synced_on(pins.chart.unwrap_or(pins.core))
        } else {
            app.synced_at(&live.merge, gh, &s.file, &flight.lines)
                .map_err(unread(Check::App, ""))?
        };
        if !(synced && app.healthy() && app.ran(flight.chart_version.as_deref())) {
            return Err(at(Check::App)(app.saw(app_name)));
        }

        if s.no_pod {
            return Ok(());
        }
        let tree = argo.tree(app_name).await.map_err(unread(Check::Pods, ""))?;
        let image = pins.fill(&s.image);
        if let Some(saw) = tree.unpinned(app_name, repository(&image), &flight.digest) {
            return Err(at(Check::Pods)(saw));
        }

        Ok(())
    }
}

/// One look at each declared check but the turn, in order, for the deploy merged as `merge` with
/// `pins`. When all hold, the key the turn is signed with too: a file that does not read is the
/// turn's own.
async fn after(
    s: &Settings,
    gh: &Gh<'_>,
    pins: &Pins<'_>,
    merge: &str,
) -> (Vec<(Check, Read)>, Option<Vec<u8>>) {
    let mut looks = Vec::new();
    for (check, after) in s.checks() {
        let read = match after {
            After::Http(http) => {
                let (url, equals) = (pins.fill(&http.url), pins.fill(&http.equals));
                condition::http(&url, &http.header_files, &http.pointer, &equals).await
            }
            After::Probe(probe) => probed(gh, &probe.workflow, merge),
            After::Turn(_) => continue,
        };
        looks.push((check, read));
    }
    let holds = looks.iter().all(|(_, read)| matches!(read, Read::Met(_)));
    let key = match s.turn() {
        Some((check, turn)) if holds => key(&turn.secret_file)
            .map_err(|why| looks.push((check, Read::Unread(why))))
            .ok(),
        _ => None,
    };
    (looks, key)
}

/// Whether the push run of `workflow` for `merge` succeeded.
fn probed(gh: &Gh<'_>, workflow: &str, merge: &str) -> Read {
    let run = match gh.push_run(workflow, merge) {
        Ok(Some(run)) => run,
        Ok(None) => return Read::Unmet(format!("no push run of {workflow} for {merge}")),
        Err(Unread::Silent(why)) => return Read::Silent(format!("reading {workflow}: {why}")),
        Err(Unread::Failed(why)) => return Read::Unread(format!("reading {workflow}: {why}")),
    };
    match run.ended() {
        None => Read::Unmet(format!("the probe run {} is {}", run.id, run.status)),
        Some("success") => Read::Met(format!("the probe run {} succeeded", run.id)),
        Some(conclusion) => Read::Ended(format!("the probe run {} ended {conclusion}", run.id)),
    }
}

/// Why there is no API document to judge.
enum Unusable {
    /// The forge did not give the file at `at`.
    Unread { at: String, failed: Failed },
    /// There is none there, or it is another file. A tag's file does not change.
    None(String),
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unread { at, failed } => write!(f, "reading {at}: {failed}"),
            Self::None(why) => f.write_str(why),
        }
    }
}

/// The API document at `path` in the repository of `gh` at `tag`, or why there is none. One with
/// no `paths` is another file: it would refuse nothing.
fn document(gh: &Gh<'_>, path: &str, tag: &str) -> Result<serde_json::Value, Unusable> {
    let at = format!("{path} at {tag} in {}", gh.repo);
    let text = match gh.file(path, tag) {
        Ok(Some(text)) => text,
        Ok(None) => return Err(Unusable::None(format!("there is no {at}"))),
        Err(unread) => {
            let failed = unread.into();
            return Err(Unusable::Unread { at, failed });
        }
    };
    let document: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| Unusable::None(format!("{at} is not JSON: {e}")))?;
    if document["paths"].is_object() {
        Ok(document)
    } else {
        Err(Unusable::None(format!(
            "{at} is no OpenAPI document: it has no paths"
        )))
    }
}

/// Ends a live check whose every check held.
fn passed(
    release: &super::Release,
    s: &Settings,
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    flight: Flight,
    live: &Live,
) -> Result<Step, Problem> {
    let tag = &flight.core;
    // Main can move while the live checks run, including while a turn is open.
    if matches!(flight.stage, Stage::Earlier(_)) {
        let main = gh.main()?;
        if !flight.pinned_at(gh, s, &main)? {
            return store.fail(release, tag, Failure::PinsMoved { main });
        }
    }
    let merge = &live.merge;
    if let Some(back) = &flight.back {
        let put = back.put(&flight.restores(), merge);
        let outcome = format!("{put}: its live check passed.");
        let line = back.told(&release.repository, flight.raise, &outcome);
        return store.end(release, &back.core, Ending::Failed, line);
    }
    let repo = &release.repository;
    let line = match (flight.raise, &flight.chart_version) {
        (Some(client), _) => {
            format!("{repo}: raised the oldest client {tag} accepts to {client}, at {merge}")
        }
        (None, Some(chart)) => format!(
            "{repo}: deployed {tag} (chart {chart}, {}) at {merge}",
            flight.digest
        ),
        (None, None) => format!("{repo}: deployed {tag} ({}) at {merge}", flight.digest),
    };
    let passed = Passed {
        chart_version: flight.chart_version,
        digest: flight.digest,
    };
    store.end(release, &flight.core, Ending::Deployed(passed), line)
}

/// Why Argo CD's steps do not all hold this pass.
enum Unheld {
    /// The first that does not, as it was read, or the write the pass made at it.
    Stopped {
        check: Check,
        read: Read,
        step: Option<Step>,
    },
    State(Problem),
}

/// A step not holding, with what it showed.
fn at(check: Check) -> impl FnOnce(String) -> Unheld {
    move |saw| Unheld::Stopped {
        check,
        read: Read::Unmet(saw),
        step: None,
    }
}

/// A step that could not be read, or whose write failed, with why after `doing`.
fn unread<E: Into<Problem>>(check: Check, doing: &str) -> impl FnOnce(E) -> Unheld {
    move |why| {
        let why = why.into();
        let saw = format!("{doing}{why}");
        let read = match why {
            Problem::Silent(_) => Read::Silent(saw),
            _ => Read::Unread(saw),
        };
        Unheld::Stopped {
            check,
            read,
            step: None,
        }
    }
}

/// A step not holding, and the write made at it.
fn wrote(check: Check, step: Step) -> Unheld {
    Unheld::Stopped {
        check,
        read: Read::Unmet(step.to_string()),
        step: Some(step),
    }
}

/// Starts the deploy of the release `core` and `chart`: reads the image's digest, then
/// dispatches `open` at `main`'s head, with `carried`.
#[allow(clippy::too_many_arguments)]
async fn start(
    release: &super::Release,
    s: &Settings,
    source: &Gh<'_>,
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    core: &str,
    chart: Option<&str>,
    carried: Carried,
) -> Result<Step, Problem> {
    let pins = Pins {
        core: release.bare(core),
        chart: chart
            .zip(release.chart_tag_prefix.as_deref())
            .map(|(tag, prefix)| tag.strip_prefix(prefix).unwrap_or(tag)),
        digest: "",
    };
    let image = pins.fill(&s.image);
    let Some(digest) = digest(&source.published(core)?, &image) else {
        let failure = Failure::NoDigest {
            tag: core.to_owned(),
            image,
        };
        return store.fail(release, core, failure);
    };
    let pins = Pins {
        digest: &digest,
        ..pins
    };
    let head = match &s.installation {
        Installation::Installed(pins) => pins.head.clone(),
        _ => gh.main()?,
    };
    let flight = Flight {
        core: core.to_owned(),
        raise: None,
        chart_version: pins.chart.map(str::to_owned),
        digest: digest.clone(),
        branch: pins.fill(&s.branch),
        lines: s.lines.iter().map(|line| pins.fill(line)).collect(),
        stage: Stage::Run {
            action: Action::Open,
            head: head.clone(),
            base: head.clone(),
            at: now(),
        },
        back: None,
        carried,
        pull: None,
        waits: None,
    };
    dispatch(
        release,
        s,
        gh,
        store,
        flight,
        Action::Open,
        head.clone(),
        head,
    )
    .await
}

/// After the live check of `flight` failed as `back` says: puts back the release whose pin
/// lines the merge replaced, by dispatching `open` of it with `rollback` set at `main`'s head,
/// and with `revert` set to the merge when it brought config too.
/// Opens nothing when `main` no longer pins the failed release, and checks the release it pins
/// instead; nor when the two releases do not declare the same store schema, or the replaced
/// lines do not read as a release, and the failed release stays up. Reads only until the one
/// write, so a pass cut short decides again.
async fn roll_back(
    release: &super::Release,
    s: &Settings,
    gh: &Gh<'_>,
    source: &Gh<'_>,
    store: &mut Store<'_>,
    flight: Flight,
    back: Back,
) -> Result<Step, Problem> {
    let repo = &release.repository;
    let main = gh.main()?;
    if let Some(pinned) = back.changed_pins(gh, s, &main)? {
        return found(release, s, gh, store, main, &pinned, back);
    }
    let before = gh.parent(&back.merge)?;
    let replaced = gh.file(&s.file, &before)?.unwrap_or_default();
    let merged = gh.file(&s.file, &back.merge)?.unwrap_or_default();
    let Some(previous) = Pinned::read(release, s, &replaced, &merged) else {
        let line = back.told(
            repo,
            None,
            &format!(
                "No rollback: the pins its merge replaced, at {before}, do not read as a release. \
                 {} stays up and needs the owner.",
                back.core
            ),
        );
        return store.end(release, &back.core, Ending::Failed, line);
    };
    let moved = if let Some(path) = &s.store_schema {
        let was = source.file(path, &previous.tag)?;
        let is = source.file(path, &back.core)?;
        schema_move(&previous.tag, was.as_deref(), &back.core, is.as_deref())
    } else {
        None
    };
    if let Some(moved) = moved {
        // The deploy ends now and its line goes out; the card is filed on its own, after.
        let card = match owner_card(release, &back, &moved) {
            Ok(owner) => {
                let named = format!("owner card {}", owner.card);
                store.kept.cards.push(owner);
                named
            }
            Err(why) => format!("no owner card could be named: {why}"),
        };
        let line = back.told(
            repo,
            None,
            &format!(
                "No rollback: {moved}, and a release refuses a newer store at start. {} stays \
                 up; {card}.",
                back.core
            ),
        );
        return store.end(release, &back.core, Ending::Failed, line);
    }
    tracing::info!(
        "cm run: deploy: {repo}: putting back {} after {}",
        previous.tag,
        back.core
    );
    let opened = Stage::Run {
        action: Action::Open,
        head: main.clone(),
        base: main.clone(),
        at: now(),
    };
    let carried = flight.carried.back(&back.merge);
    let rollback = previous.flight(s, opened, back, carried);
    dispatch(
        release,
        s,
        gh,
        store,
        rollback,
        Action::Open,
        main.clone(),
        main,
    )
    .await
}

/// `main`, at `main` and pinning `pinned`, no longer pins the release that failed as `back`
/// says: the release it pins is checked from `main`'s head, and nothing is opened.
fn found(
    release: &super::Release,
    s: &Settings,
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    main: String,
    pinned: &str,
    back: Back,
) -> Result<Step, Problem> {
    let back = Back {
        how: How::Found,
        ..back
    };
    let merged = gh.file(&s.file, &back.merge)?.unwrap_or_default();
    let Some(found) = Pinned::read(release, s, pinned, &merged) else {
        let line = back.told(
            &release.repository,
            None,
            &format!(
                "main at {main} no longer pins it, and what it pins does not read as a release: \
                 nothing was checked, and the app needs the owner."
            ),
        );
        return store.end(release, &back.core, Ending::Failed, line);
    };
    let tag = found.tag.clone();
    let live = Stage::Live(Live::new(main.clone(), now(), Duration::ZERO));
    store.keep(found.flight(s, live, back, Carried::Nothing))?;
    Ok(Step::Found { main, tag })
}

/// How the store schema moves from the release `was_tag` to `is_tag`, each declared by the text
/// of its schema file, trimmed; none when both declare the same one. A blank file declares none.
fn schema_move(was_tag: &str, was: Option<&str>, is_tag: &str, is: Option<&str>) -> Option<String> {
    let [was, is] = [was, is].map(|text| text.map(str::trim).filter(|text| !text.is_empty()));
    let declared =
        |schema: Option<&str>| schema.map_or_else(|| "none".to_owned(), |text| format!("{text:?}"));
    match (was, is) {
        (Some(was), Some(is)) if was == is => None,
        _ => Some(format!(
            "{was_tag} declares store schema {} and {is_tag} declares {}",
            declared(was),
            declared(is)
        )),
    }
}

// The dot separates the release name from the tag. Escape bytes such as
// '/' with '~' and two hex digits. Git refs cannot contain a literal '~'.
fn schema_card_id(name: &str, tag: &str) -> Result<Id, String> {
    const ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.');
    let tag = utf8_percent_encode(tag, ESCAPE)
        .to_string()
        .replace('%', "~");
    format!("deploy-{name}.{tag}-stays-up-across-a-schema-move").parse()
}

/// The owner card for a failed release that stays up because its rollback would cross a store
/// schema move.
fn owner_card(release: &super::Release, back: &Back, moved: &str) -> Result<OwnerCard, String> {
    let repo = &release.repository;
    let core = &back.core;
    let card = schema_card_id(&release.name, core)?;
    let text = format!(
        "+++\ntitle = \"Decide what runs after the failed deploy of {repo} {core}\"\n\
         repo = \"{repo}\"\nclasses = [\"owner-question\"]\n+++\n\n\
         The deploy of {core} failed its live check {}. It merged as {}.\n\n\
         cm did not roll it back: {moved}. A release refuses a newer store at start, so putting \
         the previous one back would stop both. {core} stays up.\n",
        back.failed, back.merge
    );
    Ok(OwnerCard { card, text })
}

/// Files each owner card not filed yet. One that fails stays for the next pass, and nothing
/// else waits for it.
async fn file_cards(epoch: &Id, release: &super::Release, store: &mut Store<'_>) {
    let repo = &release.repository;
    if store.kept.cards.is_empty() {
        return;
    }
    let mut left = Vec::new();
    for owner in std::mem::take(&mut store.kept.cards) {
        match super::file_card(epoch, release, owner.card.clone(), &owner.text).await {
            Ok(card) => tracing::info!("cm run: deploy: {repo}: filed the owner card {card}"),
            Err(error) => {
                tracing::info!(
                    "cm run: deploy: {repo}: the owner card {} was not filed, trying again next \
                     pass: {error}",
                    owner.card
                );
                left.push(owner);
            }
        }
    }
    store.kept.cards = left;
    if let Err(problem) = store.save() {
        tracing::info!("cm run: deploy: {repo}: {problem}");
    }
}

/// Dispatches `action` with `head` as `expected_head`, unless a run for the branch is queued or
/// running. The write is kept before it is made; one not made is taken back. A raise not put back
/// yet waits here while the loop has not run its client long enough: a restart on an older cm can
/// find one open. With no deploy in flight this begins one, which a loop told to stop does not.
#[allow(clippy::too_many_arguments)]
async fn dispatch(
    release: &super::Release,
    s: &Settings,
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    mut flight: Flight,
    action: Action,
    head: String,
    base: String,
) -> Result<Step, Problem> {
    if let (Some(client), None) = (flight.raise, &flight.back)
        && store.settled().is_none_or(|settled| settled < client)
    {
        return Ok(Step::Unsettled { client });
    }
    let runs = gh.runs(&s.workflow)?;
    if store.kept.flight.is_none() && store.interrupt.halted().await {
        return Ok(Step::Stopping);
    }
    // A run queued or running for the branch, else one already made for this dispatch, is
    // followed instead: its stage is kept, and the next pass reads it. A running run comes
    // first: one made earlier and ended may be behind it.
    let wanted = (flight.branch.as_str(), action.as_str(), head.as_str());
    let made = || {
        runs.iter()
            .filter(|run| titled(run) == Some(wanted))
            .max_by_key(|run| run.id)
    };
    if let Some(run) = in_flight(&runs, &flight.branch).or_else(made) {
        let step = match run.ended() {
            None => Step::InFlight {
                run: run.id,
                branch: flight.branch.clone(),
            },
            Some(_) => Step::Made {
                action,
                run: run.id,
            },
        };
        let named = titled(run).and_then(|(_, word, at)| Some((Action::named(word)?, at)));
        // A run whose name gives no action is waited for, and nothing kept.
        if let Some((action, at)) = named {
            let base = if action == Action::Open {
                at.to_owned()
            } else {
                base
            };
            flight.stage = Stage::Run {
                action,
                head: at.to_owned(),
                base,
                at: now(),
            };
            store.keep(flight)?;
        }
        return Ok(step);
    }
    // A merge can already be dispatched without a run in the listing. Stay at the pull
    // request so the next pass reads main again and updates the branch when it moves.
    if action == Action::Merge
        && let Some(other) = store.rows.iter().find(|row| {
            row.name != store.name
                && row.deploy.as_ref().is_some_and(|other| {
                    other.enabled
                        && other.repository.eq_ignore_ascii_case(&s.repository)
                        && other.file == s.file
                })
                && store.file.get(&row.name).is_some_and(Kept::merging)
        })
    {
        return Ok(Step::Merging(other.name.clone()));
    }
    let before = store.kept.flight.clone();
    flight.stage = Stage::Run {
        action,
        head: head.clone(),
        base,
        at: now(),
    };
    let (tag, branch) = (flight.core.clone(), flight.branch.clone());
    let lines = serde_json::Value::from(flight.lines.clone()).to_string();
    let rollback = if flight.back.is_some() {
        "true"
    } else {
        "false"
    };
    let carried = flight.carried.input();
    store.keep(flight)?;
    let mut inputs = vec![
        ("action", action.as_str()),
        ("file", s.file.as_str()),
        ("branch", branch.as_str()),
        ("lines", lines.as_str()),
        ("expected_head", head.as_str()),
        ("rollback", rollback),
    ];
    if let Some((name, value)) = &carried {
        inputs.push((name, value));
    }
    let Err(failed) = gh.dispatch(&s.workflow, &inputs) else {
        return Ok(Step::Dispatched {
            action,
            branch,
            head,
        });
    };
    match Answer::of(&failed) {
        Answer::Unclear => Err(Problem::Unanswered { action, failed }),
        Answer::Unmade => {
            store.kept.flight = before;
            store.save()?;
            Err(failed.into())
        }
        Answer::Refused => {
            let why = failed.to_string();
            store.fail(release, &tag, Failure::Rejected { action, why })
        }
    }
}

/// Posts each ended deploy's line the webhook has not taken yet; one it refuses is tried again
/// next pass.
async fn tell(release: &super::Release, store: &mut Store<'_>) {
    let repo = &release.repository;
    let mut changed = false;
    for ended in store.kept.ended.iter_mut().chain(&mut store.kept.raised) {
        let Some(line) = &ended.untold else {
            continue;
        };
        if let Some(file) = &release.webhook_file
            && let Err(why) = post(file, line).await
        {
            tracing::info!(
                "cm run: deploy: {repo}: the webhook was not told, trying again next pass: {why}"
            );
            continue;
        }
        ended.untold = None;
        changed = true;
    }
    if changed && let Err(problem) = store.save() {
        tracing::info!("cm run: deploy: {repo}: {problem}");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_document_run_blocks_dispatch_through_ten_minutes() {
        let run = DocumentRun {
            status: "completed".into(),
            created_at: "1970-01-01T00:01:00Z".into(),
        };
        assert!(matches!(run.blocks_dispatch(660), Ok(true)));
        assert!(matches!(run.blocks_dispatch(661), Ok(false)));
    }

    #[test]
    fn schema_cards_escape_tag_paths_without_colliding_with_flat_tags() {
        let nested = schema_card_id("app", "service/v1.2.3").unwrap();
        assert_eq!(
            nested.as_str(),
            "deploy-app.service~2Fv1.2.3-stays-up-across-a-schema-move"
        );
        assert_ne!(nested, schema_card_id("app", "service-v1.2.3").unwrap());
    }

    #[test]
    fn the_digest_is_the_one_for_the_whole_image_tag() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let body = format!(
            "## Changes\n- ghcr.io/example-org/example-app:v0.123.0@sha256:{}\n\n\
             ## Container images\n\n\
             - `ghcr.io/example-org/example-app:v0.123.0-debug@sha256:{a}`\n\
             - `ghcr.io/example-org/example-app:v0.123.0@sha256:{b}`\n\n## Charts\n",
            "c".repeat(64)
        );
        let image = "ghcr.io/example-org/example-app:v0.123.0";
        assert_eq!(digest(&body, image), Some(format!("sha256:{b}")));
        let table = format!(
            "### Container images\n| image | digest |\n|---|---|\n\
             | ghcr.io/example-org/example-app:v0.123.0 | sha256:{a} |\n"
        );
        assert_eq!(digest(&table, image), Some(format!("sha256:{a}")));
        assert_eq!(
            digest(&body, "ghcr.io/example-org/example-app:v0.123"),
            None
        );
        assert_eq!(digest("## Container images\n", image), None);
    }

    #[test]
    fn an_image_names_its_repository_without_tag_digest_or_mistaking_a_port() {
        for (image, named) in [
            (
                "ghcr.io/example-org/example-app:v0.1.0",
                "ghcr.io/example-org/example-app",
            ),
            (
                "registry.example.net:5000/app@sha256:ab",
                "registry.example.net:5000/app",
            ),
            (
                "registry.example.net:5000/app:v1@sha256:ab",
                "registry.example.net:5000/app",
            ),
            ("app", "app"),
        ] {
            assert_eq!(repository(image), named);
        }
    }

    const EVERY: Duration = Duration::from_secs(30);

    fn tick(pass: u64) -> Tick {
        Tick {
            pass,
            every: EVERY,
            running: Version::new(0, 1, 0),
        }
    }

    /// A watch whose look at pass 1, `ago` before now, was answered or not.
    fn looked(ago: Duration, answered: bool) -> Watch {
        let mut watch = Watch::default();
        watch.begin(tick(1));
        assert_eq!(watch.waited, Duration::ZERO);
        watch.end(tick(1), answered, false);
        if let Some((_, ended)) = &mut watch.last {
            *ended = ended.checked_sub(ago).unwrap();
        }
        watch
    }

    #[test]
    fn a_wait_counts_only_between_two_passes_in_a_row_the_first_answered() {
        let waited = |ago, answered, pass| {
            let mut watch = looked(Duration::from_secs(ago), answered);
            watch.begin(tick(pass));
            watch.waited
        };
        let ten = waited(10, true, 2);
        assert!(ten >= Duration::from_secs(10) && ten < EVERY, "{ten:?}");
        // The loop was busy elsewhere for the rest.
        assert_eq!(waited(60 * 60, true, 2), EVERY);
        // It ran a pass without looking, or got no answer.
        assert_eq!(waited(10, true, 3), Duration::ZERO);
        assert_eq!(waited(10, false, 2), Duration::ZERO);
    }

    #[test]
    fn a_long_look_counts_whole_and_once() {
        let mut watch = looked(Duration::ZERO, true);
        watch.begin(tick(2));
        let hour = Duration::from_secs(60 * 60);
        watch.began = watch.began.checked_sub(hour).unwrap();
        assert!(watch.take() >= hour);
        assert!(watch.time() < hour);
    }

    #[test]
    fn of_the_looks_at_the_merge_run_only_what_came_after_the_merge_counts() {
        let seconds = Duration::from_secs;
        let mut watch = Watch {
            // An hour before the merge at 5000, one across it, and one after it.
            merging: vec![
                (4000, seconds(3600)),
                (5010, seconds(30)),
                (5040, seconds(30)),
            ],
            ..Watch::default()
        };
        assert_eq!(watch.since_merge(5000), seconds(40));
        watch.begin(tick(1));
        watch.end(tick(1), false, true);
        assert_eq!(watch.merging.len(), 3);
        watch.end(tick(1), true, true);
        assert_eq!(watch.merging.len(), 4);
        watch.end(tick(1), true, false);
        assert_eq!(watch.since_merge(0), Duration::ZERO);
        // The look that first sees the merge counts from the merge too.
        let live = Live::new(String::new(), now(), Duration::ZERO);
        assert!(live.with(seconds(3600)) < seconds(60));
    }

    #[tokio::test]
    async fn an_answer_cut_short_is_none_and_a_refusal_cut_short_is_an_answer() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for (status, silent) in [(200, true), (403, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let argo = Argo {
                http: reqwest::Client::new(),
                base: format!("http://{}", listener.local_addr().unwrap()),
            };
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let head = format!("HTTP/1.1 {status} X\r\ncontent-length: 100\r\n\r\n{{");
                stream.write_all(head.as_bytes()).await.unwrap();
            });
            let read = argo.app("example").await;
            server.await.unwrap();
            assert_eq!(matches!(read, Err(Problem::Silent(_))), silent, "{status}");
            assert_eq!(matches!(read, Err(Problem::Argo(_))), !silent, "{status}");
        }
    }

    /// An app of two charts, its cache listed first, the spec at `spec` and the operation, in
    /// `phase`, at `on`.
    fn two_charts(spec: [&str; 2], phase: &str, on: [&str; 2]) -> App {
        let sources = |[cache, app]: [&str; 2]| {
            serde_json::json!([
                {"chart": "example-cache", "targetRevision": cache},
                {"chart": "example-app", "targetRevision": app}
            ])
        };
        serde_json::from_value(serde_json::json!({
            "spec": {"sources": sources(spec)},
            "status": {
                "sync": {"status": "Synced", "revisions": on,
                    "comparedTo": {"sources": sources(spec)}},
                "operationState": {"phase": phase,
                    "operation": {"sync": {"sources": sources(on)}}}}
        }))
        .unwrap()
    }

    #[test]
    fn the_releases_chart_is_the_one_the_spec_names_at_its_version_wherever_listed() {
        let new = ["7.0.0", "1.4.1"];
        let done = two_charts(new, "Succeeded", new);
        assert!(done.synced_on("1.4.1") && done.ran(Some("1.4.1")));
        let old = two_charts(new, "Succeeded", ["7.0.0", "1.4.0"]);
        assert!(!old.synced_on("1.4.1") && !old.ran(Some("1.4.1")));
        assert_eq!(old.stuck("1.4.1"), None);
        let running = two_charts(new, "Running", ["7.0.0", "1.4.0"]);
        assert_eq!(running.stuck("1.4.1"), Some("1.4.0"));
        assert_eq!(two_charts(new, "Running", new).stuck("1.4.1"), None);
        // The cache's own version says nothing of the release's chart.
        let cache = two_charts(new, "Succeeded", ["1.4.1", "1.4.0"]);
        assert!(!cache.ran(Some("1.4.1")));
        // Both at the release's version: both must have moved.
        let both = two_charts(["1.4.1", "1.4.1"], "Succeeded", ["1.4.1", "1.4.0"]);
        assert!(!both.synced_on("1.4.1") && !both.ran(Some("1.4.1")));
        assert!(old.saw("example").contains(
            "last operation Succeeded on chart 7.0.0 and 1.4.0; the spec names chart 7.0.0 and 1.4.1"
        ));
    }

    #[test]
    fn a_pin_line_reads_back_through_its_template() {
        let found = |template: &str, line: &str| unfill(template, line);
        let read = |pairs: &[(usize, &str)]| {
            Some(pairs.iter().map(|(i, v)| (*i, (*v).to_owned())).collect())
        };
        assert_eq!(
            found("appVersion: {core}", "appVersion: 0.122.0"),
            read(&[(0, "0.122.0")])
        );
        assert_eq!(
            found("image: x@{digest} # {chart}", "image: x@sha256:ab # 1.4.0"),
            read(&[(2, "sha256:ab"), (1, "1.4.0")])
        );
        // The last hole runs to the end, a literal after it matched at the end.
        assert_eq!(found("v{core}.", "v1.2.3."), read(&[(0, "1.2.3")]));
        assert_eq!(found("appVersion: {core}", "chartVersion: 1.4.0"), None);
        assert_eq!(found("appVersion: {core}", "appVersion: "), None);
        assert_eq!(found("{core}{chart}", "0.1.01.4.0"), None);
        assert_eq!(found("replicas: 1", "replicas: 1"), read(&[]));
        let text = "# pins\n  appVersion: 0.123.0\nreplicas: 1\n";
        assert!(holds(text, &["appVersion: 0.123.0".to_owned()]));
        assert!(!holds(text, &["appVersion: 0.122.0".to_owned()]));
    }

    #[test]
    fn a_template_matching_two_lines_reads_the_one_the_other_release_did_not_leave() {
        let templates = [
            "appVersion: {core}",
            "chartVersion: {chart}",
            "image: {digest}",
        ]
        .map(str::to_owned);
        // An unchanged nested image line before the app's own, in both pin files.
        let file = |core: &str, chart: &str, digest: &str| {
            format!(
                "sidecar:\n  image: sha256:5c\nappVersion: {core}\nchartVersion: {chart}\n\
                 image: {digest}\n"
            )
        };
        let (old, new) = (
            file("0.122.0", "1.4.0", "sha256:01"),
            file("0.123.0", "1.4.1", "sha256:02"),
        );
        let read = |core: &str, chart: &str, digest: &str| {
            Some([core, chart, digest].map(|v| Some(v.to_owned())))
        };
        assert_eq!(
            pinned(&templates, &old, Some(&new)),
            read("0.122.0", "1.4.0", "sha256:01")
        );
        assert_eq!(
            pinned(&templates, &new, Some(&old)),
            read("0.123.0", "1.4.1", "sha256:02")
        );
        // Read against nothing, or a file that leaves both, it reads two ways: no release.
        assert_eq!(pinned(&templates, &old, None), None);
        assert_eq!(pinned(&templates, &old, Some(&old)), None);
        // A pin both releases share, the one line it matches, still reads.
        let same = file("0.123.0", "1.4.0", "sha256:02");
        assert_eq!(
            pinned(&templates, &same, Some(&old)),
            read("0.123.0", "1.4.0", "sha256:02")
        );
    }

    #[test]
    fn a_schema_moves_unless_both_releases_declare_the_same_one() {
        assert_eq!(schema_move("v1", Some("3\n"), "v2", Some("3")), None);
        let moved = |was, is| schema_move("v1", was, "v2", is);
        assert_eq!(
            moved(Some("3"), Some("4")).as_deref(),
            Some("v1 declares store schema \"3\" and v2 declares \"4\"")
        );
        assert_eq!(
            moved(None, Some("4")).as_deref(),
            Some("v1 declares store schema none and v2 declares \"4\"")
        );
        assert!(moved(None, None).is_some());
        // A blank file declares none, so two blank files are a move too.
        assert_eq!(
            moved(Some(""), Some("\n")).as_deref(),
            Some("v1 declares store schema none and v2 declares none")
        );
    }

    #[test]
    fn templates_fill_core_chart_and_digest() {
        let pins = Pins {
            core: "0.123.0",
            chart: Some("1.4.1"),
            digest: "sha256:ab",
        };
        assert_eq!(
            pins.fill("app: {core} chart: {chart} image: {digest}"),
            "app: 0.123.0 chart: 1.4.1 image: sha256:ab"
        );
    }

    #[test]
    fn after_a_rollback_the_release_before_is_the_live_one() {
        let ended = |tag: &str, failed: bool| {
            let line = json!({"line": "it failed", "at": 5, "merged": true});
            json!({"tag": tag, "untold": null, "failed": failed.then_some(line)})
        };
        let live = |ended: Vec<serde_json::Value>| {
            // A raise names a client's version, never the app's.
            let raised = json!([{"tag": "9.9.9", "untold": null}]);
            let kept = json!({"flight": null, "ended": ended, "raised": raised});
            let kept: Kept = serde_json::from_value(kept).unwrap();
            kept.live().map(str::to_owned)
        };
        assert_eq!(live(vec![]), None);
        assert_eq!(live(vec![ended("v0.1.0", true)]), None);
        let both = vec![ended("v0.1.0", false), ended("v0.2.0", true)];
        assert_eq!(live(both).as_deref(), Some("v0.1.0"));
    }

    #[test]
    fn a_turn_waited_for_is_one_step_however_long_ago_it_was_sent() {
        let stood = |seconds| match (Step::Answering { seconds }).stood() {
            Stood::Step { key, what } => (key, what),
            _ => panic!("not a step"),
        };
        assert_eq!(stood(1), stood(61));
    }

    #[test]
    fn a_run_name_gives_branch_action_and_head() {
        let run = |title: &str, status: &str| Run {
            id: 1,
            display_title: title.to_owned(),
            status: status.to_owned(),
            conclusion: None,
            run_attempt: 1,
            event: None,
        };
        let open = run("deploy pins/a open abc", "queued");
        assert_eq!(titled(&open), Some(("pins/a", "open", "abc")));
        assert_eq!(titled(&run("deploy pins/a open", "queued")), None);
        assert_eq!(titled(&run("Deploy pins/a open abc", "queued")), None);
        let runs = [
            run("deploy pins/b merge abc", "in_progress"),
            run("deploy pins/a open abc", "completed"),
        ];
        assert!(in_flight(&runs, "pins/a").is_none());
        assert!(in_flight(&runs, "pins/b").is_some());
    }
}
