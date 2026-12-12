//! One table: when cleanup may delete a reap path. Each row is a cell: how the process
//! probes answer (stand-ins first and alone on `PATH`), what changed before or during the
//! report, and the required outcome. A gate card is claimed into a fresh worktree with
//! `--reap target` for every row, and its verdict is the report.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

use common::*;
use serde_json::json;

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    /// The system's own.
    Real,
    /// Not on `PATH`: it cannot start.
    Absent,
    /// A shell script; `$IN`, `$OUT`, `$DEL`, `$GONE`, `$WT` and `$COUNT` are set.
    Script(&'static str),
}

/// Which process table a row is about: one that only `lsof` platforms ask, or any.
#[derive(Clone, Copy, PartialEq)]
enum Os {
    Any,
    Lsof,
    Proc,
}

#[derive(Clone, Copy, PartialEq)]
enum Before {
    Nothing,
    /// `.cm/claim.json`'s lease ended before the command.
    LeaseEnded,
    /// No lease: a person's lane.
    NoLease,
    /// The report names another launch.
    OtherLaunch,
    /// Reap paths `target` and `out`, both present.
    TwoPaths,
    /// The worktree is named through a symlink.
    ViaSymlink,
    /// `target` is missing.
    Missing,
    /// `target` is a symlink to a folder outside.
    TargetLink,
    /// `target` is a real folder and the reap path is `target/debug`, with `target` a
    /// symlink to a folder outside.
    ParentLink,
    /// `target` holds a tracked file.
    Tracked,
    /// The report runs under a `cargo` whose working directory is inside the worktree.
    AncestorCargo,
    /// The worktree is named through `/System/Volumes/Data`, macOS's second name for it.
    DataVolume,
    /// `target` holds a tracked file, and the report runs with `GIT_INDEX_FILE` naming
    /// an index that has none.
    OtherIndex,
    /// The reap path is `:target`, a folder Git does not ignore, beside the ignored
    /// `target` (case table 5, Ar1).
    ColonPath,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Want {
    /// Deleted, and no `reap-skipped:` line.
    Deleted,
    /// Kept, with a line that starts so.
    Kept(&'static str),
    /// Nothing there, and no line.
    Silent,
    /// `stale:`, nothing sent and nothing deleted.
    Stale,
    /// The first path deleted, the second kept with a line that starts so.
    FirstOnly(&'static str),
    /// The claim refused with a message that holds this, nothing sent and nothing deleted.
    NotClaimed(&'static str),
}

struct Row {
    cell: &'static str,
    os: Os,
    pgrep: Tool,
    lsof: Tool,
    ps: Tool,
    before: Before,
    want: Want,
}

const CWD: &str = "reap-skipped: could not tell whether a build runs there: the working directory of cargo process ";
const UNREAD: &str = "reap-skipped: could not tell whether a build runs there: pgrep -x cargo gave an answer that cannot be read";
const INSIDE: &str = "reap-skipped: cargo or rustc runs inside the worktree: ";
const LEASE: &str = "reap-skipped: the claim's lease has ended by this machine's clock";
const CLAIM: &str = "reap-skipped: .cm/claim.json changed while cleaning up";

const NONE: Tool = Tool::Script("exit 1");
const IN: Tool = Tool::Script(r#"case "$*" in *cargo) echo "$IN";; *) exit 1;; esac"#);
const OUT: Tool = Tool::Script(r#"case "$*" in *cargo) echo "$OUT";; *) exit 1;; esac"#);
const ONE: Tool = Tool::Script(r#"case "$*" in *cargo) echo 1;; *) exit 1;; esac"#);

fn row(cell: &'static str, os: Os, pgrep: Tool, lsof: Tool, ps: Tool, want: Want) -> Row {
    Row {
        cell,
        os,
        pgrep,
        lsof,
        ps,
        before: Before::Nothing,
        want,
    }
}

fn before(cell: &'static str, pgrep: Tool, before: Before, want: Want) -> Row {
    Row {
        cell,
        os: Os::Any,
        pgrep,
        lsof: Tool::Real,
        ps: Tool::Real,
        before,
        want,
    }
}

fn rows() -> Vec<Row> {
    use Os::*;
    use Tool::*;
    use Want::*;
    vec![
        row(
            "A1 pgrep cannot start",
            Any,
            Absent,
            Real,
            Real,
            Kept("reap-skipped: could not tell whether a build runs there: pgrep: "),
        ),
        row(
            "A2 pgrep exits 3",
            Any,
            Script("exit 3"),
            Real,
            Real,
            Kept(
                "reap-skipped: could not tell whether a build runs there: pgrep -x cargo failed (",
            ),
        ),
        row(
            "A2 pgrep dies on a signal",
            Any,
            Script("kill -9 $$"),
            Real,
            Real,
            Kept(
                "reap-skipped: could not tell whether a build runs there: pgrep -x cargo failed (",
            ),
        ),
        row("A3 pgrep exits 1, nothing", Any, NONE, Real, Real, Deleted),
        row(
            "A4 B1 C4 a build deep inside",
            Any,
            IN,
            Real,
            Real,
            Kept(INSIDE),
        ),
        row("B1 C3 a build in a sibling", Any, OUT, Real, Real, Deleted),
        row(
            "A5 pgrep exits 0, nothing",
            Any,
            Script("exit 0"),
            Real,
            Real,
            Kept(UNREAD),
        ),
        row(
            "A5 pgrep prints a word",
            Any,
            Script("echo abc"),
            Real,
            Real,
            Kept(UNREAD),
        ),
        row(
            "A5b pgrep exits 1 with an id",
            Any,
            Script(r#"echo "$OUT"; exit 1"#),
            Real,
            Real,
            Kept(UNREAD),
        ),
        row(
            "B2 /proc cwd unreadable, alive",
            Proc,
            ONE,
            Real,
            Real,
            Kept(CWD),
        ),
        row(
            "B3 B8 the process is gone",
            Any,
            Script(r#"case "$*" in *cargo) echo "$GONE";; *) exit 1;; esac"#),
            Real,
            Real,
            Deleted,
        ),
        row(
            "B5 B12 its directory was deleted",
            Any,
            Script(r#"case "$*" in *cargo) echo "$DEL";; *) exit 1;; esac"#),
            Real,
            Real,
            Kept(CWD),
        ),
        row(
            "B6 lsof cannot start",
            Lsof,
            OUT,
            Absent,
            Real,
            Kept("reap-skipped: could not tell whether a build runs there: lsof: "),
        ),
        row(
            "B7 lsof exits 1, nothing; alive",
            Lsof,
            ONE,
            Script("exit 1"),
            Real,
            Kept(CWD),
        ),
        row(
            "B8 lsof and ps both say gone",
            Lsof,
            OUT,
            Script("exit 1"),
            Script("exit 1"),
            Deleted,
        ),
        row(
            "B9 lsof names a directory and exits 1",
            Lsof,
            OUT,
            Script(r#"printf 'p%s\nfcwd\nn%s\n' "$OUT" "$WT/../work-2"; exit 1"#),
            Real,
            Kept(CWD),
        ),
        row(
            "B10 lsof prints a readlink diagnostic",
            Lsof,
            OUT,
            Script(r#"printf 'p%s\nfcwd\nn/proc/1/cwd (readlink: Permission denied)\n' "$OUT""#),
            Real,
            Kept(CWD),
        ),
        row(
            "B10 lsof names a file",
            Lsof,
            OUT,
            Script(r#"printf 'p%s\nfcwd\nn%s\n' "$OUT" "$WT/../file""#),
            Real,
            Kept(CWD),
        ),
        row(
            "B10 lsof escapes a byte",
            Lsof,
            OUT,
            Script(r#"printf 'p%s\nfcwd\nn%s\\xc3\\xa9\n' "$OUT" "$WT/../work-2""#),
            Real,
            Kept(CWD),
        ),
        row(
            "B11 lsof gives no n line",
            Lsof,
            OUT,
            Script(r#"printf 'p%s\nfcwd\n' "$OUT""#),
            Real,
            Kept(CWD),
        ),
        row(
            "B13 ps cannot start",
            Lsof,
            OUT,
            Script("exit 1"),
            Absent,
            Kept("reap-skipped: could not tell whether a build runs there: ps: "),
        ),
        row(
            "B13 ps exits 1 and says why",
            Lsof,
            OUT,
            Script("exit 1"),
            Script("echo 'ps: Invalid process id' >&2; exit 1"),
            Kept(CWD),
        ),
        row(
            "B14 pgrep never returns",
            Any,
            Script("exec /bin/sleep 30"),
            Real,
            Real,
            Kept(
                "reap-skipped: could not tell whether a build runs there: pgrep: timed out at the stall window of 5s (Probe); last sample saw",
            ),
        ),
        row(
            "2.1 pgrep exits 1, nothing, and writes on stderr",
            Any,
            Script("echo warn >&2; exit 1"),
            Real,
            Real,
            Kept(UNREAD),
        ),
        row(
            "2.2 pgrep exits 0 with an id, and writes on stderr",
            Any,
            Script(r#"case "$*" in *cargo) echo "$OUT"; echo warn >&2;; *) exit 1;; esac"#),
            Real,
            Real,
            Kept(UNREAD),
        ),
        row(
            "2.5 pgrep exits, a helper holds its pipes",
            Any,
            Script(r#"/bin/sleep 30 & echo $! >> "$HELPERS"; exit 1"#),
            Real,
            Real,
            Kept(
                "reap-skipped: could not tell whether a build runs there: pgrep: timed out at the stall window of 5s (Probe); last sample saw",
            ),
        ),
        row(
            "2.8 its directory deleted and made again outside",
            Any,
            Script(r#"case "$*" in *cargo) echo "$REMADE";; *) exit 1;; esac"#),
            Real,
            Real,
            Kept(CWD),
        ),
        Row {
            cell: "2.11 the worktree named through /System/Volumes/Data",
            os: Os::Lsof,
            pgrep: IN,
            lsof: Real,
            ps: Real,
            before: Before::DataVolume,
            want: Kept(INSIDE),
        },
        before(
            "2.14 a caller's GIT_INDEX_FILE hides a tracked file",
            NONE,
            Before::OtherIndex,
            Kept("reap-skipped: --reap target: "),
        ),
        before(
            "A6 cm's own ancestor is the build",
            Real,
            Before::AncestorCargo,
            Kept(INSIDE),
        ),
        before(
            "C1 the worktree named through a symlink",
            IN,
            Before::ViaSymlink,
            Kept(INSIDE),
        ),
        before(
            "D1 the lease ended before the command",
            NONE,
            Before::LeaseEnded,
            Kept(LEASE),
        ),
        before("D3 no lease", NONE, Before::NoLease, Deleted),
        before("D4 another launch", NONE, Before::OtherLaunch, Stale),
        before(
            "D5 the claim file rewritten meanwhile",
            Script(
                r#"/usr/bin/sed -i.bak 's/"generation": 1/"generation": 2/' "$WT/.cm/claim.json"; exit 1"#,
            ),
            Before::Nothing,
            Kept(CLAIM),
        ),
        before(
            "D6 the claim file gone meanwhile",
            Script(r#"/bin/rm -f "$WT/.cm/claim.json"; exit 1"#),
            Before::Nothing,
            Kept(CLAIM),
        ),
        before(
            "D7 the claim file rewritten the same",
            Script(
                r#"/bin/cp "$WT/.cm/claim.json" "$WT/.cm/c"; /bin/mv "$WT/.cm/c" "$WT/.cm/claim.json"; exit 1"#,
            ),
            Before::Nothing,
            Deleted,
        ),
        before(
            "D11 a build starts before the second path",
            Script(
                r#"n=$(/bin/cat "$COUNT" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$COUNT"; case "$n $*" in [3-9]*cargo) echo "$IN";; *) exit 1;; esac"#,
            ),
            Before::TwoPaths,
            FirstOnly(INSIDE),
        ),
        before(
            "Ar1 a reap path that starts with a colon",
            NONE,
            Before::ColonPath,
            NotClaimed("--reap :target: Git does not ignore it as a folder"),
        ),
        before("E1 missing", NONE, Before::Missing, Silent),
        before(
            "E2 a symlink",
            NONE,
            Before::TargetLink,
            Kept("reap-skipped: target is not a real directory"),
        ),
        before(
            "E3 under a parent that links outside",
            NONE,
            Before::ParentLink,
            Kept("reap-skipped: "),
        ),
        before(
            "E4 holds a tracked file",
            NONE,
            Before::Tracked,
            Kept("reap-skipped: --reap target: "),
        ),
    ]
}

/// The first `name` on `PATH` or in the system folders.
fn real(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .chain(["/usr/sbin", "/usr/bin", "/bin", "/sbin"])
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
}

struct Sleepers(Vec<Child>);

impl Drop for Sleepers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn sleeper(cwd: &Path) -> Child {
    Command::new("sleep")
        .arg("60")
        .current_dir(cwd)
        .spawn()
        .unwrap()
}

/// Runs one row; Err says how the outcome differed.
fn run(row: &Row) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reap: &[&str] = match row.before {
        Before::TwoPaths => &["target", "out"],
        Before::ParentLink => &["target/debug"],
        Before::ColonPath => &[":target"],
        _ => &["target"],
    };
    let work = repository(
        root,
        &[(".gitignore", "/target/\n/out/\n"), ("src.txt", "a\n")],
    );
    let judged = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = root.join("tokens");
    token(&tokens, "demo", "work", Some("review"));
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1~review~1",
        "card_kind": "review", "target": {"repository": "o/r", "branch": "card/demo/card-1"},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Review it.\n", "pins": [],
        "judges": {"kind": "commit", "commit": judged}});
    let api = StandIn::start(move |req, _| {
        match req.path.ends_with("/claims") {
        true => (200, reply.to_string()),
        false => (200, json!({"repeated": false, "receipt": {"kind": "judged", "card": "card-1~review~1", "verdict": "accept"}, "opened": []}).to_string()),
    }
    });
    let mut args = vec![
        "--epoch",
        "demo",
        "claim",
        "--lane",
        "review",
        "--launch",
        "launch-1",
        "--card",
        "card-1",
        "--worktree",
        work.to_str().unwrap(),
    ];
    for path in reap {
        args.extend(["--reap", path]);
    }
    let colon = work.join(":target/data");
    if row.before == Before::ColonPath {
        std::fs::create_dir_all(&colon).unwrap();
    }
    let out = cm(&api.url, &tokens, &args);
    if let Want::NotClaimed(says) = row.want {
        let (_, err) = text(&out);
        return match (
            out.status.success(),
            err.contains(says),
            api.requests().is_empty() && colon.exists(),
        ) {
            (false, true, true) => Ok(()),
            _ => Err(format!("claimed or sent: stderr {err:?}")),
        };
    }
    assert!(out.status.success(), "{}: {:?}", row.cell, text(&out));

    let outside = root.join("work-2");
    std::fs::create_dir_all(outside.join("debug")).unwrap();
    std::fs::write(root.join("file"), "a file\n").unwrap();
    let edit = |change: &dyn Fn(&mut serde_json::Value)| {
        let path = work.join(".cm/claim.json");
        let mut file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        change(&mut file);
        std::fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();
    };
    match row.before {
        Before::Missing => {}
        Before::TargetLink => {
            std::os::unix::fs::symlink(&outside, work.join("target")).unwrap();
        }
        Before::ParentLink => {
            std::os::unix::fs::symlink(&outside, work.join("target")).unwrap();
        }
        _ => std::fs::create_dir_all(work.join("target/debug")).unwrap(),
    }
    match row.before {
        Before::LeaseEnded => edit(&|f| f["lease_until"] = json!(1)),
        Before::NoLease => edit(&|f| f["lease_until"] = json!(null)),
        Before::TwoPaths => std::fs::create_dir_all(work.join("out/x")).unwrap(),
        Before::Tracked | Before::OtherIndex => {
            std::fs::write(work.join("target/kept.txt"), "tracked\n").unwrap();
            sh(&work, &["add", "-f", "target/kept.txt"]);
        }
        _ => {}
    }

    let deep = work.join("src/deep");
    std::fs::create_dir_all(&deep).unwrap();
    let doomed = root.join("doomed");
    std::fs::create_dir_all(&doomed).unwrap();
    let remade = root.join("remade");
    std::fs::create_dir_all(&remade).unwrap();
    let mut sleepers = Sleepers(vec![
        sleeper(&deep),
        sleeper(&outside),
        sleeper(&doomed),
        sleeper(&remade),
    ]);
    std::fs::remove_dir(&doomed).unwrap();
    std::fs::remove_dir(&remade).unwrap();
    std::fs::create_dir(&remade).unwrap();
    let mut gone = Command::new("true").spawn().unwrap();
    let gone_pid = gone.id();
    gone.wait().unwrap();
    let pids: Vec<String> = sleepers.0.iter().map(|c| c.id().to_string()).collect();

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(real("git").unwrap(), bin.join("git")).unwrap();
    for (name, probe) in [("pgrep", row.pgrep), ("lsof", row.lsof), ("ps", row.ps)] {
        match probe {
            Tool::Real => {
                if let Some(path) = real(name) {
                    std::os::unix::fs::symlink(path, bin.join(name)).unwrap();
                }
            }
            Tool::Absent => {}
            Tool::Script(script) => tool(&bin, name, script),
        }
    }
    let wt = match row.before {
        Before::ViaSymlink => {
            let link = root.join("link");
            std::os::unix::fs::symlink(&work, &link).unwrap();
            link
        }
        Before::DataVolume => {
            let real = std::fs::canonicalize(&work).unwrap();
            Path::new("/System/Volumes/Data").join(real.strip_prefix("/").unwrap())
        }
        _ => work.clone(),
    };
    let launch = match row.before {
        Before::OtherLaunch => "launch-2",
        _ => "launch-1",
    };
    let cm_bin = env!("CARGO_BIN_EXE_cm");
    let verdict = [
        "verdict",
        "--worktree",
        wt.to_str().unwrap(),
        "--launch",
        launch,
        "--verdict",
        "accept",
    ];
    let mut command = match row.before {
        Before::AncestorCargo => {
            let cargo = bin.join("cargo");
            copy_executable(&real("bash").unwrap(), &cargo);
            let mut c = Command::new(&cargo);
            c.current_dir(&deep)
                .arg("-c")
                .arg(r#""$0" "$@"; exit $?"#)
                .arg(cm_bin)
                .args(verdict);
            c
        }
        _ => {
            let mut c = Command::new(cm_bin);
            c.args(verdict);
            c
        }
    };
    command
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("PATH", &bin)
        .env("IN", &pids[0])
        .env("OUT", &pids[1])
        .env("DEL", &pids[2])
        .env("GONE", gone_pid.to_string())
        .env("WT", &work)
        .env("COUNT", root.join("count"))
        .env("REMADE", &pids[3])
        .env("HELPERS", root.join("helpers"));
    if row.before == Before::OtherIndex {
        command.env("GIT_INDEX_FILE", root.join("no-such-index"));
    }
    let out: Output = command.output().unwrap();
    sleepers.0.iter_mut().for_each(|c| {
        let _ = c.kill();
    });
    for helper in std::fs::read_to_string(root.join("helpers"))
        .unwrap_or_default()
        .lines()
    {
        let _ = Command::new("kill").arg(helper).status();
    }

    let (_, err) = text(&out);
    let lines: Vec<&str> = err.lines().filter(|l| l.starts_with("reap-")).collect();
    let target = match row.before {
        Before::ParentLink => outside.join("debug"),
        Before::TargetLink => outside.clone(),
        _ => work.join("target/debug"),
    };
    let sent = api.requests().len();
    let is = |ok: bool, what: &str| match ok {
        true => Ok(()),
        false => Err(format!("{what}; lines {lines:?}; stderr {err:?}")),
    };
    match row.want {
        Want::Stale => {
            is(err.starts_with("stale:"), "no stale: line")?;
            is(sent == 1, "a report was sent")?;
            is(target.exists(), "deleted")
        }
        Want::Deleted => {
            is(out.status.success(), "the report failed")?;
            is(lines.is_empty(), "a line was printed")?;
            is(!target.exists(), "kept")?;
            is(sent == 2, "no report")
        }
        Want::Silent => {
            is(out.status.success(), "the report failed")?;
            is(lines.is_empty(), "a line was printed")?;
            is(sent == 2, "no report")
        }
        Want::Kept(prefix) => {
            is(out.status.success(), "the report failed")?;
            is(
                lines.len() == 1 && lines[0].starts_with(prefix),
                &format!("not one line starting {prefix:?}"),
            )?;
            is(target.exists(), "deleted")?;
            is(sent == 2, "no report")
        }
        Want::NotClaimed(_) => Err("a refused claim reached its report".to_owned()),
        Want::FirstOnly(prefix) => {
            is(out.status.success(), "the report failed")?;
            is(!target.exists(), "the first path was kept")?;
            is(work.join("out/x").exists(), "the second path was deleted")?;
            is(
                lines.len() == 1 && lines[0].starts_with(prefix),
                &format!("not one line starting {prefix:?}"),
            )?;
            is(sent == 2, "no report")
        }
    }
}

#[test]
fn cleanup_deletes_only_on_a_complete_answer_of_no() {
    let proc = cfg!(target_os = "linux");
    let rows: Vec<Row> = rows()
        .into_iter()
        .filter(|r| match r.os {
            Os::Any => true,
            Os::Lsof => !proc,
            Os::Proc => proc,
        })
        .collect();
    let wrong: Vec<String> = std::thread::scope(|s| {
        let runs: Vec<_> = rows
            .iter()
            .map(|r| s.spawn(move || run(r).map_err(|why| format!("{}: {why}", r.cell))))
            .collect();
        runs.into_iter()
            .filter_map(|h| h.join().unwrap().err())
            .collect()
    });
    assert!(
        wrong.is_empty(),
        "{} of {} cells:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}
