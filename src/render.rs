use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Result;

use jiff::Timestamp;

use crate::outcome::Outcome;
use crate::plan::{self, Next, Units};
use crate::state::{
    Lane, Phase, Release, Step, Track, UnitState, Version, Watch, WatchStatus, Work,
};
use crate::store;
use crate::sync::CARD;

// The clock reaches CARD.md only through threshold comparisons like this one.
const WITHDRAWN_WATCH_SHOWN: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);

fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn since(track: &Track) -> &str {
    if track.state == Phase::Merged {
        track.evidence.merged_at.as_deref().unwrap_or(&track.since)
    } else {
        &track.since
    }
}

pub fn unit(state: &UnitState) -> String {
    let mut out = format!(
        "# {} state\n\nRendered by cm from `.cm/state.json`. Change it with `cm launch` and `cm advance`; `cm lint` fails on a hand edit.\n\n",
        state.unit
    );
    out.push_str("| Unit | State | Since | Evidence |\n|---|---|---|---|\n");
    out.push_str(&format!(
        "| {} | {} | {} | {} |\n\n",
        cell(&state.unit),
        cell(&state.track.state.to_string()),
        since(&state.track),
        cell(&state.track.evidence.summary()),
    ));
    out.push_str("## Alive\n\n");
    if state.steps.is_empty() {
        out.push_str("No step has launched.\n\n");
    } else {
        out.push_str("| Step | State | Since | Launches | Worktree | Evidence |\n|---|---|---|---|---|---|\n");
        for (name, step) in &state.steps {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                cell(name),
                cell(&step.track.state.to_string()),
                since(&step.track),
                step.launches,
                if step.worktree.is_empty() {
                    "—".to_owned()
                } else {
                    format!("`{}`", cell(&step.worktree))
                },
                cell(&step.track.evidence.summary()),
            ));
        }
        out.push('\n');
    }
    if state
        .steps
        .values()
        .any(|step| step.lane.is_some() || !step.after.is_empty())
    {
        out.push_str("## Order\n\n| Step | Lane | After |\n|---|---|---|\n");
        for (name, step) in &state.steps {
            let after: Vec<String> = step.after.iter().map(ToString::to_string).collect();
            out.push_str(&format!(
                "| {} | {} | {} |\n",
                cell(name),
                match (step.lane, step.work) {
                    (None, Work::Code) => "—".to_owned(),
                    (None, Work::Study) => "study".to_owned(),
                    (None, Work::Rollout) => "rollout".to_owned(),
                    (Some(lane), Work::Code) => lane.name().to_owned(),
                    (Some(lane), Work::Study) => format!("{lane}, study"),
                    (Some(lane), Work::Rollout) => format!("{lane}, rollout"),
                },
                if after.is_empty() {
                    "—".to_owned()
                } else {
                    cell(&after.join(", "))
                },
            ));
        }
        out.push('\n');
    }
    if state.steps.values().any(|step| !step.artifacts.is_empty()) {
        out.push_str("## Artifacts\n\n| Step | Artifact |\n|---|---|\n");
        for (name, step) in &state.steps {
            for artifact in &step.artifacts {
                out.push_str(&format!(
                    "| {} | {} |\n",
                    cell(name),
                    cell(&artifact.to_string())
                ));
            }
        }
        out.push('\n');
    }
    if state.steps.values().any(|step| !step.parts.is_empty()) {
        out.push_str(
            "## Parts\n\n| Step | Part | State | Since | Evidence |\n|---|---|---|---|---|\n",
        );
        for (name, step) in &state.steps {
            for (part, track) in &step.parts {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} |\n",
                    cell(name),
                    cell(part),
                    cell(&track.state.to_string()),
                    since(track),
                    cell(&track.evidence.summary()),
                ));
            }
        }
        out.push('\n');
    }
    let holds: Vec<String> = state
        .steps
        .iter()
        .flat_map(|(name, step)| holds(name, step))
        .collect();
    if !holds.is_empty() {
        out.push_str("## Holds\n\n");
        for line in holds {
            out.push_str(&format!("- {line}\n"));
        }
        out.push('\n');
    }
    out.push_str("## History\n\n");
    if state.history.is_empty() {
        out.push_str("No moves yet.\n");
    } else {
        out.push_str("| At | Target | From | To | Evidence |\n|---|---|---|---|---|\n");
        for item in &state.history {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                item.at,
                cell(&item.target),
                cell(&item.from.to_string()),
                cell(&item.to.to_string()),
                cell(&item.evidence.summary()),
            ));
        }
    }
    out
}

