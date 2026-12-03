#![allow(deprecated)]
use std::collections::{BTreeMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

use crate::journal;
use crate::markdown::{code_spans, first_difference, named_path};
use crate::outcome::{Outcome, Violation};
use crate::render;
use crate::state::{CampaignState, Phase, Track, UnitState};
use crate::store::{
    self, JOURNAL, UNIT_STATE, find_root, is_name, is_subcampaign_name, relative, state_path,
};
use crate::templates::{self, Banner, MAC_LANE_FILE, QUEUE_FILE, ROOT_FILES};

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn packet_files(step: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(step) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name == "kickoff.md"
                            || (name.ends_with(".md")
                                && (name.starts_with("step-") || name.starts_with("resume")))
                    })
        })
        .collect();
    files.sort();
    files
}

pub fn packet_paths(
    root: &Path,
    files: &[PathBuf],
    home: Option<&Path>,
) -> (usize, Vec<Violation>) {
    let repo = root.ancestors().find(|dir| dir.join(".git").exists());
    let mut checked = 0;
    let mut out = Vec::new();
    for file in files {
        let Ok(text) = fs::read_to_string(file) else {
            out.push(Violation::new(
                relative(root, file),
                "packet-unreadable",
                "cannot read this packet file",
            ));
            continue;
        };
        let base = file.parent().unwrap_or(root);
        for (line, span) in code_spans(&text) {
            let Some(candidates) = packet_targets(span, home, repo, root, base) else {
                continue;
            };
            checked += 1;
            if !candidates.iter().any(|path| path.exists()) {
                out.push(
                    Violation::new(
                        relative(root, file),
                        "packet-path",
                        format!("`{span}` does not exist"),
                    )
                    .at(line),
                );
            }
        }
    }
    (checked, out)
}

fn has_extension(span: &str) -> bool {
    span.rsplit('/')
        .next()
        .and_then(|leaf| leaf.rsplit_once('.'))
        .is_some_and(|(_, ext)| !ext.is_empty() && ext.bytes().any(|b| b.is_ascii_alphabetic()))
}

/// `01-a/u/S1` or `00-release/cm/0.5.0` names a unit or step, not a file; `01-a/u/S1.md` does.
fn is_target_id(span: &str) -> bool {
    !has_extension(span) && store::parse_target(span, false).is_ok()
}

/// A route such as `/v1/sessions/abc` names no file: no extension, and its first directory is
/// not on this machine. `/var/lib/x` and `/definitely/not/here.md` are still checked.
fn is_route(path: &Path, span: &str) -> bool {
    !has_extension(span)
        && path
            .components()
            .nth(1)
            .is_some_and(|first| !Path::new("/").join(first).is_dir())
}

fn packet_targets(
    span: &str,
    home: Option<&Path>,
    repo: Option<&Path>,
    campaign: &Path,
    base: &Path,
) -> Option<Vec<PathBuf>> {
    if let Some(path) = named_path(span, home) {
        if span.starts_with('/') && is_route(&path, span) {
            return None;
        }
        let mut targets = vec![path.clone()];
        if let Some(repo) = repo.filter(|_| span.starts_with('/'))
            && let Some(name) = repo.file_name()
        {
            let parts: Vec<_> = path.components().collect();
            if let Some(at) = parts.iter().rposition(|part| part.as_os_str() == name) {
                targets.push(
                    parts[at + 1..]
                        .iter()
                        .fold(repo.to_path_buf(), |acc, part| acc.join(part)),
                );
            }
        }
        return Some(targets);
    }
    if span.starts_with("./") || span.starts_with("../") {
        let path = named_path(&format!("/{span}"), None)?;
        let rel = path.strip_prefix("/").ok()?;
        return Some(vec![store::absolute(&base.join(rel))]);
    }
    if span.contains("://") || is_target_id(span) {
        return None;
    }
    let rooted = named_path(&format!("/{span}"), None)?;
    let rel = rooted.strip_prefix("/").ok()?;
    let first = rel.components().next()?.as_os_str().to_str()?;
    if first.starts_with('.') {
        return None;
    }
    let targets: Vec<PathBuf> = repo
        .into_iter()
        .chain([campaign])
        .filter(|dir| dir.join(first).is_dir())
        .map(|dir| dir.join(rel))
        .collect();
    (!targets.is_empty()).then_some(targets)
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    scan_subdirs(dir, |_| true, &mut |_| {})
}

