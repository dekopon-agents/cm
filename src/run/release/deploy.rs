//! One ship per app, from a shared view of main and the ready release journals.
//! Only the pins changed by the run's own squash belong to its live check
//! and rollback. A pin already on main gets a check without a rollback.
//! Each deploy write is recorded before it is made. See also config and raise.
//! On a mismatch, the optional client workflow fetches the document.
//! Only GitHub tracks the document runs.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::utf8_percent_encode;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::task::JoinHandle;

use self::raise::Ran;
use super::Release;
use super::condition::{self, After, Condition, Kind, Read, headers, key, secret};
use super::turn::{self, Heard};
use super::{
    Answer, Control, Failed, Gh, GitRef, PART, Report, Run, Runs, Stood, Tick, UNSEEN, Unread,
    Version, now, post, stuck,
};
use crate::compat;
use crate::error::Error;
use crate::id::Id;
use sha2::{Digest, Sha256};

mod config;
mod pins;
mod ship;
pub(in crate::run) use ship::deploy;
mod raise;

use pins::Installation;
pub(in crate::run) use pins::PinFiles;

pub(super) use raise::ran;

/// Time spent looking from the merge.
const DEADLINE: Duration = Duration::from_secs(30 * 60);
/// The parent app is refreshed once if its sync check has not passed by then.
const REFRESH: Duration = Duration::from_secs(60);
/// A new pod has this long from creation to become healthy.
const STARTUP: Duration = Duration::from_secs(10 * 60);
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
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    #[serde(default)]
    pub(super) enabled: bool,
    #[serde(skip)]
    installation: Installation,
    /// The deploy repository, `owner/name`.
    pub(super) repository: String,
    workflow: String,
    file: String,
    #[serde(rename = "branch")]
    _branch: Option<String>,
    pub(super) lines: Vec<String>,
    #[serde(rename = "render_check")]
    _render_check: Option<String>,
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
    argo_apps: Apps,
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
    /// Paths that may ship without review. Pin files are always excluded.
    #[serde(default)]
    config_free: Vec<String>,
}

/// The deployed app alone, or its parent followed by the app.
#[derive(Clone, Deserialize)]
#[serde(untagged, expecting = "argo_apps with one app or a parent and an app")]
enum Apps {
    Single([String; 1]),
    Pair([String; 2]),
}

impl Apps {
    fn app(&self) -> &str {
        match self {
            Self::Single([app]) | Self::Pair([_, app]) => app,
        }
    }

    fn parent(&self) -> Option<&str> {
        match self {
            Self::Single(_) => None,
            Self::Pair([parent, _]) => Some(parent),
        }
    }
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
#[derive(Clone, Deserialize)]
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
    line: Option<String>,
    #[serde(rename = "branch")]
    _branch: Option<String>,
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
        Check::ARGO.into_iter().filter(|check| match check {
            Check::Parent => self.argo_apps.parent().is_some(),
            Check::Pods => !self.no_pod,
            _ => true,
        })
    }

    /// Every step of the live check, in order: Argo CD's, then the declared checks.
    fn steps(&self) -> impl Iterator<Item = Check> {
        let after = self.checks().map(|(check, _)| check);
        self.argo_steps().chain(after)
    }

    fn turn(&self, answered: usize) -> Option<(Check, &condition::Turn)> {
        self.checks()
            .filter_map(|(check, after)| match after {
                After::Turn(turn) => Some((check, turn)),
                After::Http(_) | After::Probe(_) => None,
            })
            .nth(answered)
    }
}