fn holds(name: &str, step: &Step) -> Vec<String> {
    let pins = step.pins.iter().map(|pin| {
        format!(
            "{name}: evidence `{}` pinned to {}{}{}",
            pin.file,
            pin.candidate,
            pin.harness
                .as_ref()
                .map(|harness| format!(" under {harness}"))
                .unwrap_or_default(),
            pin.stale
                .as_ref()
                .map(|stale| format!("; stale: {stale}"))
                .unwrap_or_default()
        )
    });
    let exceptions = step.known_red.iter().map(|exception| {
        format!(
            "{name}: known-red `{}` at {} until {}, owner {}: {}",
            exception.check,
            if exception.standing {
                if exception.campaign {
                    "any head (campaign)"
                } else {
                    "any head (step)"
                }
            } else {
                &exception.commit
            },
            exception.until,
            exception.owner,
            exception.reason
        )
    });
    let waived = step.waived.iter().map(|waived| {
        format!(
            "{name}: `{}` at {} waived by --override {}",
            waived.check, waived.commit, waived.file
        )
    });
    let watches = step.watches.iter().map(|watch| watch_record(name, watch));
    pins.chain(exceptions)
        .chain(waived)
        .chain(watches)
        .map(|line| cell(&line))
        .collect()
}

fn watch_record(name: &str, watch: &Watch) -> String {
    let status = match (&watch.withdrawn, &watch.resolved, &watch.expired) {
        (Some(at), _, _) => format!("withdrawn {at}"),
        (None, Some(resolved), _) => format!("resolved {} by {}", resolved.at, resolved.evidence),
        (None, None, Some(at)) => format!("expired: unresolved since {at}"),
        (None, None, None) => "open".to_owned(),
    };
    format!(
        "{name}#{}: watch {} by {}, {status}",
        watch.id, watch.signal, watch.deadline
    )
}

fn signal_preview(watch: &Watch) -> String {
    const MAX_CHARS: usize = 80;
    let signal = watch.signal.to_string();
    let mut chars = signal.chars().map(|ch| {
        if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        }
    });
    let mut preview: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        preview.pop();
        preview.push('…');
    }
    preview
}

fn watch_summary(root: &std::path::Path, now: Timestamp, units: &Units) -> Vec<String> {
    let mut counts = [0usize; 3];
    let mut qualifying = Vec::new();
    for (unit, state) in units {
        for (name, step) in &state.steps {
            if step.track.state.is_final() {
                continue;
            }
            for watch in &step.watches {
                let status = watch.status(now, root);
                let (group, instant) = match status {
                    WatchStatus::Open => (0, crate::plan::instant(&watch.deadline)),
                    WatchStatus::Expired => (
                        1,
                        watch
                            .expired
                            .as_deref()
                            .and_then(crate::plan::instant)
                            .or_else(|| crate::plan::instant(&watch.deadline)),
                    ),
                    WatchStatus::Withdrawn => {
                        let Some(at) = watch.withdrawn.as_deref().and_then(crate::plan::instant)
                        else {
                            continue;
                        };
                        if at > now || now.duration_since(at) > WITHDRAWN_WATCH_SHOWN {
                            continue;
                        }
                        (2, Some(at))
                    }
                    WatchStatus::Resolved => continue,
                };
                counts[group] += 1;
                qualifying.push((group, instant, unit, name, watch, status));
            }
        }
    }
    qualifying.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| {
                if a.0 == 0 {
                    a.1.cmp(&b.1)
                } else {
                    b.1.cmp(&a.1)
                }
            })
            .then_with(|| (a.2, a.3, a.4.id).cmp(&(b.2, b.3, b.4.id)))
    });
    let mut rows = vec![format!(
        "- Counts: open {}; expired-unresolved {}; withdrawn-recent {}",
        counts[0], counts[1], counts[2]
    )];
    for (_, _, unit, name, watch, status) in qualifying.iter().take(10) {
        rows.push(format!(
            "- {unit}/{name}#{}: {}, deadline {}; {}",
            watch.id,
            status.name(),
            watch.deadline,
            cell(&signal_preview(watch))
        ));
    }
    if qualifying.len() > 10 {
        rows.push(format!(
            "- … and {} more: see the unit STATE.md",
            qualifying.len() - 10
        ));
    }
    rows
}