fn scan_subdirs(
    dir: &Path,
    accepts: impl Fn(&Path) -> bool,
    unreadable: &mut impl FnMut(&Path),
) -> Vec<PathBuf> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            unreadable(dir);
            return Vec::new();
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(_) => {
                unreadable(dir);
                continue;
            }
        };
        if accepts(&path) {
            match path.metadata() {
                Ok(metadata) if metadata.is_dir() => dirs.push(path),
                Ok(_) => {}
                Err(_) => unreadable(&path),
            }
        }
    }
    dirs.sort();
    dirs
}

fn name_of(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
}

pub fn unit_dirs(root: &Path) -> Vec<PathBuf> {
    observed_unit_dirs(root, &mut |_| {})
}

pub(crate) fn observed_unit_dirs(root: &Path, unreadable: &mut impl FnMut(&Path)) -> Vec<PathBuf> {
    let mut units = Vec::new();
    for area in scan_subdirs(root, |path| is_subcampaign_name(name_of(path)), unreadable) {
        for dir in scan_subdirs(&area, |path| is_name(name_of(path)), unreadable) {
            let state = state_path(&dir);
            match state.metadata() {
                Ok(metadata) if metadata.is_file() => units.push(dir),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => unreadable(&state),
            }
        }
    }
    units
}

/// A unit folder holding STATE.md but no `.cm/state.json` lost its state; lint never counts it as
/// a smaller campaign.
pub fn orphan_units(root: &Path) -> Vec<Violation> {
    subdirs(root)
        .into_iter()
        .filter(|dir| is_subcampaign_name(name_of(dir)))
        .flat_map(|dir| subdirs(&dir))
        .filter(|dir| dir.join(UNIT_STATE).is_file() && !state_path(dir).is_file())
        .map(|dir| {
            Violation::new(
                relative(root, &state_path(&dir)),
                "unit-state-json-missing",
                format!(
                    "{} holds STATE.md but no .cm/state.json; restore it from git (`git checkout HEAD -- {}`)",
                    relative(root, &dir),
                    relative(root, &state_path(&dir))
                ),
            )
        })
        .collect()
}

/// Unit and step folders git ignores never reach the campaign's repository.
pub fn ignored(root: &Path, units: &[PathBuf]) -> Vec<Violation> {
    let dirs: Vec<String> = units
        .iter()
        .flat_map(|unit| std::iter::once(unit.clone()).chain(subdirs(unit)))
        .filter(|dir| name_of(dir) != store::CM_DIR)
        .map(|dir| format!("{}/", relative(root, &dir)))
        .collect();
    if dirs.is_empty() {
        return Vec::new();
    }
    let unknown = |why: String| {
        vec![Violation::new(
            ".",
            "git-ignored-unknown",
            format!(
                "cannot tell which unit or step folders git ignores: {why}; the campaign belongs in a git repository"
            ),
        )]
    };
    let output = match Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "--no-index", "--"])
        .args(&dirs)
        .output()
    {
        Ok(output) => output,
        Err(error) => return unknown(format!("git did not run ({error})")),
    };
    match output.status.code() {
        Some(0 | 1) => {}
        Some(code) => return unknown(format!("`git check-ignore` exited {code}")),
        None => return unknown("`git check-ignore` was killed".to_owned()),
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|path| {
            Violation::new(
                path.trim_end_matches('/'),
                "git-ignored",
                "git ignores this folder, so its files never reach the campaign's repository; narrow the .gitignore pattern",
            )
        })
        .collect()
}

pub fn unit_state_file(root: &Path, dir: &Path, unit: &UnitState) -> Vec<Violation> {
    let path = dir.join(UNIT_STATE);
    let rendered = render::unit(unit);
    match fs::read_to_string(&path) {
        Err(_) => vec![Violation::new(
            relative(root, &path),
            "unit-state-missing",
            format!("STATE.md is gone; re-render it with `cm init {}`", unit.unit),
        )],
        Ok(text) if text == rendered => Vec::new(),
        Ok(text) => vec![
            Violation::new(
                relative(root, &path),
                "unit-state-hand-edit",
                format!(
                    "STATE.md differs from the render of .cm/state.json; reset it with `rm {} && cm init {}`, then change state with `cm advance`",
                    relative(root, &path),
                    unit.unit
                ),
            )
            .at(first_difference(&text, &rendered)),
        ],
    }
}