/// A release's core tag, in its repository.
pub(super) struct Tagged<'a> {
    pub(super) repository: &'a str,
    pub(super) tag: &'a str,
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
/// If neither file changed those lines, use the known pins of this row.
/// Reading a file alone, only a version can fill a chart pin. None when a template matches
/// no line or the pins still read two ways. A missing hole stays empty.
fn pinned(
    templates: &[String],
    text: &str,
    unchanged: Option<(&str, &[String])>,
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
        if let Some((other, known)) = unchanged {
            if read.len() > 1 {
                let changed = matches(Some(other));
                if changed.is_empty() {
                    // A raise or core-only ship can leave multiple matching lines
                    // untouched. Only the deployed row's own line identifies it.
                    read.retain(|fields| {
                        known.iter().any(|line| {
                            unfill(template.trim(), line.trim()).as_ref() == Some(fields)
                        })
                    });
                } else {
                    read = changed;
                }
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
    fn read(
        release: &super::Release,
        s: &Settings,
        text: &str,
        unchanged: &str,
        known: &[String],
    ) -> Option<Self> {
        let [Some(core), chart, Some(digest)] = pinned(&s.lines, text, Some((unchanged, known)))?
        else {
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

    fn restore(&self, s: &Settings, pin: &Pin, back: Back) -> Pin {
        let pins = self.pins();
        Pin {
            core: self.tag.clone(),
            chart_version: self.chart.clone(),
            digest: self.digest.clone(),
            lines: s.lines.iter().map(|line| pins.fill(line)).collect(),
            back: Some(back),
            ..pin.clone()
        }
    }
}

/// Every one of `lines` is a line of `text`, both trimmed.
fn holds(text: &str, lines: &[impl AsRef<str>]) -> bool {
    lines
        .iter()
        .all(|line| text.lines().any(|had| had.trim() == line.as_ref().trim()))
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
    image_digest(body, |word| word == image)
}

fn image_digest(body: &str, matches: impl Fn(&str) -> bool) -> Option<String> {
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
                .any(|word| word.split('@').next().is_some_and(&matches));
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

/// A run of the deploy workflow, as its name tells it: `deploy <branch> <action> <head>`.
fn titled(run: &Run) -> Option<(&str, &str, &str)> {
    let mut words = run.display_title.split_whitespace();
    if words.next()? != "deploy" {
        return None;
    }
    let named = (words.next()?, words.next()?, words.next()?);
    words.next().is_none().then_some(named)
}

/// One row's complete pins. Older flights have no row or file saved.
#[derive(Clone, Deserialize, Serialize)]
struct Pin {
    #[serde(default)]
    name: String,
    #[serde(default)]
    file: String,
    core: String,
    chart_version: Option<String>,
    digest: String,
    lines: Vec<String>,
    raise: Option<Version>,
    back: Option<Back>,
}

impl Pin {
    fn row<'a>(&self, rows: &'a [Release]) -> Result<&'a Release, Problem> {
        rows.iter()
            .find(|r| r.name == self.name)
            .ok_or_else(|| Problem::File(format!("missing release row {}", self.name)))
    }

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

    fn tag(&self) -> &str {
        self.back.as_ref().map_or(&self.core, |back| &back.core)
    }
}

/// Keep the old single-row shape for flights already in their live check.
#[derive(Clone, Deserialize, Serialize)]
struct Flight {
    #[serde(flatten)]
    pin: Pin,
    #[serde(default)]
    others: Vec<Pin>,
    stage: Stage,
    branch: String,
    pull: Option<u64>,
    run_id: Option<u64>,
}

impl Flight {
    fn members(&self) -> impl Iterator<Item = &Pin> {
        std::iter::once(&self.pin).chain(&self.others)
    }

    fn lines(&self) -> BTreeMap<&str, Vec<&str>> {
        let mut files = BTreeMap::<_, Vec<_>>::new();
        for pin in self.members() {
            files
                .entry(pin.file.as_str())
                .or_default()
                .extend(pin.lines.iter().map(String::as_str));
        }
        files
    }

    fn pinned_at(&self, gh: &Gh<'_>, at: &str) -> Result<bool, Unread> {
        for (file, lines) in self.lines() {
            if !gh.file(file, at)?.is_some_and(|text| holds(&text, &lines)) {
                return Ok(false);
            }
        }
        Ok(true)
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
    format!("`{}`", lines.last().map_or("", String::as_str))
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
    /// cm shipped a rollback.
    Rollback,
    /// `main` no longer pinned the failed release: what it pins is checked instead.
    Found,
}

impl Back {
    /// The failure and merge are shared, but each row has its own release.
    fn told(&self, repo: &str, pin: &Pin, outcome: &str) -> String {
        format!(
            "{repo}: {} failed {}; it merged as {}. {outcome}",
            subject(pin.tag(), pin.raise),
            self.failed,
            self.merge
        )
    }

    /// What was put back, for the line.
    fn put(&self, restored: &str, merge: &str) -> String {
        match self.how {
            How::Rollback => format!("Rolled back to {restored}, merged as {merge}"),
            How::Found => format!("Main pins {restored} at {merge}"),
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
    Ship {
        head: String,
        at: u64,
    },
    // Read only during upgrade. A merge can have rebuilt its head.
    Run {
        action: String,
        head: String,
        at: u64,
    },
    #[serde(rename = "pull")]
    Abandoned {},
    Live(Live),
    /// A pin already on main belongs to somebody else.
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
    /// When the deploy merged.
    since: u64,
    /// The time from the merge the loop spent looking: it ends at [`DEADLINE`].
    #[serde(default)]
    spent: Duration,
    /// The parent app's one refresh was made.
    refreshed: bool,
    #[serde(default)]
    asked: Asked,
    #[serde(default)]
    answered: usize,
    /// Where each check stood at the last look, in order.
    #[serde(default)]
    checks: Vec<Condition>,
}

/// Each distinct turn has one window, even across a restart.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Asked {
    #[default]
    #[serde(alias = "cut")]
    No,
    #[serde(alias = "once", alias = "again")]
    Started {
        /// When first sent, in Unix seconds. Older journals kept the last send.
        sent: u64,
        /// Identifies this attempt across local changes of pass owner.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<u64>,
        /// Time spent waiting for the gateway and checking between attempts.
        /// Older journals cannot distinguish downtime from time spent asking.
        #[serde(default)]
        spent: Duration,
    },
    /// Only the final pin check on main remains.
    Answered,
}

impl Live {
    fn new(merge: String, since: u64, spent: Duration) -> Self {
        Self {
            merge,
            since,
            spent,
            refreshed: false,
            asked: Asked::No,
            answered: 0,
            checks: Vec::new(),
        }
    }

    /// Keep the last gateway result while earlier checks delay a retry. Other checks
    /// not reached on this pass are unknown.
    fn stand(&mut self, s: &Settings, looks: &[(Check, Read)]) {
        let was = std::mem::take(&mut self.checks);
        let pending = s.turn(self.answered).map(|(check, _)| check);
        self.checks = s
            .steps()
            .map(|check| {
                let name = check.to_string();
                let was = was.iter().find(|was| was.is(&name));
                match looks.iter().find(|(looked, _)| *looked == check) {
                    Some((_, read)) => Condition::new(was, name, read),
                    None if Some(check) == pending
                        && matches!(self.asked, Asked::Started { .. })
                        && let Some(previous) = was =>
                    {
                        previous.clone()
                    }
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
    Ship(String),
    PinsMoved { main: String },
    Live(Unmet),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ship(why) => f.write_str(why),
            Self::PinsMoved { main } => {
                write!(f, "main at {main} no longer confirms the release's pins")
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
    /// A known pin edit invalidates any earlier review command.
    Pin(String),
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
    Ship(String),
    Behind {
        what: String,
        since: u64,
    },
    Waiting(Unmet),
    /// Argo CD or the forge gave no answer: the pass's time does not count. `others` are the
    /// other checks that do not hold.
    Unanswered {
        check: Check,
        saw: String,
        others: Unmet,
    },
    Refreshed(String),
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
    /// Someone changed at least one of the failed deploy's pins.
    Found {
        main: String,
        pins: String,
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
                write!(f, "holding the deploy of {tag}, with nothing opened")?;
                match hold {
                    Hold::Client(why) => write!(f, ", until a released client can read it: {why}"),
                    Hold::Pin(why) => write!(f, ": {why}"),
                    Hold::Config(why) => {
                        write!(f, ", until the config its cards need is known: {why}")
                    }
                }
            }
            Self::Stopped { tag, failed, until } => write!(
                f,
                "not deploying {tag}: the deploy of {failed} merged and then failed. {until}"
            ),
            Self::Unraised(why) => write!(f, "not raising the oldest accepted client: {why}"),
            Self::Ship(what) | Self::Behind { what, .. } => f.write_str(what),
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
                    "waiting for the check's answer, first sent {seconds} seconds ago"
                )
            }
            Self::Failing { subject, failed } => write!(f, "{subject} failed {failed}"),
            Self::Found { main, pins } => write!(
                f,
                "pins changed on main at {main} after the failed deploy. Checking {pins}"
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
    Unanswered(Failed),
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
            Self::Held { hold, .. } => Stood::Held {
                key: match hold {
                    Hold::Client(_) => "held",
                    Hold::Config(_) | Hold::Pin(_) => "config",
                },
                what,
            },
            Self::Ship(_) => Stood::Step {
                key: "ship".into(),
                what,
            },
            Self::Behind { since, .. } => Stood::Behind {
                since: *since,
                what,
            },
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
                Self::Unanswered(_) => "unanswered",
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
            Self::Unanswered(failed) => write!(
                f,
                "the ship dispatch got no clear answer ({failed}), waiting for its run"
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
    #[serde(default)]
    review: Option<ship::Review>,
    #[serde(default)]
    last: Option<ship::Last>,
    #[serde(default)]
    omitted: Option<(String, u64)>,
    #[serde(default)]
    skipped: Option<String>,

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

    fn request(&self) -> Option<u64> {
        let (Stage::Live(live) | Stage::Earlier(live)) = &self.flight.as_ref()?.stage else {
            return None;
        };
        match live.asked {
            Asked::Started { request, .. } => request,
            Asked::No | Asked::Answered => None,
        }
    }

    fn merging(&self) -> bool {
        self.flight
            .as_ref()
            .is_some_and(|f| matches!(f.stage, Stage::Ship { .. } | Stage::Run { .. }))
    }

    fn live(&self) -> Option<&Ended> {
        self.ended.iter().rev().find(|e| e.failed.is_none())
    }

    /// The core tag of the newest deploy when it merged and then failed. Nothing is deployed
    /// after it until the settings go past it, so no newer entry hides it.
    fn fallen(&self) -> Option<(&str, &Fallen)> {
        let last = self.ended.last()?;
        let fallen = last.failed.as_ref()?;
        fallen.merged.then_some((&last.tag, fallen))
    }
}

/// Any one member can unblock the whole deploy.
fn until<'a>(members: impl Iterator<Item = (&'a Release, &'a str)>) -> String {
    let choices: Vec<_> = members
        .map(|(row, tag)| (format!("[release.{}.deploy]", row.name), row.bare(tag)))
        .collect();
    if let [(row, version)] = choices.as_slice() {
        return format!("Nothing more is deployed until {row} says past = \"{version}\".");
    }
    let settings = choices
        .into_iter()
        .map(|(row, version)| format!("{row} past = \"{version}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "For this shared deploy, set one of {settings} or set enabled = false on any of those rows."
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

impl Passed {
    fn lines(&self, s: &Settings, core: &str) -> Vec<String> {
        let pins = Pins {
            core,
            chart: self.chart_version.as_deref(),
            digest: &self.digest,
        };
        s.lines.iter().map(|line| pins.fill(line)).collect()
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Fallen {
    line: String,
    at: u64,
    /// It failed after its merge. False in a journal from before it was kept, too.
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    group: Option<String>,
}

struct Store<'a> {
    file: &'a mut super::state::File<Kept>,
    rows: &'a [super::Release],
    name: &'a str,
    kept: Kept,
    /// The cm that makes the pass.
    running: Version,
    /// Asked just before anything new begins, since the reads that lead there are slow.
    interrupt: &'a Control,
}

impl<'a> Store<'a> {
    fn new(
        name: &'a str,
        file: &'a mut super::state::File<Kept>,
        rows: &'a [Release],
        running: Version,
        interrupt: &'a Control,
    ) -> Self {
        Self {
            kept: file.get(name).cloned().unwrap_or_default(),
            file,
            rows,
            name,
            running,
            interrupt,
        }
    }

    fn turn_lock(&self) -> Result<Option<crate::file_lock::FileLock>, Problem> {
        let dir = self
            .file
            .path
            .parent()
            .ok_or_else(|| Problem::File("missing deploy directory".into()))?;
        crate::run::repeat::hold_pass(dir, &format!("turn-{}.lock", self.name)).map_err(state_error)
    }

    fn answer_path(&self) -> PathBuf {
        self.file
            .path
            .with_file_name(format!("turn-{}.json", self.name))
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

    fn keep_run(&mut self, flight: &Flight, run: &Run) -> Result<(), Problem> {
        if flight.run_id != Some(run.id) {
            self.keep(Flight {
                run_id: Some(run.id),
                ..flight.clone()
            })?;
        }
        Ok(())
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

    fn end(
        &mut self,
        check_failed: bool,
        card: Option<(&str, OwnerCard)>,
        notice: impl Fn(&Release, &Pin) -> String,
    ) -> Result<Step, Problem> {
        let Some(flight) = self.kept.flight.take() else {
            return Err(Problem::File("missing deploy in flight".into()));
        };
        let mut changes = BTreeMap::from([(self.name.to_owned(), self.kept.clone())]);
        if let Some((name, card)) = card {
            changes
                .entry(name.to_owned())
                .or_insert_with(|| self.file.get(name).cloned().unwrap_or_default())
                .cards
                .push(card);
        }
        let members = flight
            .members()
            .map(|pin| Ok((pin.row(self.rows)?, pin)))
            .collect::<Result<Vec<_>, Problem>>()?;
        let failed = check_failed || flight.pin.back.is_some();
        let resume = (failed && flight.pin.raise.is_none())
            .then(|| until(members.iter().map(|(row, pin)| (*row, pin.tag()))));
        for (row, pin) in members {
            let tag = pin.tag();
            let kept = changes
                .entry(pin.name.clone())
                .or_insert_with(|| self.file.get(&pin.name).cloned().unwrap_or_default());
            kept.review = None;
            kept.omitted = None;
            kept.last = None;
            if pin.raise.is_none()
                && (matches!(flight.stage, Stage::Earlier(_)) && check_failed
                    || pin.back.as_ref().is_some_and(|back| {
                        matches!(back.how, How::Found) && back.lines != pin.lines
                    }))
            {
                kept.skipped = Some(tag.to_owned());
            }
            let mut line = notice(row, pin);
            if let Some(resume) = &resume {
                line = format!("{line} {resume}");
            }
            tracing::info!("cm run: deploy: {line}");
            let (tag, ended) = match pin.raise {
                Some(client) => (client.to_string(), &mut kept.raised),
                None => (tag.to_owned(), &mut kept.ended),
            };
            ended.push(Ended {
                tag,
                untold: row.tells(failed).then(|| line.clone()),
                failed: failed.then(|| Fallen {
                    line,
                    at: now(),
                    merged: true,
                    group: Some(flight.branch.clone()),
                }),
                passed: (!failed).then(|| Passed {
                    chart_version: pin.chart_version.clone(),
                    digest: pin.digest.clone(),
                }),
            });
            ended.drain(..ended.len().saturating_sub(ENDED));
        }
        self.file.put_many(changes).map_err(state_error)?;
        Ok(Step::Ended)
    }

    fn fail(&mut self, failure: Failure) -> Result<Step, Problem> {
        let Some(mut flight) = self.kept.flight.clone() else {
            return Err(Problem::File(failure.to_string()));
        };
        if flight.pin.back.is_none()
            && let Stage::Live(live) = &flight.stage
        {
            let subject = subject(&flight.pin.core, flight.pin.raise);
            let failed = failure.to_string();
            flight.stage = Stage::Failed {
                merge: live.merge.clone(),
                failed: failed.clone(),
            };
            self.keep(flight)?;
            return Ok(Step::Failing { subject, failed });
        }
        self.end(true, None, |row, pin| {
            let repo = &row.repository;
            let Some(back) = &pin.back else {
                let subject = subject(&pin.core, pin.raise);
                return format!(
                    "{repo}: {subject} failed {failure}. No rollback was attempted for a pin already on main."
                );
            };
            let outcome = match &flight.stage {
                Stage::Live(live) => {
                    let put = back.put(&pin.restores(), &live.merge);
                    let next = match back.how {
                        How::Found => "The app needs the owner.",
                        How::Rollback => "Nothing more is tried: the app is down and needs the owner.",
                    };
                    format!("{put}: its live check failed {failure}. {next}")
                }
                _ => format!(
                    "The rollback to {} failed: {failure}. Nothing more is tried: {} stays up and needs the owner.",
                    pin.restores(),
                    back.stays(pin.raise)
                ),
            };
            back.told(repo, pin, &outcome)
        })
    }
}

fn state_error(error: Error) -> Problem {
    Problem::State(Box::new(error))
}

/// When a deploy merged, in Unix seconds and never later than now. A time that does not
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
    commit: Option<Message>,
}

#[derive(Deserialize, Serialize)]
struct Message {
    message: String,
    committer: Committer,
}
#[derive(Deserialize, Serialize)]
struct Committer {
    date: String,
}
#[derive(Deserialize, Serialize)]
struct Parent {
    sha: String,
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
    fn fetch_document(&self, workflow: &str, interrupt: &Control) -> Result<(), Failed> {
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
        if !interrupt.halted() {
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

    /// The first parent of `sha`: `main` before the merge.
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

    fn revisions<'a>(&self, sync: &'a Sync) -> &'a [String] {
        if self.spec.sources.is_empty() {
            sync.revision.as_slice()
        } else {
            &sync.revisions
        }
    }

    /// For an app without a parent, match Git sources to revisions by position.
    /// A parent and its child keep accepting any matching revision.
    fn synced_at(
        &self,
        merge: &str,
        gh: &Gh,
        flight: &Flight,
        apps: &Apps,
    ) -> Result<bool, Unread> {
        let Some(sync) = self.sync().filter(|sync| sync.status == "Synced") else {
            return Ok(false);
        };
        let revisions: BTreeSet<_> = match apps {
            Apps::Single(_) => {
                let sources = self.spec.all();
                let synced = self.revisions(sync);
                if sources.len() != synced.len() {
                    return Ok(false);
                }
                sources
                    .iter()
                    .zip(synced)
                    .filter(|(source, _)| source.chart().is_none())
                    .map(|(_, revision)| revision.as_str())
                    .collect()
            }
            Apps::Pair(_) => sync
                .revision
                .iter()
                .chain(&sync.revisions)
                .map(String::as_str)
                .collect(),
        };
        let required = match apps {
            Apps::Single(_) if revisions.is_empty() => return Ok(false),
            Apps::Single(_) => revisions.len(),
            Apps::Pair(_) => 1,
        };
        let mut matched = usize::from(revisions.contains(merge));
        if matched == required {
            return Ok(true);
        }
        // Walk all the way to the merge to prove the revisions are above it on main.
        let mut commit = gh.main()?;
        while commit != merge {
            if matched < required
                && revisions.contains(commit.as_str())
                && flight.pinned_at(gh, &commit)?
            {
                matched += 1;
            }
            commit = gh.parent(&commit)?;
        }
        Ok(matched == required)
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
        let mut own = self
            .spec
            .all()
            .iter()
            .zip(self.revisions(sync))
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
    health: Option<Health>,
    #[serde(rename = "createdAt")]
    created_at: Option<String>,
}

impl Node {
    fn past_startup(&self) -> bool {
        let Some(created) = &self.created_at else {
            return false;
        };
        match OffsetDateTime::parse(created, &Rfc3339) {
            Ok(at) => OffsetDateTime::now_utc() - at >= STARTUP,
            Err(e) => {
                tracing::info!(
                    "cm run: deploy: pod {}: createdAt {created:?} does not read: {e}",
                    self.name
                );
                false
            }
        }
    }
}

impl Tree {
    fn images<'a>(&'a self, repo: &'a str) -> impl Iterator<Item = (&'a Node, &'a str)> {
        self.nodes
            .iter()
            .filter(|node| node.kind == "Pod")
            .flat_map(|pod| pod.images.iter().map(move |image| (pod, image.as_str())))
            .filter(move |(_, image)| repository(image) == repo)
    }

    /// An old pod can delay success, but must not hide a new pod that cannot start.
    fn pods(&self, app: &str, flight: &Flight, rows: &[Release]) -> Result<Read, Problem> {
        let mut waiting = None;
        for pin in flight.members() {
            let row = pin.row(rows)?;
            let Some(settings) = row.deploy.as_ref().filter(|s| !s.no_pod) else {
                continue;
            };
            let image = pin.pins(row).fill(&settings.image);
            let repo = repository(&image);
            let pinned = format!("@{}", pin.digest);
            let mut own = self.images(repo).peekable();
            if own.peek().is_none() {
                waiting.get_or_insert_with(|| {
                    format!("no pod in {app}'s resource tree runs an image from {repo}")
                });
            }
            for (pod, image) in own {
                if !image.ends_with(&pinned) {
                    waiting.get_or_insert_with(|| {
                        format!("pod {} runs {image}, not {}", pod.name, pin.digest)
                    });
                } else if let Some(health) = &pod.health
                    && !health.status.is_empty()
                    && health.status != "Healthy"
                {
                    let saw = format!("pod {} runs {image} and is {}", pod.name, health.status);
                    if pod.past_startup() {
                        return Ok(Read::Ended(format!(
                            "{saw} at least {} minutes after creation",
                            STARTUP.as_secs() / 60
                        )));
                    }
                    waiting.get_or_insert(saw);
                }
            }
        }
        Ok(match waiting {
            Some(why) => Read::Unmet(why),
            None => Read::Met("it holds".into()),
        })
    }
}

/// A fresh view of the workload, independent of any deployment in progress.
#[derive(Clone)]
pub(super) struct Workload {
    pub(super) version: Version,
    pub(super) problem: Option<Read>,
}

impl Settings {
    pub(super) fn has_pods(&self) -> bool {
        !self.no_pod
    }

    pub(super) async fn running<'a>(
        &self,
        publications: impl Future<Output = Result<BTreeMap<Version, &'a str>, Read>>,
    ) -> Result<Workload, Read> {
        let unread = |e: Problem| Read::Unread(e.to_string());
        let argo = Argo::new(self).map_err(unread)?;
        let name = self.argo_apps.app();
        let app = argo.app(name).await.map_err(unread)?;
        let tree = argo.tree(name).await.map_err(unread)?;
        let repo = repository(&self.image);
        let mut problem = None;
        let mut health = |who: &str, health: Option<&Health>| match health
            .map(|h| h.status.as_str())
        {
            Some("Healthy") => (),
            None | Some("" | "Unknown") => {
                problem.get_or_insert_with(|| Read::Unread(format!("missing health for {who}")));
            }
            Some(status) => problem = Some(Read::Unmet(format!("{who} is {status}"))),
        };
        health(name, app.status.as_ref().and_then(|s| s.health.as_ref()));
        let mut images = BTreeSet::new();
        let mut digests = BTreeSet::new();
        for (pod, image) in tree.images(repo) {
            health(&format!("pod {}", pod.name), pod.health.as_ref());
            if let Some((_, hash)) = image.split_once('@') {
                digests.insert(hash);
            }
            images.insert(image);
        }
        if digests.len() > 1 {
            return Err(Read::Unmet(format!("{name} runs mixed digests of {repo}")));
        }
        let releases = if digests.is_empty() {
            BTreeMap::new()
        } else {
            publications.await?
        };
        let mut version = None;
        for image in images {
            // A digest takes precedence over a mutable tag on the same reference.
            let found = if let Some((_, hash)) = image.split_once('@') {
                releases.iter().rev().find_map(|(&v, body)| {
                    let tag = self.image.replace("{core}", &v.to_string());
                    let found = image_digest(body, |word| {
                        unfill(&tag, word).is_some_and(|holes| {
                            holes
                                .iter()
                                .all(|(i, value)| *i == 1 && Version::parse(value).is_some())
                        })
                    });
                    (found.as_deref() == Some(hash)).then_some(v)
                })
            } else {
                unfill(&self.image, image).and_then(|holes| {
                    holes
                        .into_iter()
                        .find(|(i, _)| *i == 0)
                        .and_then(|(_, core)| Version::parse(&core))
                })
            }
            .ok_or_else(|| Read::Unread(format!("cannot identify {image} in {name}")))?;
            if let Some(previous) = version
                && previous != found
            {
                return Err(Read::Unmet(format!(
                    "{name} runs both {previous} and {found}"
                )));
            }
            version = Some(found);
        }
        let version =
            version.ok_or_else(|| Read::Unmet(format!("no pod in {name} runs {repo}")))?;
        Ok(Workload { version, problem })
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
            .no_gzip()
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
            let why = format!("{path} answered HTTP {}", status.as_u16());
            if status.is_server_error()
                || status == 429
                || (status == 403
                    && (response
                        .headers()
                        .get("x-ratelimit-remaining")
                        .is_some_and(|v| v == "0")
                        || response.headers().contains_key("retry-after")))
            {
                return Err(Problem::Silent(format!("Argo CD: {why}")));
            }
            return Err(Problem::Argo(why));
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

// A pass can move to another process while the gateway has a request open.
// Its task holds the row lock until the answer is published. Only the pass
// owner updates deploy.json. One answer per release, replaced on the next send.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Answered {
    request: u64,
    heard: Heard,
    spent: Duration,
}

/// The turn this loop asked. An answer stays until `deploy.json` holds what it changed, so a
/// write that fails is made again and the turn is not.
enum Turn {
    Open {
        handle: JoinHandle<(Heard, Instant)>,
        deadline: Instant,
    },
    Ended(Heard, Duration),
}

impl Turn {
    /// An open request uses its whole wait, even across a slow pass. During a drain
    /// count only up to the reply, since the loop cannot ask again.
    async fn poll(&mut self, halted: bool) {
        let Self::Open { handle, deadline } = self else {
            return;
        };
        let now = Instant::now();
        let (heard, ended) = if handle.is_finished() {
            handle
                .await
                .unwrap_or_else(|e| (Heard::NoAnswer(format!("the turn's task ended: {e}")), now))
        } else if now >= *deadline {
            handle.abort();
            (Heard::NoAnswer("the turn ran out of time".into()), now)
        } else {
            return;
        };
        let left = deadline.saturating_duration_since(if halted { ended } else { now });
        *self = Self::Ended(heard, turn::LIMIT.saturating_sub(left));
    }
}

/// What the loop keeps between passes besides `deploy.json`: the turn it asked, for the
/// current attempt, and the time it spent looking.
#[derive(Default)]
pub(super) struct Deployer {
    turn: Option<(u64, Turn)>,
    watch: Watch,
    /// Why each client's document cannot read a release's, none when it can. A tag's file does
    /// not change, so each pair is read and judged once.
    judged: BTreeMap<Pair, Vec<String>>,
    /// The repository and tag of each client's release seen on the forge.
    published: BTreeSet<[String; 2]>,
    /// The client floor for (release, current minimum) until either row is read again.
    minimum: Option<(String, Version, Result<Version, String>)>,
}

/// The repository, tag and path of a client's document, then of a release's.
type Pair = [[String; 3]; 2];

/// The source commit and the client's release tag are immutable. Keep only the last comparison.
#[derive(Default)]
pub(super) struct Documents(Option<(Pair, Read)>);

impl Documents {
    pub(super) fn check(
        &mut self,
        settings: &Settings,
        source: &Gh<'_>,
        commit: &str,
        client: Option<Tagged<'_>>,
        interrupt: &Control,
    ) -> Read {
        let Some(settings) = &settings.client else {
            return Read::Unread("no client configured".into());
        };
        let Some(client) = client else {
            return Read::Unread(format!("{} has no ready release yet", settings.row));
        };
        let pair = settings.pair(source, commit, &client);
        let mut read = match &self.0 {
            Some((kept, read)) if kept == &pair => read.clone(),
            _ => {
                let read = match settings.compare(source, commit, &client) {
                    Ok(read) => read,
                    Err(error) => return Read::Unread(error.to_string()),
                };
                self.0 = Some((pair, read.clone()));
                read
            }
        };
        settings.fetch(&mut read, Some(client), interrupt);
        read
    }
}

impl Client {
    fn pair(&self, source: &Gh<'_>, core: &str, client: &Tagged<'_>) -> Pair {
        [
            [client.repository, client.tag, &self.document],
            [source.repo, core, &self.serves],
        ]
        .map(|file| file.map(str::to_owned))
    }

    /// Retesting needs the same document, even for a change compatible with the old client.
    fn compare(
        &self,
        source: &Gh<'_>,
        commit: &str,
        client: &Tagged<'_>,
    ) -> Result<Read, Unusable> {
        let theirs = Gh {
            repo: client.repository,
            cancelled: source.cancelled,
        };
        let mut ours = document(&theirs, &self.document, client.tag)?;
        let mut live = document(source, &self.serves, commit)?;
        for doc in [&mut ours, &mut live] {
            if let Some(info) = doc
                .get_mut("info")
                .and_then(serde_json::Value::as_object_mut)
            {
                info.remove("version");
            }
        }
        if ours == live {
            return Ok(Read::Met(format!("{} has the same document", client.tag)));
        }
        let refusals = compat::refusals(&ours, &live);
        if refusals.is_empty() {
            let at = match crate::strict::exact(ours, &live) {
                Err(why) => format!(": {why}"),
                Ok(_) => String::new(),
            };
            return Ok(Read::Unmet(format!(
                "{} has a different document from {commit}{at}",
                client.tag
            )));
        }
        Ok(self.verdict(commit, client, &refusals))
    }

    fn fetch(&self, read: &mut Read, client: Option<Tagged<'_>>, interrupt: &Control) {
        if let (Read::Unmet(why), Some(workflow), Some(client)) = (read, &self.workflow, client)
            && let Err(failed) = interrupt
                .forge(client.repository)
                .fetch_document(workflow, interrupt)
        {
            why.push_str(&format!(
                "; fetching the document with {workflow}: {failed}"
            ));
        }
    }

    fn verdict(&self, core: &str, client: &Tagged<'_>, refusals: &[String]) -> Read {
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
                self.row,
                named.join("; ")
            ))
        }
    }
}

impl Deployer {
    /// Whether the turn was asked and has no answer yet.
    pub(super) fn asking(&self) -> bool {
        matches!(&self.turn, Some((_, Turn::Open { handle, .. })) if !handle.is_finished())
    }

    /// Whether the turn was asked and `deploy.json` does not hold how it ended.
    pub(super) fn unheard(&self) -> bool {
        self.turn.is_some()
    }

    /// Why the release `core` waits for its client, kept with its status; none when it does not:
    /// `client`, the newest ready release of the row the settings name, reads every answer in
    /// the document `core` serves, or they name none.
    fn held(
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
        settings.fetch(&mut read, client, store.interrupt);
        let name = format!("a client that reads {core}");
        let stands = Some(Condition::new(store.kept.client.as_ref(), name, &read));
        let incompatible = matches!(read, Read::Unmet(_)) && store.kept.review.take().is_some();
        if incompatible || store.kept.client != stands {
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
        settings.verdict(core, client, refusals)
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
            cancelled: source.cancelled,
            repo: client.repository,
        };
        let pair = settings.pair(source, core, client);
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
    /// each pass until all hold, then each distinct turn in order.
    async fn live(
        &mut self,
        release: &super::Release,
        s: &Settings,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        flight: Flight,
        mut live: Live,
    ) -> Result<Step, Problem> {
        let tag = flight.pin.core.clone();
        let next = s.turn(live.answered);
        let retry = match live.asked {
            Asked::Answered => return passed(gh, store, flight, &live),
            Asked::Started {
                sent,
                spent,
                request,
            } if next.is_some() => {
                if let Some(id) = request
                    && self.turn.as_ref().is_none_or(|(local, _)| *local != id)
                {
                    let Some(_lock) = store.turn_lock()? else {
                        return Ok(Step::Answering {
                            seconds: now().saturating_sub(sent),
                        });
                    };
                    // No lock and no matching answer means the sender died.
                    // Retry under the original window, just as after a restart.
                    if let Some((_, answer)) =
                        crate::setup::read::<Answered>(&store.answer_path()).map_err(state_error)?
                        && answer.request == id
                    {
                        self.turn = Some((id, Turn::Ended(answer.heard, answer.spent)));
                    }
                }
                Some((sent, spent, request))
            }
            Asked::No | Asked::Started { .. } => None,
        };
        if let (Some((sent, _, Some(request))), Some((check, _))) = (retry, next)
            && let Some((_, turn)) = self.turn.as_mut().filter(|(local, _)| *local == request)
        {
            turn.poll(store.interrupt.halted()).await;
            match turn {
                Turn::Open { deadline, .. } => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    live.asked = Asked::Started {
                        sent,
                        request: Some(request),
                        spent: turn::LIMIT.saturating_sub(left),
                    };
                    store.keep_live(&flight, &live)?;
                    return Ok(Step::Answering {
                        seconds: now().saturating_sub(sent),
                    });
                }
                Turn::Ended(Heard::Answered, _) => {
                    live.note(check, &Read::Met(Heard::Answered.to_string()));
                    live.answered += 1;
                    if s.turn(live.answered).is_some() {
                        live.asked = Asked::No;
                        store.keep_live(&flight, &live)?;
                        self.turn = None;
                        return Ok(Step::Ship("one turn passed, checking the next".into()));
                    }
                    if matches!(flight.stage, Stage::Earlier(_)) {
                        // A drain can end on this pass even if the forge refuses a read.
                        live.asked = Asked::Answered;
                        store.keep_live(&flight, &live)?;
                        self.turn = None;
                    }
                    let step = passed(gh, store, flight, &live)?;
                    self.turn = None;
                    return Ok(step);
                }
                Turn::Ended(heard, spent) => {
                    let why = heard.to_string();
                    let step = if *spent >= turn::LIMIT || matches!(heard, Heard::Refused(_)) {
                        store.fail(Failure::Live(Unmet::one(check, why)))?
                    } else {
                        live.asked = Asked::Started {
                            sent,
                            request: None,
                            spent: *spent,
                        };
                        live.note(check, &Read::Unmet(why.clone()));
                        store.keep_live(&flight, &live)?;
                        Step::Waiting(Unmet::one(check, why))
                    };
                    self.turn = None;
                    return Ok(step);
                }
            }
        }
        let mut looks: Vec<(Check, Read)> = Vec::new();
        let mut wrote = None;
        let mut key = None;
        let state = match self
            .argo(s, gh, store, &flight, &mut live, &mut looks)
            .await
        {
            Ok(()) => {
                if looks.iter().all(|(_, read)| matches!(read, Read::Met(_))) {
                    let Some((after, read)) = store.interrupt.reading(after(s, gh, &live)).await
                    else {
                        return Ok(Step::Stopping);
                    };
                    looks.extend(after);
                    key = read;
                }
                None
            }
            Err(Unheld::Stopped { check, read, step }) => {
                looks.push((check, read));
                wrote = step;
                None
            }
            Err(Unheld::State(problem)) => Some(problem),
        };
        if store.interrupt.stopped() {
            return Ok(Step::Stopping);
        }
        // A silent read pauses either clock. Between attempts a drain leaves the
        // retry to the next loop, without using up the time left for it.
        let halted = next.is_some() && store.interrupt.halted();
        let silent = looks
            .iter()
            .any(|(_, read)| matches!(read, Read::Silent(_)));
        let sent = now();
        let (first, spent) = if let Some((first, mut spent, _)) = retry {
            if !silent && !halted {
                spent += self.watch.take();
                live.asked = Asked::Started {
                    sent: first,
                    spent,
                    request: None,
                };
            }
            (first, spent)
        } else {
            if !silent && (!halted || key.is_none()) {
                live.spent = live.with(self.watch.take());
            }
            (sent, Duration::ZERO)
        };
        let limit = turn::LIMIT.saturating_sub(spent);
        let expired = !halted && limit.is_zero();
        if expired
            && key.is_some()
            && let Some((check, _)) = next
        {
            let name = check.to_string();
            let mut why = format!(
                "the {} minutes for the turn ran out",
                turn::LIMIT.as_secs() / 60
            );
            if let Some(last) = live.checks.iter().find(|c| c.is(&name)) {
                why.push_str(&format!(", last result: {}", last.reason()));
            }
            looks.push((check, Read::Ended(why)));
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
        let late = live.spent >= DEADLINE && retry.is_none();
        if let Some(ended) = ended {
            let ended = unmet.remove(ended);
            unmet.insert(0, ended);
            return store.fail(Failure::Live(Unmet(unmet)));
        }
        if let Some(silent) = silent {
            let (check, saw) = unmet.remove(silent);
            let others = Unmet(unmet);
            return Ok(Step::Unanswered { check, saw, others });
        }
        if !unmet.is_empty() {
            let unmet = Unmet(unmet);
            return if late || expired {
                store.fail(Failure::Live(unmet))
            } else {
                Ok(Step::Waiting(unmet))
            };
        }

        // Every check but the turn holds, and its key was read when there is one. Holding once the
        // minutes ran out is too late, with a turn or without.
        if late {
            let late = match next {
                Some((check, _)) => Unmet::one(check, format!("not sent: {}", ran_out())),
                None => live.late(s),
            };
            return store.fail(Failure::Live(late));
        }
        let Some(((check, turn), key)) = next.zip(key) else {
            return passed(gh, store, flight, &live);
        };
        if halted {
            return Ok(Step::Unasked);
        }
        let Some(lock) = store.turn_lock()? else {
            return Ok(Step::Answering {
                seconds: now().saturating_sub(first),
            });
        };
        let id = getrandom::u64().map_err(|e| Problem::File(format!("no turn id: {e}")))?;
        live.asked = Asked::Started {
            sent: first,
            spent,
            request: Some(id),
        };
        live.note(check, &Read::Unread("sent; no answer yet".to_owned()));
        store.keep_live(&flight, &live)?;
        let path = store.answer_path();
        let deadline = Instant::now() + limit;
        let request = turn::ask(turn.url.clone(), key, turn.text.clone(), sent, limit);
        let handle = tokio::spawn(async move {
            let heard = request.await;
            let ended = Instant::now();
            let answer = Answered {
                request: id,
                heard,
                spent: turn::LIMIT.saturating_sub(deadline.saturating_duration_since(ended)),
            };
            if let Err(error) = crate::setup::write(&path, &answer) {
                tracing::warn!("cm run: deploy: cannot share turn answer: {error}");
            }
            drop(lock);
            (answer.heard, ended)
        });
        self.turn = Some((id, Turn::Open { handle, deadline }));
        Ok(Step::Sent)
    }

    /// Check the pods even while the app is progressing or retrying its operation.
    async fn argo(
        &self,
        s: &Settings,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        flight: &Flight,
        live: &mut Live,
        looks: &mut Vec<(Check, Read)>,
    ) -> Result<(), Unheld> {
        let apps = &s.argo_apps;
        let first = if apps.parent().is_some() {
            Check::Parent
        } else {
            Check::App
        };
        let argo = Argo::new(s).map_err(unread(first, ""))?;
        if let Some(name) = apps.parent() {
            let parent = store
                .interrupt
                .reading(argo.app(name))
                .await
                .ok_or_else(|| wrote(Check::Parent, Step::Stopping))?
                .map_err(unread(Check::Parent, ""))?;
            if !parent
                .synced_at(&live.merge, gh, flight, apps)
                .map_err(unread(Check::Parent, ""))?
            {
                if !live.refreshed
                    && !store.interrupt.stopped()
                    && now().saturating_sub(live.since) >= REFRESH.as_secs()
                    && !live.left(&self.watch).is_zero()
                {
                    live.refreshed = true;
                    store.keep_live(flight, live).map_err(Unheld::State)?;
                    argo.refresh(name)
                        .await
                        .map_err(unread(Check::Parent, "the refresh failed: "))?;
                    return Err(wrote(Check::Parent, Step::Refreshed(name.to_owned())));
                }
                return Err(at(Check::Parent)(parent.saw(name)));
            }
            looks.push((Check::Parent, Read::Met("it holds".into())));
        }

        let name = apps.app();
        let app = store
            .interrupt
            .reading(argo.app(name))
            .await
            .ok_or_else(|| wrote(Check::App, Step::Stopping))?
            .map_err(unread(Check::App, ""))?;
        let synced = if apps.parent().is_some() && app.chart_only() {
            let row = flight.pin.row(store.rows).map_err(Unheld::State)?;
            let pins = flight.pin.pins(row);
            app.synced_on(pins.chart.unwrap_or(pins.core))
        } else {
            app.synced_at(&live.merge, gh, flight, apps)
                .map_err(unread(Check::App, ""))?
        };
        let chart = apps.parent().and(flight.pin.chart_version.as_deref());
        let read = if synced && app.healthy() && app.ran(chart) {
            Read::Met("it holds".into())
        } else {
            Read::Unmet(app.saw(name))
        };
        looks.push((Check::App, read));
        if !s.no_pod {
            let tree = store
                .interrupt
                .reading(argo.tree(name))
                .await
                .ok_or_else(|| wrote(Check::Pods, Step::Stopping))?
                .map_err(unread(Check::Pods, ""))?;
            looks.push((
                Check::Pods,
                tree.pods(name, flight, store.rows).map_err(Unheld::State)?,
            ));
        }
        Ok(())
    }
}

/// One look at each declared check but the turn, in order, for the deploy merged as `merge` with
/// `pins`. When all hold, the key the turn is signed with too: a file that does not read is the
/// turn's own.
async fn after(s: &Settings, gh: &Gh<'_>, live: &Live) -> (Vec<(Check, Read)>, Option<Vec<u8>>) {
    let mut looks = Vec::new();
    let mut answered = live.answered;
    for (check, after) in s.checks() {
        let read = match after {
            After::Http(http) => {
                condition::http(&http.url, &http.header_files, &http.pointer, &http.equals).await
            }
            After::Probe(probe) => probed(gh, &probe.workflow, &live.merge),
            After::Turn(_) if answered > 0 => {
                answered -= 1;
                Read::Met(Heard::Answered.to_string())
            }
            After::Turn(_) => continue,
        };
        looks.push((check, read));
    }
    let holds = looks.iter().all(|(_, read)| matches!(read, Read::Met(_)));
    let key = match s.turn(live.answered) {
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

/// A pin we found on main must still be there after the last check.
fn passed(
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    flight: Flight,
    live: &Live,
) -> Result<Step, Problem> {
    if matches!(flight.stage, Stage::Earlier(_)) {
        let main = gh.main()?;
        if !flight.pinned_at(gh, &main)? {
            return store.fail(Failure::PinsMoved { main });
        }
    }
    let merge = &live.merge;
    store.end(false, None, |row, pin| {
        let repo = &row.repository;
        let tag = pin.tag();
        match (&pin.back, pin.raise, &pin.chart_version) {
            (Some(back), _, _) => {
                let put = back.put(&pin.restores(), merge);
                back.told(repo, pin, &format!("{put}: its live check passed."))
            }
            (_, Some(client), _) => {
                format!("{repo}: raised the oldest client {tag} accepts to {client}, at {merge}")
            }
            (_, _, Some(chart)) => format!(
                "{repo}: deployed {tag} (chart {chart}, {}) at {merge}",
                pin.digest
            ),
            _ => format!("{repo}: deployed {tag} ({}) at {merge}", pin.digest),
        }
    })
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
        for (status, headers, silent) in [
            (200, "", true),
            (403, "", false),
            (403, "x-ratelimit-remaining: 0\r\n", true),
            (403, "retry-after: 60\r\n", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let argo = Argo {
                http: reqwest::Client::new(),
                base: format!("http://{}", listener.local_addr().unwrap()),
            };
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let head = format!("HTTP/1.1 {status} X\r\n{headers}content-length: 100\r\n\r\n{{");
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
            pinned(&templates, &old, Some((&new, &[]))),
            read("0.122.0", "1.4.0", "sha256:01")
        );
        assert_eq!(
            pinned(&templates, &new, Some((&old, &[]))),
            read("0.123.0", "1.4.1", "sha256:02")
        );
        // Read against nothing, or a file that leaves both, it reads two ways: no release.
        assert_eq!(pinned(&templates, &old, None), None);
        assert_eq!(pinned(&templates, &old, Some((&old, &[]))), None);
        let known = ["image: sha256:01".to_owned()];
        assert_eq!(
            pinned(&templates, &old, Some((&old, &known))),
            read("0.122.0", "1.4.0", "sha256:01")
        );
        // A pin both releases share, the one line it matches, still reads.
        let same = file("0.123.0", "1.4.0", "sha256:02");
        assert_eq!(
            pinned(&templates, &same, Some((&old, &[]))),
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
            kept.live().map(|e| e.tag.clone())
        };
        assert_eq!(live(vec![]), None);
        assert_eq!(live(vec![ended("v0.1.0", true)]), None);
        let both = vec![ended("v0.1.0", false), ended("v0.2.0", true)];
        assert_eq!(live(both).as_deref(), Some("v0.1.0"));
    }

    fn deploying(step: &Step, version: &str) -> stuck::Row {
        let release = Report {
            failed: vec![],
            waits: None,
            stood: Stood::Idle(None),
            version: None,
        };
        stuck::Row {
            deploy: Some(Report {
                stood: step.stood(),
                version: Some(version.to_owned()),
                ..release.clone()
            }),
            release,
            ended: None,
        }
    }

    #[test]
    fn a_deploy_hold_counts_from_the_first_release_and_is_told_once() {
        let held = |version: &str| Step::Held {
            tag: format!("v{version}"),
            hold: Hold::Client(format!("cannot read v{version}")),
        };
        let due = 2 * 60 * 60;
        // The third release may first be seen on the pass that reports the stall.
        for third in [due - 1, due] {
            let mut releases = stuck::Releases::default();
            for (now, version) in [
                (0, "1.0.0"),
                (1800, "1.1.0"),
                (third, "1.2.0"),
                (due, "1.2.0"),
            ] {
                let step = held(version);
                let stands = releases
                    .observe("app", deploying(&step, version), now)
                    .unwrap();
                assert_eq!(stands.what, step.to_string());
                assert_eq!(stands.since, Some(0));
                assert_eq!(stands.needs_somebody, now == due);
            }
            let told = json!([{
                "release": "app", "part": "deploy", "state": "stalled",
                "version": "1.2.0", "what": held("1.2.0").to_string(), "since": 0
            }]);
            assert_eq!(json!(releases.stuck), told);
            let mut restarted: stuck::Releases = serde_json::from_value(json!(releases)).unwrap();
            restarted.observe("app", deploying(&held("1.3.0"), "1.3.0"), due + 60);
            assert_eq!(json!(restarted.stuck), told);
        }
    }

    #[test]
    fn only_a_continuous_deploy_hold_keeps_its_clock_across_versions() {
        let mut releases = stuck::Releases::default();
        let mut since = |now, step, version| {
            releases
                .observe("app", deploying(&step, version), now)
                .and_then(|s| s.since)
        };
        let held = |hold| Step::Held {
            tag: "v1.0.0".into(),
            hold,
        };
        assert_eq!(
            since(10, held(Hold::Client("old".into())), "1.0.0"),
            Some(10)
        );
        assert_eq!(
            since(20, held(Hold::Config("missing".into())), "1.0.0"),
            Some(20)
        );
        let pin = || Step::Held {
            tag: "v1.1.0".into(),
            hold: Hold::Pin("moved".into()),
        };
        assert_eq!(since(30, pin(), "1.1.0"), Some(20));
        assert_eq!(since(40, Step::Unasked, "1.1.0"), None);
        assert_eq!(since(50, pin(), "1.1.0"), Some(50));
        assert_eq!(since(60, Step::Sent, "1.1.0"), Some(60));
        assert_eq!(since(70, Step::Sent, "1.2.0"), Some(70));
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
            path: None,
            head_branch: None,
        };
        let ship = run("deploy example-abc ship def", "queued");
        assert_eq!(titled(&ship), Some(("example-abc", "ship", "def")));
        assert_eq!(titled(&run("deploy example-abc ship", "queued")), None);
    }
}