// Without `cm next`'s elapsed seconds, which change on every render.
fn review_wait_card_line(wait: &serde_json::Value) -> String {
    let part = wait["part"]
        .as_str()
        .map(|part| format!("#{part}"))
        .unwrap_or_default();
    let head = wait["head"]
        .as_str()
        .map(|head| format!(" (head {head})"))
        .unwrap_or_default();
    format!(
        "reviewer blocked {}{part}: {}, since {}{head}",
        wait["target"].as_str().unwrap_or_default(),
        wait["reason"].as_str().unwrap_or_default(),
        wait["since"].as_str().unwrap_or_default(),
    )
}

pub(crate) fn next_item(number: &mut usize, description: &str, command: &str) -> String {
    let description: String = description
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let line = format!("{number}. {description} — `{command}`");
    *number += 1;
    line
}

fn state_counts(units: &Units) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for state in units.values() {
        for step in state.steps.values() {
            let key = match &step.track.state {
                Phase::Blocked(_) => "blocked".to_owned(),
                other => other.to_string(),
            };
            *counts.entry(key).or_default() += 1;
        }
    }
    let mut out = "| State | Steps |\n|---|---|\n".to_owned();
    let order = crate::state::ORDER
        .iter()
        .map(ToString::to_string)
        .chain(["superseded".to_owned(), "blocked".to_owned()]);
    for state in order {
        if let Some(count) = counts.get(&state) {
            out.push_str(&format!("| {state} | {count} |\n"));
        }
    }
    if counts.is_empty() {
        out.push_str("| — | 0 |\n");
    }
    out
}

pub(crate) fn status_lines(
    units: &Units,
    released: &[Release],
    deployed: &[Release],
    epoch: Option<crate::epoch::Status>,
) -> String {
    let mut out = state_counts(units);
    let mut lines: BTreeMap<&str, [Option<Version>; 2]> = BTreeMap::new();
    for (index, releases) in [released, deployed].into_iter().enumerate() {
        for release in releases {
            let newest = &mut lines.entry(&release.line).or_default()[index];
            *newest = Some(newest.map_or(release.version, |old| old.max(release.version)));
        }
    }
    out.push('\n');
    if lines.is_empty() {
        out.push_str("No releases recorded.\n");
    } else {
        out.push_str("| Release line | Released | Deployed |\n|---|---|---|\n");
        for (line, versions) in lines {
            let [released, deployed] = versions.map(|version| {
                version.map_or_else(|| "—".to_owned(), |version| version.to_string())
            });
            out.push_str(&format!("| {} | {released} | {deployed} |\n", cell(line)));
        }
    }
    out.push_str(&format!(
        "\nEpoch status: {}.\n",
        epoch.map_or_else(|| "unknown".to_owned(), |status| status.to_string())
    ));
    out
}

// EPOCH.md's `epoch` slug, else a fixed name: a checkout under another folder name renders the
// same card.
fn card_name(root: &Path) -> String {
    let declared = std::fs::read_to_string(root.join(crate::epoch::EPOCH))
        .ok()
        .and_then(|text| {
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            let front = crate::epoch::front(&lines)?;
            crate::epoch::value(&lines, &front, "epoch")
                .filter(|slug| !slug.is_empty())
                .map(str::to_owned)
        });
    declared.unwrap_or_else(|| "campaign".to_owned())
}