type JournalMentions = BTreeMap<String, BTreeMap<usize, jiff::Timestamp>>;

struct Seen<'a> {
    home: Option<&'a Path>,
    sealed: bool,
    packets: usize,
    warnings: Vec<String>,
    now: jiff::Timestamp,
    units: crate::plan::Units,
    mentions: JournalMentions,
}

fn journal_mentions(root: &Path) -> JournalMentions {
    let mut mentions = JournalMentions::new();
    let text = fs::read_to_string(root.join(JOURNAL)).unwrap_or_default();
    for line in text.lines() {
        let Some((at, title)) = line
            .strip_prefix("## ")
            .and_then(|line| line.split_once(" — "))
        else {
            continue;
        };
        let Some(at) = crate::plan::instant(at) else {
            continue;
        };
        for word in title.split(|c: char| !(c.is_ascii_alphanumeric() || "/._-".contains(c))) {
            let target = word.trim_end_matches('.');
            if store::parse_target(target, true).is_err() {
                continue;
            }
            mentions
                .entry(target.to_owned())
                .or_default()
                .entry(word.len() - target.len())
                .and_modify(|last| *last = (*last).max(at))
                .or_insert(at);
        }
    }
    for counts in mentions.values_mut() {
        let mut latest = jiff::Timestamp::MIN;
        for at in counts.values_mut().rev() {
            latest = latest.max(*at);
            *at = latest;
        }
    }
    mentions
}

fn latest_mention(mentions: &JournalMentions, target: &str) -> Option<jiff::Timestamp> {
    let trimmed = target.trim_end_matches('.');
    let count = target.len() - trimmed.len();
    mentions
        .get(trimmed)?
        .range(count..)
        .next()
        .map(|(_, at)| *at)
}

fn top_level_parts(parts: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut start = 0;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    let mut code_ticks = 0;
    let mut chars = parts.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if ch == '`' {
            let mut ticks = 1;
            while chars.next_if(|(_, next)| *next == '`').is_some() {
                ticks += 1;
            }
            if code_ticks == 0 {
                // Like code_spans, only a matched run opens a backtick span.
                if parts[at + ticks..]
                    .split(|ch| ch != '`')
                    .any(|run| run.len() == ticks)
                {
                    code_ticks = ticks;
                }
            } else if code_ticks == ticks {
                code_ticks = 0;
            }
            continue;
        }
        if code_ticks != 0 {
            continue;
        }
        match ch {
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            ',' if parentheses == 0 && brackets == 0 => {
                names.push(&parts[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    if parentheses > 0 || brackets > 0 {
        return parts.split(',').collect();
    }
    names.push(&parts[start..]);
    names
}

pub(crate) fn undeclared_parts(
    root: &Path,
    target: &str,
    step: &crate::state::Step,
) -> Result<Vec<Violation>> {
    let path = root.join(target).join("kickoff.md");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut named = std::collections::BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(parts) = line
            .strip_prefix("Parts:")
            .or_else(|| line.strip_prefix("Slices:"))
        {
            named.extend(
                top_level_parts(parts)
                    .into_iter()
                    .map(str::trim)
                    .filter(|name| !name.is_empty()),
            );
        }
    }
    Ok(if step.parts.len() < named.len() {
        vec![Violation::new(
            target,
            "parts-undeclared",
            format!(
                "kickoff names {} parts, but {} are declared; use --part or launch --no-parts REASON",
                named.len(),
                step.parts.len()
            ),
        )]
    } else {
        Vec::new()
    })
}

fn lint_holds(root: &Path, unit: &UnitState, seen: &mut Seen, out: &mut Vec<Violation>) {
    for (name, step) in &unit.steps {
        let target = format!("{}/{name}", unit.unit);
        if crate::state::Release::of_target(&target).is_some()
            && step.artifacts.is_empty()
            && matches!(step.track.state, Phase::Drafted | Phase::Launched)
        {
            seen.warnings.push(format!("release-artifacts-undeclared: {target} declares no artifacts; cm amend {target} --artifact <spec>"));
        }
        if let Some(reason) = crate::plan::stale_block(step, seen.now) {
            let mentioned = latest_mention(&seen.mentions, &target)
                .zip(crate::plan::instant(&step.track.since))
                .is_some_and(|(at, since)| at > since);
            if !mentioned {
                seen.warnings.push(format!("block-stale: {target} has been blocked:{reason} for more than 24 h with no later journal title naming it"));
            }
        }
        if !step.track.state.is_final()
            && let Ok(kickoff) = fs::read_to_string(root.join(&target).join("kickoff.md"))
        {
            out.extend(crate::plan::weight_violation(&target, &kickoff));
        }
        match undeclared_parts(root, &target, step) {
            Ok(found) => seen.warnings.extend(
                found
                    .iter()
                    .map(|v| format!("parts-undeclared: {target}: {}", v.message)),
            ),
            Err(error) => out.push(Violation::new(
                &target,
                "packet-unreadable",
                error.to_string(),
            )),
        }
        if crate::plan::pin_warning_applies(step) {
            for gate in crate::plan::gates(root, &seen.units, step)
                .into_iter()
                .filter(crate::plan::Gate::pin_unmet)
            {
                seen.warnings.push(format!(
                    "pin-unmet: {target}: {}; recheck with `cm next {target}`",
                    gate.describe()
                ));
            }
        }
        for pin in &step.pins {
            if let Err(error) = pin.file.check(root) {
                out.push(Violation::new(
                    &target,
                    "evidence-file",
                    format!("its pinned evidence {} no longer holds: {error}", pin.file),
                ));
            }
        }
        for pin in crate::plan::stale_evidence(&seen.units, step) {
            out.push(Violation::new(
                &target,
                "evidence-stale",
                format!(
                    "{} was pinned to {}{} and is stale: {}; write fresh evidence pinned to the new head",
                    pin.file,
                    pin.candidate,
                    pin.harness
                        .as_ref()
                        .map(|harness| format!(" under {harness}"))
                        .unwrap_or_default(),
                    pin.stale.as_deref().unwrap_or_default()
                ),
            ));
        }
        for watch in &step.watches {
            if watch.withdrawn.is_none()
                && let Some(resolved) = &watch.resolved
                && let Err(error) = resolved.evidence.check(root)
            {
                out.push(Violation::new(
                    &target,
                    "evidence-file",
                    format!(
                        "watch {} was resolved by {}, which no longer holds: {error}; it holds the step again until resolved anew",
                        watch.id, resolved.evidence
                    ),
                ));
            }
        }
        for watch in step.unresolved_watches(root) {
            match watch.status(seen.now, root) {
                crate::state::WatchStatus::Expired => seen.warnings.push(format!(
                    "{target}#{}: expired: unresolved ({}, deadline {}); it holds the step below deployed",
                    watch.id, watch.signal, watch.deadline
                )),
                crate::state::WatchStatus::Open
                | crate::state::WatchStatus::Resolved
                | crate::state::WatchStatus::Withdrawn => {}
            }
        }
        for waived in &step.waived {
            let named = step
                .known_red
                .iter()
                .chain(
                    seen.units
                        .values()
                        .flat_map(|unit| unit.steps.values())
                        .flat_map(|step| &step.known_red)
                        .filter(|exception| exception.standing && exception.campaign),
                )
                .any(|exception| {
                    (crate::state::same_commit(&exception.commit, &waived.commit)
                        || (exception.standing && crate::holds::is_open(&seen.units, exception)))
                        && exception.check == waived.check
                });
            if !named {
                seen.warnings.push(format!(
                    "{target}: --override {} waived red check `{}` at {} with no known-red exception; record one with `cm known-red`",
                    waived.file, waived.check, waived.commit
                ));
            }
        }
    }
}

fn lint_unit(root: &Path, dir: &Path, seen: &mut Seen) -> Vec<Violation> {
    let (home, sealed) = (seen.home, seen.sealed);
    let state_rel = relative(root, &state_path(dir));
    let unit = match store::load_unit(dir) {
        Ok(unit) => unit,
        Err(error) => {
            return vec![Violation::new(
                state_rel,
                "state-parse",
                format!("{error:#}"),
            )];
        }
    };
    let mut out = Vec::new();
    let expected = relative(root, dir);
    if unit.unit != expected {
        out.push(Violation::new(
            state_rel,
            "unit-name",
            format!(
                "the state names unit `{}` but lives in `{expected}`",
                unit.unit
            ),
        ));
    }
    out.extend(unit_state_file(root, dir, &unit));
    lint_holds(root, &unit, seen, &mut out);
    let tracks = std::iter::once((expected.clone(), &unit.track)).chain(
        unit.steps.iter().flat_map(|(name, step)| {
            let target = format!("{expected}/{name}");
            std::iter::once((target.clone(), &step.track)).chain(
                step.parts
                    .iter()
                    .map(move |(part, track)| (format!("{target}#{part}"), track)),
            )
        }),
    );
    for (target, track) in tracks {
        if let Some(file) = &track.evidence.file
            && let Err(error) = file.check(root)
        {
            out.push(Violation::new(
                target,
                "evidence-file",
                format!("its recorded evidence {file} no longer holds: {error}"),
            ));
        }
    }
    for step_dir in subdirs(dir) {
        let name = name_of(&step_dir);
        let files = packet_files(&step_dir);
        if files.is_empty() {
            continue;
        }
        let live = match unit.steps.get(name) {
            _ if sealed => false,
            None => true,
            Some(step) => matches!(step.track.resting(), Phase::Drafted | Phase::Launched),
        };
        if live {
            seen.packets += 1;
            out.extend(packet_paths(root, &files, home).1);
        }
    }
    for (name, step) in &unit.steps {
        if *step.track.resting() == Phase::Launched && packet_files(&dir.join(name)).is_empty() {
            out.push(Violation::new(
                relative(root, &dir.join(name)),
                "packet-missing",
                format!("step `{name}` is launched but its folder holds no kickoff.md, step-*.md or resume*.md"),
            ));
        }
    }
    out
}

pub fn tracked_runtime(root: &Path) -> Vec<Violation> {
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--", ".cm/JOURNAL.md", ".cm/lock"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|path| {
            Violation::new(
                path,
                "cm-tracked",
                format!(
                    "cm keeps no journal copy and `.cm/lock` is a runtime lock; untrack it with `git rm --cached {path}`"
                ),
            )
        })
        .collect()
}

fn ledger_size(root: &Path) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--deduplicate", "--", "."])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            #[cfg(unix)]
            let path = Path::new(std::ffi::OsStr::from_bytes(name));
            #[cfg(not(unix))]
            let name = String::from_utf8_lossy(name);
            #[cfg(not(unix))]
            let path = Path::new(name.as_ref());
            if path.file_name().is_some_and(|leaf| leaf == JOURNAL)
                || path
                    .components()
                    .any(|part| part.as_os_str() == store::CM_DIR)
            {
                return None;
            }
            let metadata = fs::symlink_metadata(root.join(path)).ok()?;
            (metadata.is_file() && metadata.len() > (1 << 20)).then(|| {
                format!(
                    "ledger-size: {} exceeds 1 MiB; keep large evidence files outside the campaign",
                    path.display()
                )
            })
        })
        .collect()
}