pub(crate) fn write_card(root: &Path, now: Timestamp, units: &Units) -> Result<bool> {
    let card = card(
        root,
        now,
        &card_name(root),
        units,
        &plan::summary(root, units),
    );
    store::write_changed(&root.join(CARD), card.as_bytes())
}

// The caller still holds the campaign lock. The primary write and its journal are already
// committed, so a failed refresh is a warning and the command still succeeds.
pub(crate) fn refresh_card(root: &Path, now: Timestamp, outcome: &mut Outcome) {
    let refreshed = match fs::symlink_metadata(root.join(CARD)) {
        Ok(_) => plan::load_units(root).and_then(|units| write_card(root, now, &units)),
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => Err(error.into()),
    };
    if let Err(error) = refreshed {
        outcome.line(format!(
            "warning: card-stale: could not refresh {CARD}: {error:#}"
        ));
    }
}

pub(crate) fn card_differs(root: &Path, now: Timestamp, units: &Units, text: &str) -> bool {
    let name = card_name(root);
    let next = plan::summary(root, units);
    let current = card(root, now, &name, units, &next);
    if text == current {
        return false;
    }
    // A clock change can only affect these two guarantee lines and the final Watches section.
    // Skip replay outright if any of the other bytes differ.
    fn stable(text: &str) -> Option<(&str, &str)> {
        let (intro, rest) = text.split_once("\nActionable: ")?;
        let (_, rest) = rest.split_once("\nOldest open code card: ")?;
        let (body, _) = rest.rsplit_once("\n## Watches\n")?;
        Some((intro, body))
    }
    if stable(text) != stable(&current) {
        return true;
    }
    // Replay the same local render immediately before each elapsed boundary. The card's
    // bytes can be carried to another checkout, where filesystem times no longer describe it.
    let mut earlier = plan::card_action_boundaries(root, now, units);
    for state in units.values() {
        for moved in &state.history {
            if matches!(moved.to, Phase::Merged | Phase::Deployed)
                && let Some(at) = plan::instant(&moved.at)
                && let Ok(last) = at.checked_add(jiff::SignedDuration::from_hours(24))
            {
                earlier.insert(last);
            }
        }
        for step in state
            .steps
            .values()
            .filter(|step| !step.track.state.is_final())
        {
            for watch in &step.watches {
                if let Some(at) = watch.withdrawn.as_deref().and_then(plan::instant) {
                    earlier.extend(at.checked_sub(jiff::SignedDuration::from_nanos(1)));
                    earlier.extend(at.checked_add(WITHDRAWN_WATCH_SHOWN));
                }
            }
        }
    }
    !earlier
        .range(..now)
        .rev()
        .any(|at| text == card(root, *at, &name, units, &next))
}