pub fn root_files(root: &Path, state: Option<&CampaignState>) -> Vec<Violation> {
    let mut out = tracked_runtime(root);
    let closed = state.is_some_and(|state| state.closed.is_some());
    let banner = match Banner::of(root, closed) {
        Ok(banner) => banner,
        Err(error) => {
            out.push(Violation::new(
                QUEUE_FILE,
                "queue-unreadable",
                format!("{error}; restore readable OWNER-QUEUE.md before continuing"),
            ));
            Banner::Withheld
        }
    };
    for (name, _) in ROOT_FILES {
        if name == JOURNAL {
            continue;
        }
        match fs::read_to_string(root.join(name)) {
            Ok(text) => out.extend(templates::conform(name, &text, banner)),
            Err(_) => out.push(Violation::new(
                name,
                "missing-file",
                "run `cm init` to write it",
            )),
        }
    }
    if closed {
        out.extend(unsealed(root));
    }
    match state {
        Some(state) => out.extend(journal::check(root, state)),
        None => {
            if let Ok(text) = fs::read_to_string(root.join(JOURNAL)) {
                out.extend(templates::journal_title(&text));
            }
        }
    }
    out
}

fn open_track(out: &mut Vec<Violation>, target: &str, track: &Track) {
    if !matches!(
        track.state,
        Phase::Done | Phase::Superseded | Phase::Blocked(_)
    ) {
        out.push(Violation::new(
            target,
            "closed-track",
            format!(
                "{target} is {}; a closed campaign holds only done or blocked tracks: `cm advance {target} done` or `blocked:<reason>`",
                track.state
            ),
        ));
    }
}

pub fn unsealed(root: &Path) -> Vec<Violation> {
    unsealed_with_ideas(root, "closed-ideas", &mut String::new())
}

pub(crate) fn unsealed_with_ideas(
    root: &Path,
    idea_rule: &'static str,
    body: &mut String,
) -> Vec<Violation> {
    let mut out = Vec::new();
    body.push_str(&crate::idea::accounting(root, idea_rule, &mut out));
    match templates::queue_open_in(root) {
        Ok(true) => out.push(Violation::new(
            QUEUE_FILE,
            "closed-queue",
            "OWNER-QUEUE.md has an open item; answer it or move it to the successor before the campaign closes",
        )),
        Ok(false) => {}
        Err(error) => out.push(Violation::new(
            QUEUE_FILE,
            "queue-unreadable",
            format!("{error}; restore readable OWNER-QUEUE.md before continuing"),
        )),
    }
    let mac_violations = crate::ledger::lint_mac_lane(root);
    let invalid_mac_lane = !mac_violations.is_empty();
    out.extend(mac_violations);
    match crate::ledger::mac_lane_open(root) {
        Ok(items) => {
            for item in items {
                out.push(
                    Violation::new(
                        MAC_LANE_FILE,
                        "closed-mac-lane",
                        format!(
                            "item #{} ({}) is {}; close it with `cm mac-lane done {} --receipt <receipt>`, or copy it to the successor and stamp `**WITHDRAWN <date>: carried to <successor>**` after its number (replacing any leading status and preserving the title), keeping its number in place",
                            item.number, item.title, item.state.name(), item.number,
                        ),
                    )
                    .at(item.line),
                );
            }
        }
        Err(error) if !invalid_mac_lane => out.push(Violation::new(
            MAC_LANE_FILE,
            "mac-lane-unreadable",
            format!("{error:#}; restore readable MAC-LANE.md before continuing"),
        )),
        Err(_) => {}
    }
    for dir in unit_dirs(root) {
        let Ok(unit) = store::load_unit(&dir) else {
            continue;
        };
        let target = relative(root, &dir);
        open_track(&mut out, &target, &unit.track);
        for (name, step) in &unit.steps {
            open_track(&mut out, &format!("{target}/{name}"), &step.track);
        }
    }
    out
}

pub fn lint(start: &Path) -> Result<Outcome> {
    lint_at(start, jiff::Timestamp::now())
}