pub fn card(
    root: &std::path::Path,
    now: Timestamp,
    name: &str,
    units: &Units,
    next: &Next,
) -> String {
    let mut out = format!(
        "# {name} card\n\nRendered by `cm sync` from cm state after reading GitHub; the next sync overwrites it.\n\n"
    );
    for line in crate::plan::card_lines(root, units, now, next.launchable.len()) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    if next.paused {
        out.push_str("**Paused:** LIMITS.toml has `paused = true`; nothing launches.\n\n");
    }
    let mut flight = Vec::new();
    let mut blocked = Vec::new();
    let mut superseded = Vec::new();
    let mut number = 1;
    for (unit, state) in units {
        for (step_name, step) in &state.steps {
            let target = format!("{unit}/{step_name}");
            match &step.track.state {
                Phase::Launched | Phase::PrOpen => flight.push(format!(
                    "- `{target}` {}{}",
                    step.track.state,
                    step.track
                        .evidence
                        .pr
                        .as_deref()
                        .map(|pr| format!(" {pr}"))
                        .unwrap_or_default()
                )),
                Phase::Superseded if !step.track.evidence.superseded_by.is_empty() => {
                    let successors: Vec<String> = step
                        .track
                        .evidence
                        .superseded_by
                        .iter()
                        .map(|successor| format!("`{successor}`"))
                        .collect();
                    superseded.push(format!(
                        "- `{target}` superseded by {}",
                        successors.join(", ")
                    ));
                }
                Phase::Blocked(reason) => {
                    let met = reason
                        .strip_prefix("until:")
                        .map(|condition| crate::plan::block_met(root, units, unit, condition));
                    let command = if met == Some(false) {
                        "cm next".to_owned()
                    } else {
                        crate::plan::unblock_command(&target, met == Some(true))
                    };
                    blocked.push((
                        format!(
                            "`{target}` {} since {}{}",
                            step.track.state,
                            step.track.since,
                            met.map(|met| format!(
                                "; condition {}",
                                if met { "holds" } else { "does not hold" }
                            ))
                            .unwrap_or_default(),
                        ),
                        command,
                    ));
                }
                _ => {}
            }
        }
    }
    out.push_str(&state_counts(units));
    let section = |out: &mut String, title: &str, lines: &[String], empty: &str| {
        out.push_str(&format!("\n## {title}\n\n"));
        if lines.is_empty() {
            out.push_str(empty);
            out.push('\n');
        } else {
            for line in lines {
                out.push_str(line);
                out.push('\n');
            }
        }
    };
    let launchable: Vec<String> = next
        .launchable
        .iter()
        .map(|(target, lane, finish)| {
            next_item(
                &mut number,
                &format!("`{target}` ({})", lane.map_or("—", Lane::name)),
                &crate::plan::launch_command(target, *lane, *finish),
            )
        })
        .collect();
    let waiting: Vec<String> = next
        .waiting
        .iter()
        .filter(|(_, on)| !on.is_empty())
        .map(|(target, on)| {
            next_item(
                &mut number,
                &format!("`{target}` waits on {}", on.join("; ")),
                &crate::plan::waiting_command(root, target),
            )
        })
        .collect();
    let blocked: Vec<String> = blocked
        .iter()
        .map(|(line, command)| next_item(&mut number, line, command))
        .collect();
    match crate::ledger::mac_lane_open(root) {
        Ok(mac) if crate::ledger::lint_mac_lane(root).is_empty() => {
            if !mac.is_empty() {
                let mut rows = vec![
                    format!(
                        "{} open {}",
                        mac.len(),
                        if mac.len() == 1 { "item" } else { "items" }
                    ),
                    String::new(),
                ];
                rows.extend(mac.iter().take(10).map(|item| {
                    let title: String = item
                        .title
                        .chars()
                        .map(|character| {
                            if character.is_whitespace() || character.is_control() {
                                ' '
                            } else {
                                character
                            }
                        })
                        .take(80)
                        .collect();
                    format!("- #{} {} ({})", item.number, title, item.state.name())
                }));
                if mac.len() > 10 {
                    rows.push(format!("- … and {} more: see MAC-LANE.md", mac.len() - 10));
                }
                section(&mut out, "Mac lane", &rows, "");
            }
        }
        Ok(_) | Err(_) => section(
            &mut out,
            "Mac lane",
            &["Mac lane: invalid, see cm lint".to_owned()],
            "",
        ),
    }
    section(&mut out, "Next", &launchable, "Nothing is launchable.");
    section(&mut out, "Waiting", &waiting, "Nothing waits.");
    section(&mut out, "In flight", &flight, "Nothing is in flight.");
    section(&mut out, "Blocked", &blocked, "Nothing is blocked.");
    let waits: Vec<_> = crate::plan::review_waits(units, now, None, None)
        .iter()
        .map(|wait| {
            next_item(
                &mut number,
                &review_wait_card_line(wait),
                wait["command"].as_str().unwrap(),
            )
        })
        .collect();
    if !waits.is_empty() {
        section(&mut out, "Review waits", &waits, "");
    }
    if !superseded.is_empty() {
        section(&mut out, "Superseded", &superseded, "");
    }
    section(&mut out, "Watches", &watch_summary(root, now, units), "");
    out
}