pub fn lint_at(start: &Path, now: jiff::Timestamp) -> Result<Outcome> {
    let Some(root) = find_root(start) else {
        return Ok(Outcome::refused(vec![Violation::new(
            store::absolute(start).to_string_lossy(),
            "no-campaign",
            "no .cm/state.json at or above this folder; run `cm init`",
        )]));
    };
    let home = home();
    let mut violations = Vec::new();
    let state = match store::load_campaign(&root) {
        Ok(state) => Some(state),
        Err(error) => {
            violations.push(Violation::new(
                relative(&root, &state_path(&root)),
                "state-parse",
                format!("{error:#}"),
            ));
            None
        }
    };
    violations.extend(root_files(&root, state.as_ref()));
    let units = unit_dirs(&root);
    violations.extend(crate::ledger::lint_feedback(&root));
    let key = |violation: &Violation| {
        (
            violation.path.clone(),
            violation.line,
            violation.rule,
            violation.message.clone(),
        )
    };
    let mut reported: HashSet<_> = violations.iter().map(key).collect();
    for violation in crate::idea::lint(&root) {
        // Sealed accounting may already have reported the same malformed idea.
        if reported.insert(key(&violation)) {
            violations.push(violation);
        }
    }
    if !state.as_ref().is_some_and(|state| state.closed.is_some()) {
        violations.extend(crate::ledger::lint_mac_lane(&root));
    }
    violations.extend(crate::review::lint_reviews(&root));
    violations.extend(crate::attempt::Drivers::read(&root).err());
    violations.extend(orphan_units(&root));
    violations.extend(ignored(&root, &units));
    let mut seen = Seen {
        home: home.as_deref(),
        sealed: state.as_ref().is_some_and(|state| state.closed.is_some()),
        packets: 0,
        warnings: ledger_size(&root),
        now,
        units: crate::plan::load_units(&root).unwrap_or_default(),
        mentions: journal_mentions(&root),
    };
    for dir in &units {
        violations.extend(lint_unit(&root, dir, &mut seen));
    }
    violations.extend(crate::ledger::lint_owner_queue_items(&root, &seen.units));
    for item in crate::plan::stale_bases(&root, &seen.units) {
        seen.warnings.push(crate::plan::stale_base_line(&item));
    }
    for wait in crate::plan::review_waits(&seen.units, now, None, None) {
        seen.warnings.push(format!(
            "reviewer-blocked: {}",
            crate::plan::review_wait_line(&wait)
        ));
    }
    let packets = seen.packets;
    let mut outcome = Outcome::refused(violations);
    outcome.field("root", root.to_string_lossy().into_owned());
    outcome.field("units", units.len());
    outcome.field("packets", packets);
    for warning in &seen.warnings {
        outcome.line(format!("warning: {warning}"));
    }
    outcome.field("warnings", seen.warnings);
    let summary = if outcome.ok() {
        format!(
            "clean: {} ({} unit(s), {} live packet(s))",
            root.display(),
            units.len(),
            packets
        )
    } else {
        format!("{} violation(s)", outcome.violations.len())
    };
    outcome.line(summary);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_period_mentions_use_the_latest_timestamp_at_or_above_the_query_count() {
        let temp = tempfile::tempdir().unwrap();
        let long = format!("01-a/u/S1{}", ".".repeat(32_000));
        let mut journal = String::new();
        for (at, target) in [
            ("2026-10-18T08:00Z", "01-a/u/S1."),
            ("2026-10-18T09:00Z", "01-a/u/S1"),
            ("2026-10-18T07:00Z", long.as_str()),
            ("2026-10-18T06:00Z", long.as_str()),
        ] {
            let title = format!("checked {target}");
            journal::validate(&title, None).unwrap();
            journal.push_str(&journal::entry(at, &title, None));
        }
        fs::write(temp.path().join(JOURNAL), journal).unwrap();
        let mentions = journal_mentions(temp.path());
        for (target, expected) in [
            ("01-a/u/S1", Some("2026-10-18T09:00Z")),
            ("01-a/u/S1.", Some("2026-10-18T08:00Z")),
            ("01-a/u/S1..", Some("2026-10-18T07:00Z")),
            (long.as_str(), Some("2026-10-18T07:00Z")),
            (format!("{long}.").as_str(), None),
            ("01-a/u/S1.other", None),
        ] {
            assert_eq!(
                latest_mention(&mentions, target),
                expected.and_then(crate::plan::instant)
            );
        }
    }

    #[test]
    fn packet_paths_resolve_against_the_repository() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("trail");
        let root = repo.join("store/epochs/e");
        let step = root.join("01-a/u/S1");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&step).unwrap();
        fs::write(step.join("brief.md"), "x").unwrap();
        let packet = step.join("kickoff.md");
        let check = |span: &str| {
            fs::write(&packet, format!("see `{span}`\n")).unwrap();
            let (checked, missing) = packet_paths(&root, std::slice::from_ref(&packet), None);
            assert_eq!(checked, 1, "{span}");
            missing.is_empty()
        };
        assert!(check("store/epochs/e/01-a/u/S1/brief.md"));
        assert!(!check("store/epochs/e/01-a/u/S1/NOPE.md"));
        assert!(check(
            "/home/other/code/trail/store/epochs/e/01-a/u/S1/brief.md:3"
        ));
        assert!(check(&step.join("brief.md").to_string_lossy()));
        assert!(!check("/home/other/code/trail/store/epochs/e/NOPE.md"));
        assert!(!check("/home/other/elsewhere/x.md"));
        assert!(check("../S1/brief.md"));
        assert!(check("./brief.md:4"));
        assert!(!check("../S1/NOPE.md"));
        assert!(check("01-a/u/S1/brief.md"));
        assert!(!check("01-a/u/NOPE.md"));
        fs::write(&packet, "`other/x.rs` `.git/x` `crate::a/b`\n").unwrap();
        assert_eq!(
            packet_paths(&root, std::slice::from_ref(&packet), None).0,
            0
        );
    }
}
