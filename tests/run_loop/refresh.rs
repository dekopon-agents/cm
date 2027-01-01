//! `--refresh-from-brew`, on the real loop with a stand-in Homebrew in its own prefix.

use std::ffi::{OsStr, OsString};

use super::*;

const OLD: &str = "0.30.0";
const NEW: &str = "0.31.0";
const COMMIT: &str = "1111111111111111111111111111111111111111";

/// For loops that wait for another refresh, without testing the pass interval.
const QUICK: &[(&str, &str)] = &[("CM_TEST_EVERY_MS", "100")];

/// The prefix is `$HOME/brew`. `released` is what the tap's origin has, `formula` what the
/// last `brew update` brought. Upgrades take one lock and refuse to wait, as Homebrew does.
const BREW: &str = r#"
set -eu
P="$HOME/brew"
echo "$*" >> "$P/calls"
[ "$HOMEBREW_NO_AUTO_UPDATE$HOMEBREW_NO_INSTALL_CLEANUP$HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK" = 111 ]
# The lock is on this shell's descriptor, so it is free once the shell is gone, killed or not.
hold() {
    exec 9>>"$1"
    perl -MFcntl=:flock -e 'open my $f, ">&=", 9 or die $!; exit !flock $f, LOCK_EX | LOCK_NB'
}
case "$*" in
"update --quiet")
    if [ -f "$P/on-update" ]; then . "$P/on-update"; fi
    if ! hold "$P/update-lock"; then
        # Loops that pass at the same moment would meet here each time.
        sleep 1.3
        echo "Error: Another \`brew update\` process is already running." >&2
        exit 1
    fi
    cp "$P/released" "$P/formula.new"
    mv "$P/formula.new" "$P/formula"
    ;;
"info --json=v2 --formula dekopon-agents/tap/cm")
    stable=$(cat "$P/formula")
    installed='{}' pinned=false outdated=true
    if [ -f "$P/foreign" ]; then installed=; fi
    if [ -f "$P/pinned" ]; then pinned=true; fi
    if [ -d "$P/Cellar/cm/$stable" ]; then outdated=false; fi
    printf '{"formulae":[{"versions":{"stable":"%s"},"installed":[%s],"pinned":%s,"outdated":%s}],"casks":[]}\n' \
        "$stable" "$installed" "$pinned" "$outdated"
    echo "$PPID $stable" >> "$P/checks"
    ;;
"upgrade --formula dekopon-agents/tap/cm")
    if ! hold "$P/lock"; then
        echo "Error: A \`brew upgrade\` process has already locked $P/Cellar/cm." >&2
        exit 1
    fi
    sleep .5
    version=$(cat "$P/formula")
    # Another loop can have installed it since this one asked.
    if [ -d "$P/Cellar/cm/$version" ]; then exit; fi
    rm -rf "$P/staged"
    mkdir -p "$P/staged/bin"
    cp "$P/releases/$version" "$P/staged/bin/cm"
    ln -sfn "../Cellar/cm/$version" "$P/opt/cm"
    echo "$version" >> "$P/upgrades"
    mv "$P/staged" "$P/Cellar/cm/$version"
    ;;
"--prefix dekopon-agents/tap/cm")
    echo "$P/opt/cm"
    ;;
*)
    echo "unexpected: brew $*" >&2
    exit 1
    ;;
esac
"#;

/// A release's `first` that takes `--gone`, which a later release can refuse.
const KNOWS_GONE: &str =
    r#"for arg; do shift; if [ "$arg" != --gone ]; then set -- "$@" "$arg"; fi; done"#;

/// Runs before the rig's harness: the version and the file of the cm that started it.
const RECORD: &str = r#"
printf '%s %s\n' "$CM_RUN_VERSION" "${CM_RUN_FILE:-$(ps -ww -o command= -p "$PPID")}" >> "$HOME/workers"
"#;

/// A release's `first` that runs the text in place of `{}` when asked for `--check`.
fn on_check(then: &str) -> String {
    format!(r#"case " $* " in *" --check "*) {then} ;; esac"#)
}

fn record_checks() -> String {
    on_check(r#"record "$@" >> "$HOME/start-checks""#)
}

/// The real check of this loop's own command line, with `from` replaced by `to`.
fn checking(from: &str, to: &str) -> String {
    on_check(&format!(
        r#"for arg; do shift; if [ "$arg" = "{from}" ]; then arg="{to}"; fi; set -- "$@" "$arg"; done
exec "$TEST_CM" "$@""#
    ))
}

/// Never this machine's own Homebrew, even where a test takes the stand-in away.
fn runner_path(bin: PathBuf, path: &OsStr) -> OsString {
    // Homebrew may supply Git too. Link just the Git selected before filtering.
    let git = Command::new("/bin/sh")
        .env("PATH", path)
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(git.status.success(), "command -v git: {git:?}");
    let git = std::str::from_utf8(&git.stdout).unwrap().trim_end();
    let cwd = std::env::current_dir().unwrap();
    std::os::unix::fs::symlink(cwd.join(git), bin.join("git")).unwrap();

    let path = std::env::split_paths(path)
        .map(|dir| cwd.join(dir))
        .filter(|dir| !dir.join("brew").exists());
    std::env::join_paths([bin].into_iter().chain(path)).unwrap()
}

#[test]
fn hiding_homebrew_keeps_the_git_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("shared");
    let fallback = dir.path().join("fallback");
    let bin = dir.path().join("bin");
    tool(&shared, "git", "echo selected");
    tool(&shared, "brew", "exit 99");
    tool(&fallback, "git", "echo old");
    tool(&bin, "brew", "echo stand-in");

    let path = std::env::join_paths([shared, fallback]).unwrap();
    let path = runner_path(bin.clone(), &path);
    let run = |tool: &str| Command::new(tool).env("PATH", &path).output();
    assert_eq!(text(&run("git").unwrap()).0, "selected\n");
    assert_eq!(text(&run("brew").unwrap()).0, "stand-in\n");
    fs::remove_file(bin.join("brew")).unwrap();
    assert_eq!(text(&run("git").unwrap()).0, "selected\n");
    assert_eq!(
        run("brew").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

struct Brew {
    rig: Rig,
    runner_path: OsString,
    /// Present once the second card is claimable.
    second: PathBuf,
}

impl Brew {
    /// Homebrew with OLD installed, the newest its tap has.
    fn new() -> Self {
        let rig = Rig::new();
        tool(&rig.path("bin"), "brew", BREW);
        tool(&rig.path("bin"), "harness", &format!("{RECORD}{HARNESS}"));
        let brew = Self {
            runner_path: runner_path(rig.path("bin"), &std::env::var_os("PATH").unwrap()),
            second: rig.path("home/second"),
            rig,
        };
        for dir in ["Cellar/cm/0.30.0/bin", "opt", "releases"] {
            create(&brew.path(dir));
        }
        let installed = brew.path("Cellar/cm/0.30.0/bin/cm");
        // A link: a debug build is hundreds of megabytes on Linux, and the loop copies it again.
        let built = Path::new(env!("CARGO_BIN_EXE_cm"));
        if fs::hard_link(built, &installed).is_err() {
            copy_executable(built, &installed); // The temporary folder is on another disk.
        }
        std::os::unix::fs::symlink("../Cellar/cm/0.30.0", brew.path("opt/cm")).unwrap();
        fs::write(brew.path("released"), OLD).unwrap();
        brew
    }

    fn path(&self, path: &str) -> PathBuf {
        self.rig.path("home/brew").join(path)
    }

    fn flag(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }

    /// Puts `version` on the tap. Its binary is this build under that version, after `first`.
    fn release(&self, version: &str, first: &str) {
        tool(&self.path("releases"), version, &script(version, first));
        self.flag("released", version);
    }

    /// Has the launcher's path hold `text`, installed as `version`.
    fn install(&self, version: &str, text: &str) {
        tool(&self.path(&format!("Cellar/cm/{version}/bin")), "cm", text);
        fs::remove_file(self.path("opt/cm")).unwrap();
        let keg = format!("../Cellar/cm/{version}");
        std::os::unix::fs::symlink(keg, self.path("opt/cm")).unwrap();
    }

    /// Makes the installed OLD a script too, so a version gone back to says it is OLD. It
    /// knows `--gone`, which a release can refuse.
    fn script_old(&self) {
        let bin = self.path("Cellar/cm/0.30.0/bin");
        fs::remove_file(bin.join("cm")).unwrap();
        tool(&bin, "cm", &script(OLD, KNOWS_GONE));
    }

    /// Waits until the loop `pid` asked Homebrew for a version `more` times since `from`, and
    /// so finished all but the last of those refreshes.
    fn checked(&self, pid: u32, from: usize, more: usize) {
        until(|| (self.checks(pid) >= from + more).then_some(()));
    }

    fn checks(&self, pid: u32) -> usize {
        let checks = self.lines("brew/checks");
        let own = format!("{pid} ");
        checks.iter().filter(|line| line.starts_with(&own)).count()
    }

    fn start(&self, api: &StandIn, env: &[(&str, &str)], extra: &[&str]) -> Runner {
        self.start_for(("demo", "settings.toml"), api, env, extra)
    }

    fn start_for(
        &self,
        (epoch, settings): (&str, &str),
        api: &StandIn,
        env: &[(&str, &str)],
        extra: &[&str],
    ) -> Runner {
        let mut command = self.command(api, env);
        command.args(["--epoch", epoch]);
        self.rig.run_with_settings(command, "1", settings, extra)
    }

    fn command(&self, api: &StandIn, env: &[(&str, &str)]) -> Command {
        let mut command = self.rig.without_epoch(api, &self.path("opt/cm/bin/cm"));
        command
            .env("PATH", &self.runner_path)
            .env("TEST_CM", env!("CARGO_BIN_EXE_cm"))
            .env("CM_RUN_VERSION", OLD)
            .env("CM_REFRESH_MS", "200")
            .envs(env.iter().copied());
        command
    }

    /// The first card, if given, at once and `card-2` when `second` exists.
    fn api(&self, first: &[&str]) -> impl Fn(&Request) -> (u16, String) + Send + use<> {
        let early = self.rig.basic(vec![lane("build", first, 1, 0)]);
        let late = self.rig.basic(vec![lane("build", &["card-2"], 1, 0)]);
        let second = self.second.clone();
        move |req| match req.path.split('?').next() {
            Some(DEMAND) if second.exists() => late.answer(req),
            Some(path) if path.ends_with("/starts") && second.exists() => late.answer(req),
            _ => early.answer(req),
        }
    }

    fn serve(&self, first: &[&str]) -> StandIn {
        let api = self.api(first);
        StandIn::start(move |req, _| api(req))
    }

    fn lines(&self, file: &str) -> Vec<String> {
        let text = fs::read_to_string(self.rig.path("home").join(file)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn called(&self, command: &str) -> usize {
        let calls = self.lines("brew/calls");
        calls
            .iter()
            .filter(|line| line.starts_with(command))
            .count()
    }

    /// A single loop logs update on entry. Wait for the next pass so stopping it
    /// doesn't interrupt the refresh and wait out Homebrew's shutdown grace.
    fn refreshed(&self, api: &StandIn, updates: usize) {
        until(|| (self.called("update") >= updates).then_some(()));
        calls(api, "/health", requests(api, "/health").len() + 1);
    }

    /// Starts a worker on `card-2`, once, and says which cm it ran.
    fn next_worker(&self, api: &StandIn) -> String {
        let before = self.lines("workers").len();
        fs::write(&self.second, "").unwrap();
        calls(api, "/claim-card-2/asks", 1);
        let workers = self.lines("workers");
        assert_eq!(workers.len(), before + 1, "{workers:?}");
        workers[before].clone()
    }
}

/// This build under `version`, after `first`.
fn script(version: &str, first: &str) -> String {
    format!(
        r#"record() {{ printf '%s\n' "$(printf '%s\t' "{version}" "$$" "$0" "$@")"; }}
{first}
if [ "$1" = --version ]; then echo "cm {version} (commit {COMMIT})"; exit; fi
export CM_RUN_VERSION={version} CM_RUN_FILE="$0"
case " $* " in
*" --check "*) ;;
*" run --loop "*) record "$@" >> "$HOME/loops" ;;
esac
exec "$TEST_CM" "$@""#
    )
}

struct Launch<'a> {
    version: &'a str,
    pid: u32,
    file: &'a Path,
    args: Vec<&'a str>,
}

fn launch(line: &str) -> Launch<'_> {
    let mut fields = line.split_terminator('\t');
    Launch {
        version: fields.next().unwrap(),
        pid: fields.next().unwrap().parse().unwrap(),
        file: Path::new(fields.next().unwrap()),
        args: fields.collect(),
    }
}

/// How many cases of a test run at once. Each loop writes its own copy of cm, a debug build of
/// hundreds of megabytes on Linux: with 16 at once a slow disk used up every case's `WAIT`.
const AT_ONCE: usize = 4;

/// Runs every case on a thread of its `name`, which a panic gives.
fn each<T: Sync>(cases: &[T], name: fn(&T) -> &str, run: impl Fn(&T) + Sync) {
    let run = &run;
    for cases in cases.chunks(AT_ONCE) {
        thread::scope(|scope| {
            for case in cases {
                let thread = thread::Builder::new().name(name(case).to_owned());
                thread.spawn_scoped(scope, move || run(case)).unwrap();
            }
        });
    }
}

fn count(log: &str, text: &str) -> usize {
    log.matches(text).count()
}

#[test]
fn two_loops_take_one_upgrade_and_then_stay() {
    let brew = Brew::new();
    let api = brew.api(&[]);
    let api = StandIn::start(move |req, _| {
        let path = req.path.replace("/epochs/other/", "/epochs/demo/");
        api(&Request {
            path,
            ..req.clone()
        })
    });
    // Each epoch's loop has its own settings, and so its own status file.
    for scope in ["run", "read"] {
        token(&brew.rig.path("tokens"), "other", scope, None);
    }
    fs::copy(brew.rig.path("settings.toml"), brew.rig.path("other.toml")).unwrap();
    let epochs = [("demo", "settings.toml"), ("other", "other.toml")];
    let runners = epochs.map(|of| brew.start_for(of, &api, QUICK, &["--refresh-from-brew"]));
    let pids = runners.each_ref().map(|r| r.0.as_ref().unwrap().id());
    for pid in pids {
        brew.checked(pid, 0, 2);
    }
    assert!(brew.lines("loops").is_empty());
    brew.release(NEW, "");
    until(|| (brew.lines("loops").len() == 2).then_some(()));
    let before = pids.map(|pid| brew.checks(pid));
    for (pid, before) in pids.into_iter().zip(before) {
        brew.checked(pid, before, 3);
    }
    let logs = runners.map(|runner| text(&runner.stop()).1);

    let loops = brew.lines("loops");
    assert_eq!(loops.len(), 2, "{loops:?}");
    assert_eq!(brew.lines("brew/upgrades"), [NEW]);
    for ((pid, log), (epoch, settings)) in pids.iter().zip(&logs).zip(epochs) {
        let run = loops
            .iter()
            .map(|line| launch(line))
            .find(|run| run.pid == *pid)
            .unwrap_or_else(|| panic!("{pid} in {loops:?}"));
        assert_eq!(run.version, NEW);
        let slot = brew
            .rig
            .path(&format!("state/cm/{epoch}/loops/refresh/b/cm"));
        assert_eq!(run.file, slot.canonicalize().unwrap());
        assert_eq!(
            run.args,
            [
                "--epoch",
                epoch,
                "run",
                "--loop",
                "--every",
                "1",
                "--key",
                brew.rig.key.to_str().unwrap(),
                "--lanes",
                LANES,
                "--settings",
                settings,
                "--refresh-from-brew",
            ]
        );
        // What runs, at the start and at the handoff.
        logging::has(
            log,
            &["running cm 0.30.0 (", "Cellar/cm/0.30.0/bin/cm", "/a/cm"],
        );
        logging::has(
            log,
            &[
                "handing over from cm 0.30.0 (",
                "Cellar/cm/0.30.0/bin/cm to cm 0.31.0 (commit 1111",
                "Cellar/cm/0.31.0/bin/cm",
            ],
        );
        logging::has(
            log,
            &["running cm 0.31.0 (", "Cellar/cm/0.31.0/bin/cm", "/b/cm"],
        );
        assert_eq!(count(log, "handing over"), 1, "{log}");
        for version in [OLD, NEW] {
            let same = format!("keeping cm {version} (");
            let same = log
                .lines()
                .filter(|l| l.contains(&same) && l.contains("not newer"));
            assert_eq!(same.count(), 1, "{log}");
        }
    }
}

#[test]
fn a_worker_outlives_the_handoff_and_a_cleanup_and_the_next_runs_the_new_version() {
    let brew = Brew::new();
    let hold = brew.rig.path("home/hold-worker");
    fs::write(&hold, "").unwrap();
    let api = brew.serve(&["card-1"]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    let claim = calls(&api, "/claims", 1)[0].json();
    let ready = format!(
        "trees.noindex/build/{}/worker-ready",
        claim["launch"].as_str().unwrap()
    );
    until(|| brew.rig.path(&ready).exists().then_some(()));
    brew.release(NEW, "");
    until(|| (brew.lines("loops").len() == 1).then_some(()));
    // brew cleanup
    fs::remove_dir_all(brew.path("Cellar/cm/0.30.0")).unwrap();
    assert!(requests(&api, "/asks").is_empty());
    fs::write(brew.rig.path("home/let-worker-finish"), "").unwrap();
    calls(&api, "/claim-card-1/asks", 1);
    let worker = brew.next_worker(&api);
    assert!(worker.starts_with(NEW), "{worker}");
    let first = &brew.lines("workers")[0];
    assert!(
        first.starts_with(OLD) && first.contains("/loops/refresh/a/cm"),
        "{first}"
    );
    runner.stop();
    assert_eq!(requests(&api, "/starts").len(), 2);
    assert_eq!(requests(&api, "/claims").len(), 2);
}

/// Each keeps the version, says why once over several tries, and starts the next worker once
/// from the version the loop runs.
#[test]
fn whatever_stops_a_refresh_keeps_the_running_version() {
    type Case = (
        &'static str,
        fn(&Brew),
        &'static [(&'static str, &'static str)],
        &'static str,
    );
    const UNRECORDED: &str = "unable to record what runs";
    const MISSING: &str = "missing brew";
    let cases: &[Case] = &[
        (
            "pinned",
            |brew| {
                brew.release(NEW, "");
                brew.flag("pinned", "");
            },
            &[],
            "is pinned",
        ),
        (
            "older",
            |brew| brew.release("0.29.9", ""),
            &[],
            "has 0.29.9, which is not newer",
        ),
        (
            "another formula's cm",
            |brew| {
                brew.release(NEW, "");
                brew.flag("foreign", "");
            },
            &[],
            "no cm from dekopon-agents/tap/cm",
        ),
        (
            "refused by its API check",
            |brew| {
                let refuse = r#"if [ "$1" = api ]; then echo "cm: it moved" >&2; exit 1; fi"#;
                brew.release(NEW, refuse);
            },
            &[],
            "cm api check: it moved",
        ),
        (
            "broken",
            |brew| brew.release(NEW, "exit 3"),
            &[],
            "expected 0.31.0 and a commit",
        ),
        (
            "another version than the formula's",
            |brew| {
                brew.release(
                    NEW,
                    "echo 'cm 0.30.5 (commit 1111111111111111111111111111111111111111)'; exit",
                )
            },
            &[],
            "expected 0.31.0 and a commit",
        ),
        (
            "without a commit",
            |brew| brew.release(NEW, "echo 'cm 0.31.0 (no commit)'; exit"),
            &[],
            "expected 0.31.0 and a commit",
        ),
        (
            "gone before exec",
            |brew| brew.release(NEW, &on_check(r#"chmod a-x "$0"; exit"#)),
            &[],
            "cm 0.31.0 did not start",
        ),
        (
            "refusing a settings key",
            |brew| {
                let settings = fs::read_to_string(brew.rig.path("settings.toml")).unwrap();
                let settings = format!("{settings}\n[release.app]\nrenamed = 1\n");
                fs::write(brew.rig.path("newer.toml"), settings).unwrap();
                brew.release(NEW, &checking("settings.toml", "newer.toml"));
            },
            &[],
            "cm run --loop --check: release: [release.app]: unknown field `renamed`",
        ),
        (
            "refusing a lane",
            |brew| {
                let lanes = fs::read_to_string(brew.rig.path(LANES)).unwrap();
                let lanes = lanes.replace("asks = 2", "renamed = 2");
                let newer = "cards/work/newer.toml";
                fs::write(brew.rig.path(newer), lanes).unwrap();
                brew.release(NEW, &checking(LANES, newer));
            },
            &[],
            "cm run --loop --check: lanes: lane row 1: ",
        ),
        (
            "refusing an argument",
            |brew| brew.release(NEW, &checking("--refresh-from-brew", "--renamed")),
            &[],
            "cm run --loop --check: unexpected argument '--renamed' found",
        ),
        (
            UNRECORDED,
            |brew| brew.release(NEW, ""),
            &[],
            "it could not be recorded as working",
        ),
        (
            MISSING,
            |brew| fs::remove_file(brew.rig.path("bin/brew")).unwrap(),
            &[("CM_REFRESH_MS", "0")],
            "brew update --quiet: could not start",
        ),
        (
            "failing brew",
            |brew| {
                brew.release(NEW, "");
                brew.flag(
                    "on-update",
                    "echo \"Error: no network, try $$\" >&2; exit 1",
                );
            },
            &[],
            "no network",
        ),
        (
            "locked",
            |brew| {
                brew.release(NEW, "");
                let lock = fs::File::create(brew.path("lock")).unwrap();
                lock.lock().unwrap();
                // Held until this test's process exits.
                std::mem::forget(lock);
            },
            &[],
            "another Homebrew process holds its lock",
        ),
        (
            "silent brew",
            |brew| {
                brew.release(NEW, "");
                brew.flag("on-update", "sleep 20");
            },
            // Each refresh waits out both, and the real grace is five seconds.
            &[("CM_BREW_MS", "300"), ("CM_TEST_GRACE_MS", "200")],
            "brew update --quiet: timed out",
        ),
    ];
    each(
        cases,
        |case| case.0,
        |&(name, set, env, why)| {
            let brew = Brew::new();
            set(&brew);
            let answer = brew.api(&[]);
            let record = brew.rig.path("state/cm/demo/loops/refresh/working.json");
            let api = StandIn::start(move |req, _| {
                // Once the start has read it, and before a pass ends.
                if name == UNRECORDED {
                    create(&record);
                }
                answer(req)
            });
            let runner = brew.start(&api, &[QUICK, env].concat(), &["--refresh-from-brew"]);
            let refusals = |n: usize| {
                if matches!(name, UNRECORDED | MISSING) {
                    // Neither can log a call. Recording is tried every pass, and with
                    // brew missing we make every pass due so each one tries to start it.
                    calls(&api, "/health", requests(&api, "/health").len() + n + 1);
                } else {
                    brew.refreshed(&api, brew.called("update") + n);
                }
            };
            refusals(3);
            let worker = brew.next_worker(&api);
            assert!(
                worker.starts_with(&format!("{OLD} ")) && worker.contains("/loops/refresh/a/cm"),
                "{name}: {worker}"
            );
            refusals(2);
            let log = text(&runner.stop()).1;
            assert_eq!(count(&log, "keeping cm 0.30.0 ("), 1, "{name}: {log}");
            assert!(count(&log, "handing over") <= 1, "{name}: {log}");
            logging::has(&log, &["keeping cm 0.30.0 (", why, "next refresh"]);
            assert!(brew.lines("loops").is_empty(), "{name}: {log}");
            assert_eq!(brew.lines("workers"), [worker], "{name}");
            assert_eq!(requests(&api, "/starts").len(), 1, "{name}");
            assert_eq!(requests(&api, "/claims").len(), 1, "{name}");
        },
    );
}

#[test]
fn a_lock_met_now_and_then_is_logged_once_and_repeats_no_other_reason() {
    let brew = Brew::new();
    let lock = r#"
if [ -f "$P/free" ]; then rm "$P/free"; else
    touch "$P/free"
    echo "Error: Another \`brew update\` process is already running." >&2
    exit 1
fi"#;
    brew.flag("on-update", lock);
    let api = brew.serve(&[]);
    let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
    brew.refreshed(&api, 6);
    let log = text(&runner.stop()).1;
    assert_eq!(count(&log, "holds its lock"), 1, "{log}");
    assert_eq!(count(&log, "has 0.30.0, which is not newer"), 1, "{log}");
}

#[test]
fn a_client_the_live_api_refuses_is_taken_once_the_api_moves() {
    after_move(false)
}

#[test]
fn refresh_waits_for_the_matching_grant_format_even_with_identical_responses() {
    after_move(true)
}

fn after_move(format_only: bool) {
    let brew = Brew::new();
    brew.release(NEW, "");
    // The deployed API leaves out a property this cm requires.
    let mut deployed: Value = serde_json::from_str(DOCUMENT).unwrap();
    if format_only {
        deployed["x-cm-grants"]["format"] = json!(2);
    } else {
        let view = &mut deployed["components"]["schemas"]["StateView_ClaimView"];
        view["properties"].as_object_mut().unwrap().remove("launch");
        view["required"] = json!(["kind", "generation", "cut"]);
    }
    let moved = brew.rig.path("home/api-moved");
    let (stand_in, flag) = (brew.api(&[]), moved.clone());
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/openapi.json" if !flag.exists() => (200, deployed.to_string()),
        _ => stand_in(req),
    });
    let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
    calls(&api, "/openapi.json", 3);
    assert!(brew.lines("loops").is_empty());
    fs::write(&moved, "").unwrap();
    until(|| (brew.lines("loops").len() == 1).then_some(()));
    // A signal before the new process listens for it would kill it.
    calls(&api, "/health", requests(&api, "/health").len() + 1);
    let log = text(&runner.stop()).1;
    logging::has(
        &log,
        &[
            "keeping cm 0.30.0",
            "cm 0.31.0 is not fit to run",
            if format_only {
                "x-cm-grants.format"
            } else {
                "StateView_ClaimView: this cm requires `launch`"
            },
        ],
    );
    assert_eq!(count(&log, "keeping cm 0.30.0"), 1, "{log}");
    // The upgrade was done at the first try, so later ones only copied.
    assert_eq!(brew.called("upgrade"), 1);
}

#[test]
fn a_handoff_does_not_bring_the_next_refresh_forward() {
    let brew = Brew::new();
    brew.release(NEW, "");
    let api = brew.serve(&[]);
    let runner = brew.start(
        &api,
        &[("CM_REFRESH_MS", "600000")],
        &["--refresh-from-brew"],
    );
    until(|| (brew.lines("loops").len() == 1).then_some(()));
    calls(&api, "/health", requests(&api, "/health").len() + 3);
    runner.stop();
    assert_eq!(brew.called("update"), 1);
}

#[test]
fn a_loop_killed_between_the_copy_and_the_handoff_starts_again() {
    let brew = Brew::new();
    brew.script_old();
    let checking = r#"if [ "$1" = api ] && [ -f "$HOME/slow" ]; then touch "$HOME/checking"; sleep 5; exit 1; fi"#;
    brew.release(NEW, checking);
    fs::write(brew.rig.path("home/slow"), "").unwrap();
    let api = brew.serve(&[]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| brew.rig.path("home/checking").exists().then_some(()));
    let state = brew.rig.path("state/cm/demo/loops/refresh");
    // Unchecked, so it does not have the slot's name yet.
    assert!(state.join("b/cm.part").is_file() && !state.join("b/cm").exists());
    drop(runner);
    // A copy cut short, too.
    fs::write(state.join("b/cm.part"), "half").unwrap();
    fs::remove_file(brew.rig.path("home/slow")).unwrap();
    // The launcher's path now holds the new version, which this loop never ran.
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    let worker = brew.next_worker(&api);
    assert!(
        worker.starts_with(NEW) && worker.contains("/loops/refresh/b/cm"),
        "{worker}"
    );
    let log = text(&runner.stop()).1;
    logging::has(&log, &["taking cm 0.31.0 (", "after cm 0.30.0 ("]);
    logging::has(&log, &["running cm 0.31.0 ("]);
}

/// The launcher's path holds a release the loop refused, or never tried. A restart asks it the
/// same questions, goes back to the version that worked, and takes the release once it is fit.
#[test]
fn a_restart_checks_a_version_the_loop_has_not_run() {
    let refuse = r#"if [ "$1" = api ]; then echo "cm: it moved" >&2; exit 1; fi"#.to_owned();
    let gone = r#"case " $* " in *" run --loop "*) set -- "$@" --gone ;; esac"#.to_owned();
    let settings = on_check(r#"echo "cm: settings: no such key" >&2; exit 1"#);
    let unstartable = on_check(r#"chmod a-x "$0"; exit"#);
    let cases = [
        ("API", refuse, "cm api check: it moved"),
        ("settings", settings, "--check: settings: no such key"),
        (
            "argument",
            gone,
            "--check: unexpected argument '--gone' found",
        ),
        ("exec", unstartable, "cm 0.31.0 did not start"),
    ];
    each(
        &cases,
        |case| case.0,
        |(name, first, why)| {
            let brew = Brew::new();
            brew.script_old();
            let fixed = r#"[ -f "$HOME/fixed" ] || {"#;
            brew.release(NEW, &format!("{fixed}\n{first}\n}}"));
            let api = brew.serve(&[]);
            let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
            brew.refreshed(&api, 2);
            let log = text(&runner.stop()).1;
            assert_eq!(count(&log, "keeping cm 0.30.0 ("), 1, "{name}: {log}");

            let updates = brew.called("update");
            let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
            brew.refreshed(&api, updates + 2);
            let worker = brew.next_worker(&api);
            assert!(
                worker.starts_with(OLD) && worker.contains("/loops/refresh/a/cm"),
                "{name}: {worker}"
            );
            fs::write(brew.rig.path("home/fixed"), "").unwrap();
            until(|| {
                let loops = brew.lines("loops");
                let last = launch(loops.last().unwrap());
                (last.version == NEW && last.file.ends_with("b/cm")).then_some(())
            });
            calls(&api, "/health", requests(&api, "/health").len() + 1);
            let log = text(&runner.stop()).1;
            logging::has(&log, &["running cm 0.30.0 (", "/loops/refresh/a/cm"]);
            logging::has(&log, &["keeping cm 0.30.0 (", why, "next refresh"]);
            assert_eq!(count(&log, "keeping cm 0.30.0 ("), 1, "{name}: {log}");
            logging::has(&log, &["running cm 0.31.0 (", "/loops/refresh/b/cm"]);
        },
    );
}

/// Refused by the API check.
fn moved() -> String {
    let refuse = r#"if [ "$1" = api ]; then echo "cm: it moved" >&2; exit 1; fi"#;
    script(NEW, refuse)
}

fn a_refused_release_stays_refused_after(between: impl FnOnce(&Brew, &StandIn)) {
    stays_refused(&moved(), "cm api check: it moved", between);
}

/// The launcher's path holds `release`, which the loop refused for `why`, and `between` happens
/// before the loop is started from it again.
fn stays_refused(release: &str, why: &str, between: impl FnOnce(&Brew, &StandIn)) {
    let brew = Brew::new();
    brew.script_old();
    brew.release(NEW, "");
    tool(&brew.path("releases"), NEW, release);
    let state = brew.api(&[]);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/epochs/demo/cards/A" => {
            let mut view = expired_view(&json!("past"), 1);
            view["line"] = named::card("A", "build");
            (200, view.to_string())
        }
        "/health" => named::health("0.2.11"),
        _ => state(req),
    });
    let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
    brew.refreshed(&api, 2);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["keeping cm 0.30.0 (", why]);

    between(&brew, &api);

    let before = brew.lines("loops").len();
    let updates = brew.called("update");
    let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
    let worker = brew.next_worker(&api);
    brew.refreshed(&api, updates + 1);
    let log = text(&runner.stop()).1;
    assert!(worker.starts_with(OLD), "{worker}: {log}");
    logging::has(&log, &["running cm 0.30.0 ("]);
    logging::has(&log, &["keeping cm 0.30.0 (", why]);
    // The refresh after the restart refuses it for the same reason, which is not said again.
    assert_eq!(count(&log, "keeping cm "), 1, "{log}");
    assert_eq!(count(&log, "running cm "), 1, "{log}");
    // The launcher's process, then the version it went back to.
    let loops = &brew.lines("loops")[before..];
    assert_eq!(loops.len(), 2, "{loops:?}");
    assert_eq!(launch(&loops[1]).version, OLD, "{loops:?}");
}

#[test]
fn a_refused_release_stays_refused_after_a_loop_without_the_option() {
    a_refused_release_stays_refused_after(|brew, api| {
        let passes = requests(api, "/health").len();
        let runner = brew.start(api, &[], &[]);
        calls(api, "/health", passes + 2);
        runner.stop();
    });
}

#[test]
fn a_refused_release_stays_refused_after_a_named_run() {
    a_refused_release_stays_refused_after(|brew, api| {
        let log = text(&brew.start(api, &[], &["--card", "A"]).finish()).1;
        assert!(log.contains("nothing live under A"), "{log}");
    });
}

#[test]
fn a_refused_release_stays_refused_when_the_stopped_loops_process_id_is_in_use() {
    a_refused_release_stays_refused_after(|brew, _| {
        // Where a folder's owner was once kept, for each folder there is.
        for home in fs::read_dir(brew.rig.path("state/cm/demo/loops")).unwrap() {
            let home = home.unwrap().path();
            if home.is_dir() {
                fs::write(home.join("pid"), std::process::id().to_string()).unwrap();
            }
        }
    });
}

/// Each works otherwise, and passes the API check and `--check`.
#[test]
fn a_release_of_another_version_or_without_a_commit_stays_refused() {
    let uncommitted = r#"if [ "$1" = --version ]; then echo "cm 0.31.0 (no commit)"; exit; fi"#;
    let cases = [
        ("version", script("0.30.5", "")),
        ("commit", script(NEW, uncommitted)),
    ];
    each(
        &cases,
        |case| case.0,
        |(_, release)| {
            stays_refused(release, "expected 0.31.0 and a commit", |_, _| {});
        },
    );
}

/// Without the record nothing says which version to go back to, but one did work here, so the
/// release is still checked.
#[test]
fn a_refused_release_does_not_run_when_the_record_is_lost() {
    type Lose = fn(&Path);
    let losses: [(&str, Lose); 2] = [
        ("unreadable", |home| {
            fs::write(home.join("working.json"), "{").unwrap()
        }),
        ("file gone", |home| {
            fs::remove_file(home.join("a/cm")).unwrap()
        }),
    ];
    each(
        &losses,
        |case| case.0,
        |(_, lose)| {
            let brew = Brew::new();
            brew.script_old();
            let api = brew.serve(&[]);
            let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
            until(|| (brew.called("update") >= 1).then_some(()));
            runner.stop();
            lose(&brew.rig.path("state/cm/demo/loops/refresh"));

            brew.install(NEW, &moved());
            let out = brew.start(&api, &[], &["--refresh-from-brew"]).output();
            let log = text(&out).1;
            assert_eq!(out.status.code(), Some(1), "{log}");
            logging::has(&log, &["reading the last version that worked: "]);
            assert!(log.contains("cm api check: it moved"), "{log}");
            assert!(!log.contains(PASS_LINE), "{log}");

            brew.install(NEW, &script(NEW, ""));
            let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
            let worker = brew.next_worker(&api);
            assert!(worker.starts_with(NEW), "{worker}");
            runner.stop();
        },
    );
}

/// The loop's epoch is the default of the user's config, which names another one by the time a
/// release is checked: at a restart that goes back, then at a handoff.
#[test]
fn the_loop_keeps_the_epoch_it_started_with() {
    let brew = Brew::new();
    brew.script_old();
    let config = brew.rig.path("config/cm/config.toml");
    create(config.parent().unwrap());
    let api = brew.serve(&[]);
    let start = || {
        fs::write(&config, "epoch = 'demo'").unwrap();
        let mut command = brew.command(&api, &[]);
        command
            .env_remove("CM_EPOCH")
            .env("XDG_CONFIG_HOME", brew.rig.path("config"));
        let extra = ["--refresh-from-brew"];
        (brew.rig).run_with_settings(command, "1", "settings.toml", &extra)
    };
    let refuse = brew.rig.path("home/refuse");
    fs::write(&refuse, "").unwrap();
    let edit = r#"
if [ "$1" = api ]; then
    echo "epoch = 'other'" > "$XDG_CONFIG_HOME/cm/config.toml"
    if [ -f "$HOME/refuse" ]; then echo "cm: it moved" >&2; exit 1; fi
fi"#;
    let checks = record_checks();
    brew.release(NEW, &format!("{KNOWS_GONE}\n{edit}\n{checks}"));
    let runner = start();
    until(|| (brew.called("update") >= 2).then_some(()));
    runner.stop();

    let before = brew.lines("loops").len();
    let runner = start();
    let last = |version: &str, slot: &str| {
        let loops = brew.lines("loops");
        let last = launch(loops.last().unwrap());
        (last.version == version
            && last.file.ends_with(format!("demo/loops/refresh/{slot}/cm"))
            && last.args.starts_with(&["--epoch", "demo", "run", "--loop"]))
        .then_some(())
    };
    // The first loop also ended in a. Wait for this launcher and its fallback.
    until(|| (brew.lines("loops").len() == before + 2).then_some(()));
    last(OLD, "a").unwrap_or_else(|| panic!("{:?}", brew.lines("loops")));
    fs::remove_file(&refuse).unwrap();
    until(|| last(NEW, "b"));
    let worker = brew.next_worker(&api);
    assert!(worker.starts_with(NEW), "{worker}");
    // The worker can ask before the loop records its first completed pass.
    let refresh = brew.rig.path("state/cm/demo/loops/refresh");
    let working = until(|| {
        let bytes = fs::read(refresh.join("working.json")).unwrap();
        let working: Value = serde_json::from_slice(&bytes).unwrap();
        (working["version"] == NEW).then_some(working)
    });
    assert_eq!(
        working["cm"],
        json!(refresh.join("b/cm").canonicalize().unwrap())
    );
    let log = text(&runner.stop()).1;
    logging::has(&log, &["running cm 0.31.0 (", "/demo/loops/refresh/b/cm"]);
    let checks = brew.lines("start-checks");
    assert!(!checks.is_empty());
    for check in checks {
        assert!(
            launch(&check)
                .args
                .starts_with(&["--epoch", "demo", "run", "--loop"]),
            "{check}"
        );
    }

    // A release that refuses an argument goes back with the epoch too.
    let gone = r#"case " $* " in *" run --loop "*) set -- "$@" --gone ;; esac"#;
    brew.install("0.32.0", &script("0.32.0", gone));
    let before = brew.lines("loops").len();
    let passes = requests(&api, "/health").len();
    let runner = start();
    until(|| (brew.lines("loops").len() == before + 2).then_some(()));
    last(NEW, "b").unwrap_or_else(|| panic!("{:?}", brew.lines("loops")));
    // A signal before the new process listens for it would kill it.
    calls(&api, "/health", passes + 1);
    runner.stop();
    assert!(!brew.rig.path("state/cm/other").exists());
}

/// `--key` alone: the epoch, lane table and settings are the user's defaults, and those name
/// another epoch's by the time a release is checked. Its settings run the lane this loop pauses.
#[test]
fn the_loop_keeps_the_files_and_the_interval_it_started_with() {
    let brew = Brew::new();
    let rig = &brew.rig;
    let paused = default_harnesses() + "[lanes.build]\nceiling = 0\n";
    rig.settings(&paused);
    fs::write(rig.path("other.toml"), default_harnesses()).unwrap();
    let config = rig.path("config/cm");
    create(&config);
    let defaults = |epoch: &str, settings: &str| {
        let (lanes, settings) = (rig.path(LANES), rig.path(settings));
        format!("epoch = '{epoch}'\nlanes = {lanes:?}\nsettings = {settings:?}\n")
    };
    fs::write(config.join("other"), defaults("other", "other.toml")).unwrap();
    let edit = r#"if [ "$1" = api ]; then cp "$XDG_CONFIG_HOME/cm/other" "$XDG_CONFIG_HOME/cm/config.toml"; fi"#;
    let checks = record_checks();
    brew.release(NEW, &format!("{edit}\n{checks}"));
    let api = brew.serve(&["card-1"]);
    let start = || {
        fs::write(
            config.join("config.toml"),
            defaults("demo", "settings.toml"),
        )
        .unwrap();
        let mut command = brew.command(&api, &[]);
        command
            .env_remove("CM_EPOCH")
            .env("XDG_CONFIG_HOME", rig.path("config"))
            .args(["run", "--loop", "--refresh-from-brew", "--key"])
            .arg(&rig.key)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        Runner(Some(command.spawn().unwrap()))
    };
    let lanes = rig.path(LANES);
    let settings = rig.path("settings.toml");
    let kept = [
        "--epoch",
        "demo",
        "run",
        "--loop",
        "--refresh-from-brew",
        "--key",
        rig.key.to_str().unwrap(),
        "--every",
        "60",
        "--lanes",
        lanes.to_str().unwrap(),
        "--settings",
        settings.to_str().unwrap(),
    ];

    // One pass of the old version, the handoff at once after it, and one pass of the new.
    let runner = start();
    calls(&api, "/health", 2);
    // An interrupt after health can still stop the pass before it records the new copy.
    let refresh = rig.path("state/cm/demo/loops/refresh");
    let working = until(|| {
        let bytes = fs::read(refresh.join("working.json")).unwrap();
        let working: Value = serde_json::from_slice(&bytes).unwrap();
        (working["version"] == NEW).then_some(working)
    });
    let slot = refresh.join("b/cm").canonicalize().unwrap();
    assert_eq!(working["cm"], json!(slot));
    let log = text(&runner.stop()).1;
    let loops = brew.lines("loops");
    assert_eq!(launch(loops.last().unwrap()).args, kept);
    let checks = brew.lines("start-checks");
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert_eq!(launch(&checks[0]).args, [&kept[..], &["--check"]].concat());
    assert!(requests(&api, "/starts").is_empty(), "{log}");

    // A restart continues as the copy that worked, with the files it was started on.
    let before = loops.len();
    let runner = start();
    let pid = runner.0.as_ref().unwrap().id();
    // This process asks Homebrew only after its first pass, including the paused lane.
    brew.checked(pid, 0, 1);
    runner.stop();
    let loops = brew.lines("loops");
    assert_eq!(launch(loops.last().unwrap()).args, kept);
    assert!(requests(&api, "/starts").is_empty());

    // Two new launches (the installed cm and its working copy), but no new check.
    let restarted = &loops[before..];
    assert_eq!(restarted.len(), 2, "{loops:?}");
    assert!(
        restarted[1].starts_with(NEW) && restarted[1].contains(slot.to_str().unwrap()),
        "{loops:?}"
    );
    let checks = brew.lines("start-checks");
    assert_eq!(checks.len(), 1, "{checks:?}");
}

/// The first loop is as it was started, then as a handoff left it.
#[test]
fn a_second_refreshing_loop_is_refused_and_the_first_goes_on() {
    const REFUSED: &str = ": cm: another loop with --refresh-from-brew already runs for demo on \
        this machine: stop it first, or start this one without the option";
    for handoff in [false, true] {
        let brew = Brew::new();
        brew.script_old();
        if handoff {
            brew.release(NEW, "");
        }
        let api = brew.serve(&[]);
        // The first asks Homebrew once, so any later call is another loop's.
        let once = [("CM_REFRESH_MS", "600000")];
        let first = brew.start(&api, &once, &["--refresh-from-brew"]);
        // The launcher's process, its copy and the version handed over to.
        let own = 2 + usize::from(handoff);
        until(|| (brew.called("info") == 1 && brew.lines("loops").len() == own).then_some(()));
        calls(&api, "/health", requests(&api, "/health").len() + 2);
        let asked = brew.lines("brew/calls");

        let out = brew.start(&api, &[], &["--refresh-from-brew"]).output();
        assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
        let log = text(&out).1;
        assert!(log.contains(REFUSED), "{log}");
        assert!(!log.contains(PASS_LINE), "{log}");

        // A check takes no folder, so it is not refused.
        let check = ["--check", "--refresh-from-brew"];
        brew.start(&api, &[], &check).finish();

        // A release that refuses an argument does not go back to the version that works here.
        let gone = r#"case " $* " in *" run --loop "*) set -- "$@" --gone ;; esac"#;
        fs::write(
            brew.path("opt/cm/bin/cm"),
            format!("#!/bin/sh\n{}\n", script("0.32.0", gone)),
        )
        .unwrap();
        let out = brew.start(&api, &[], &["--refresh-from-brew"]).output();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert!(text(&out).1.contains("unexpected argument '--gone' found"));

        calls(&api, "/health", requests(&api, "/health").len() + 2);
        let log = text(&first.stop()).1;
        assert_eq!(brew.lines("brew/calls"), asked);
        // The two refused each started once, and nothing took their place.
        let loops = brew.lines("loops");
        assert_eq!(loops.len(), own + 2, "{loops:?}");
        assert_eq!(count(&log, "handing over"), usize::from(handoff), "{log}");
    }
}

#[test]
fn a_restart_is_accepted_while_a_worker_of_the_stopped_loop_runs() {
    let brew = Brew::new();
    fs::write(brew.rig.path("home/hold-worker"), "").unwrap();
    let api = brew.serve(&["card-1"]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    let claim = calls(&api, "/claims", 1)[0].json();
    let launch = claim["launch"].as_str().unwrap();
    let ready = brew
        .rig
        .path(&format!("trees.noindex/build/{launch}/worker-ready"));
    until(|| ready.exists().then_some(()));
    runner.stop();

    let updates = brew.called("update");
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| (brew.called("update") > updates).then_some(()));
    assert!(requests(&api, "/asks").is_empty(), "the worker still runs");
    fs::write(brew.rig.path("home/let-worker-finish"), "").unwrap();
    calls(&api, "/claim-card-1/asks", 1);
    runner.stop();
}

#[test]
fn a_restart_on_the_version_that_worked_keeps_its_file() {
    let brew = Brew::new();
    brew.script_old();
    let api = brew.serve(&[]);
    let slot = brew.rig.path("state/cm/demo/loops/refresh/a/cm");
    let files = [0, 1].map(|_| {
        let updates = brew.called("update");
        let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
        until(|| (brew.called("update") > updates).then_some(()));
        let file = fs::metadata(&slot).unwrap().ino();
        runner.stop();
        file
    });
    // A session that outlived the first loop has this folder on its PATH.
    assert_eq!(files[0], files[1]);
}

#[test]
fn an_interrupt_ends_a_restart_that_is_checking() {
    let brew = Brew::new();
    brew.script_old();
    let api = brew.serve(&[]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| (brew.called("update") >= 1).then_some(()));
    runner.stop();
    let slow = r#"if [ "$1" = api ]; then touch "$HOME/checking"; exec sleep 20; fi"#;
    brew.install(NEW, &script(NEW, slow));
    let passes = requests(&api, "/health").len();
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| brew.rig.path("home/checking").exists().then_some(()));
    let log = text(&runner.stop()).1;
    assert!(!log.contains("keeping cm"), "{log}");
    assert_eq!(requests(&api, "/health").len(), passes);
}

#[test]
fn a_start_can_be_checked_and_writes_nothing() {
    let brew = Brew::new();
    let api = brew.serve(&["card-1"]);
    let check = |extra: &[&str]| {
        let out = brew
            .start(&api, &[], &[&["--check"], extra].concat())
            .output();
        (out.status.code(), text(&out))
    };
    let before = fs::read_dir(brew.rig.dir.path()).unwrap().count();
    for extra in [&[][..], &["--refresh-from-brew"]] {
        let (code, (out, err)) = check(extra);
        assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
        assert!(out.contains("this cm can start the loop"), "{out}");
    }
    let (code, (_, err)) = check(&["--card", "card-1"]);
    assert_eq!(code, Some(2), "{err}");
    // A ceiling of zero is a pause, and a lane paused here can be another loop's, on a harness
    // these settings don't have.
    let table = |kit| {
        [
            ("build", kit, "model-a", "high"),
            ("other", "none", "model-x", "high"),
        ]
    };
    brew.rig.lane_table(&table("codex-exec"), &[]);
    let paused = brew.rig.lane_settings("other", "ceiling = 0");
    for run in ["", "[run]\nceiling = 0\n"] {
        let harnesses = default_harnesses();
        brew.rig.settings(&format!("{run}{harnesses}{paused}"));
        let (code, (_, err)) = check(&[]);
        assert_eq!(code, Some(0), "{err}");
    }
    // Everything wrong is said together, of a lane with a table and one without.
    let mut lanes = table("renamed").to_vec();
    lanes.push(("bare", "none", "model-a", "high"));
    brew.rig.lane_table(&lanes, &[]);
    let lane = brew.rig.lane_settings("build", "ceiling = -1") + &paused;
    let telemetry =
        "[telemetry]\ntraces_endpoint = \"http://127.0.0.1:9\"\nheaders_file = \"none\"";
    let adjudicate = "[adjudicate.epochs.demo]\nharness = \"codex-exec\"\nmodel = \"model-a\"\neffort = \"high\"";
    let harnesses = default_harnesses();
    brew.rig.settings(&format!(
        "{harnesses}{lane}\n{telemetry}\n{adjudicate}\n[release.app]\nrenamed = 1\n"
    ));
    fs::write(&brew.rig.key, "no key").unwrap();
    let (code, (_, err)) = check(&["--refresh-from-brew"]);
    assert_eq!(code, Some(1), "{err}");
    for why in [
        "cm: key: ",
        "[telemetry] headers_file ",
        "release: [release.app]: unknown field `renamed`",
        "lane build: ",
        "lane bare: ",
        "invalid ceiling -1",
        "adjudicate: no skill in [adjudicate]",
    ] {
        assert!(err.contains(why), "{why} in {err}");
    }
    assert!(!err.contains("other"), "{err}");
    assert!(api.requests().is_empty());
    assert!(brew.lines("brew/calls").is_empty());
    assert_eq!(fs::read_dir(brew.rig.dir.path()).unwrap().count(), before);
}

#[test]
fn an_interrupt_stops_homebrew_and_ends_the_loop() {
    let brew = Brew::new();
    brew.release(NEW, "");
    // Short sleeps: a shell runs its trap once the command it waits for ends, and one that is
    // just starting can miss the signal. macOS's `sh` can miss it in `wait` too.
    brew.flag(
        "on-update",
        r#"
        trap 'touch "$HOME/stopped"; exit 1' TERM
        touch "$HOME/updating"
        for i in $(seq 1 300); do sleep .05; done
    "#,
    );
    let api = brew.serve(&[]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| brew.rig.path("home/updating").exists().then_some(()));
    let log = text(&runner.stop()).1;
    assert!(brew.rig.path("home/stopped").exists(), "{log}");
    assert!(!log.contains("keeping cm"), "{log}");
    assert!(brew.lines("loops").is_empty());
    assert_eq!(requests(&api, "/health").len(), 1);
}

/// The signal stops Homebrew too, and the loop sees its worker through on its own version.
#[test]
fn a_drain_stops_homebrew_and_hands_nothing_over() {
    let brew = Brew::new();
    drain::hold_workers(&brew.rig);
    let api = brew.serve(&["card-1"]);
    let slow = r#"
        touch "$HOME/updating"
        while [ ! -f "$HOME/go-on" ]; do sleep .05; done
    "#;
    brew.flag("on-update", slow);
    brew.release(NEW, "");
    let mut runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    drain::held(&brew.rig, &api);
    until(|| brew.rig.path("home/updating").exists().then_some(()));
    drain::drain(&runner, &api);
    fs::write(brew.rig.path("home/go-on"), "").unwrap();
    drain::more_passes(&api, 2);
    assert!(runner.running());
    drain::let_go(&brew.rig);
    let log = text(&runner.finish()).1;
    assert_eq!(brew.called("update"), 1, "{log}");
    assert!(brew.lines("loops").is_empty(), "{log}");
    assert_eq!(count(&log, "drained"), 1, "{log}");
    assert_eq!(count(&log, "keeping cm"), 0, "{log}");
}

/// A handoff keeps the process and so its children: the version that took over waits for a
/// worker the one before it started, and reaps it.
#[test]
fn a_drain_waits_for_a_worker_from_before_the_handoff() {
    for waits in [false, true] {
        let brew = Brew::new();
        drain::hold_workers(&brew.rig);
        let api = brew.serve(&["card-1"]);
        let mut runner = brew.start(&api, &[], &["--refresh-from-brew"]);
        drain::held(&brew.rig, &api);
        brew.release(NEW, "");
        until(|| (brew.lines("loops").len() == 1).then_some(()));
        drain::more_passes(&api, 1);
        // Behind a motorcade the loop makes no pass, and still sees the worker end.
        let lock = waits.then(|| {
            let lock = fs::File::open(brew.rig.path("state/cm/demo/passes.lock")).unwrap();
            lock.lock().unwrap();
            lock
        });
        runner.signal("TERM");
        thread::sleep(Duration::from_millis(1500));
        assert!(runner.running());
        drain::let_go(&brew.rig);
        let log = text(&runner.finish()).1;
        drop(lock);
        assert_eq!(count(&log, "drained"), 1, "{log}");
        assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
    }
}

#[test]
fn without_the_option_the_loop_and_its_workers_keep_their_version() {
    let brew = Brew::new();
    let api = brew.serve(&[]);
    let runner = brew.start(&api, &[], &[]);
    calls(&api, "/health", 1);
    // Someone upgrades Homebrew's cm under the loop, and cleans up.
    fs::remove_dir_all(brew.path("Cellar/cm/0.30.0")).unwrap();
    tool(&brew.path("Cellar/cm/0.30.0/bin"), "cm", "exit 9");
    let worker = brew.next_worker(&api);
    assert!(
        worker.starts_with(OLD) && worker.contains("/loops/0/a/cm"),
        "{worker}"
    );
    let log = text(&runner.stop()).1;
    assert!(brew.lines("brew/calls").is_empty());
    assert!(!log.contains("keeping cm"), "{log}");
}

#[test]
fn reload_from_is_refused_by_name() {
    let brew = Brew::new();
    let api = brew.serve(&[]);
    for args in [&["--reload-from", "checkout"][..], &["--reload-from"]] {
        let out = brew.start(&api, &[], args).output();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        let refused = text(&out).1;
        assert!(
            refused.contains("--refresh-from-brew replaces --reload-from"),
            "{refused}"
        );
    }
    assert!(api.requests().is_empty());
}

#[cfg(debug_assertions)]
#[test]
fn upgrades_resume_short_sweeps_and_delete_oldest_first() {
    let brew = Brew::new();
    let rig = &brew.rig;
    let mut service = rig.basic(vec![]);
    let names = ["zulu", "middle", "alpha", "recent"];
    let trees = names.map(|name| {
        let tree = cleanup::claim_clone(rig, &mut service, "build", name);
        fs::write(tree.join(".git/info/exclude"), "cache/\n.cm/\n").unwrap();
        tree
    });
    let recent = fs::File::open(rig.path("logs/build/recent.log")).unwrap();
    recent.try_lock().unwrap();
    let api = cleanup::serve(service);
    fs::rename(rig.path("bin/git"), rig.path("bin/real-git")).unwrap();
    tool(
        &rig.path("bin"),
        "git",
        r#"
case " $* " in
    *" clean -dfqX "*) basename "$2" >> "$HOME/cleans"; sleep "$CM_TEST_SWEEP_SECONDS" ;;
    *" ls-remote --refs "*)
        if [ -f trees.noindex/build/recent/cache/output ]; then echo early >> "$HOME/origins"; fi
        basename "$2" >> "$HOME/origins" ;;
esac
exec real-git "$@"
"#,
    );
    // Let each version finish exactly one sweep before replacing it.
    brew.flag(
        "on-update",
        r#"
while [ ! -f "$P/go-$CM_RUN_VERSION" ] && [ -d "$HOME" ]; do sleep .05; done
"#,
    );
    let runner = brew.start(
        &api,
        &[("CM_TEST_SWEEP_SECONDS", "1"), ("CM_REFRESH_MS", "0")],
        &["--refresh-from-brew"],
    );
    for (i, (from, to)) in [(OLD, NEW), (NEW, "0.32.0"), ("0.32.0", "0.33.0")]
        .into_iter()
        .enumerate()
    {
        until(|| (brew.called("update") == i + 1).then_some(()));
        cleanup::wait_for_lock(rig, "cleanup.lock");
        assert_eq!(brew.lines("cleans").len(), i + 1);
        assert!(brew.lines("origins").is_empty());
        if i == 2 {
            assert!(trees[3].join("cache/output").exists());
            recent.unlock().unwrap();
        }
        brew.release(to, "");
        brew.flag(&format!("go-{from}"), "");
    }
    until(|| (brew.called("update") == 4).then_some(()));
    cleanup::wait_for_lock(rig, "cleanup.lock");
    let cleans = brew.lines("cleans");
    let origins = brew.lines("origins");
    assert_eq!(cleans, names, "origin visits: {origins:?}");
    brew.flag("go-0.33.0", "");
    until(|| {
        trees
            .iter()
            .all(|tree| !tree.join(".git").exists())
            .then_some(())
    });
    cleanup::wait_for_lock(rig, "cleanup.lock");
    let log = text(&runner.stop()).1;
    assert_eq!(brew.lines("cleans"), names, "{log}");
    // A pass during the final checks can require a second proof. Each worker
    // must get its first turn before any worker gets a retry.
    let origins = brew.lines("origins");
    assert!(
        origins.starts_with(&names.map(String::from)),
        "{origins:?}: {log}"
    );
    assert!(
        origins.iter().all(|name| names.contains(&name.as_str())),
        "{origins:?}"
    );
    for tree in trees {
        assert_eq!(fs::read_dir(&tree).unwrap().count(), 1);
        assert!(tree.join(".cm/claim.json").is_file());
        assert_eq!(
            fs::read_to_string(tree.join(".cm/packet.md")).unwrap(),
            "packet"
        );
    }
}

fn held_sweep(brew: &Brew) -> (StandIn, PathBuf) {
    let rig = &brew.rig;
    let mut service = rig.basic(vec![]);
    let done = cleanup::claim_clone(rig, &mut service, "build", "done");
    fs::write(done.join(".git/info/exclude"), "cache/\n.cm/\n").unwrap();
    let api = cleanup::serve(service);
    fs::rename(rig.path("bin/git"), rig.path("bin/real-git")).unwrap();
    tool(
        &rig.path("bin"),
        "git",
        &format!("{}\nexec real-git \"$@\"", cleanup::HOLD_ORIGIN),
    );
    brew.flag(
        "on-update",
        r#"while [ ! -s "$HOME/checks" ] && [ -d "$HOME" ]; do sleep .05; done"#,
    );
    (api, done)
}

#[test]
fn failed_handover_retries_an_interrupted_nested_checkout() {
    let brew = Brew::new();
    let rig = &brew.rig;
    let (api, done) = held_sweep(&brew);
    let nested = done.join(".cm/inner");
    cleanup::clone_at(rig, &nested);
    fs::write(nested.join(".git/info/exclude"), "cache/\n").unwrap();
    brew.release(
        NEW,
        &on_check(r#"chmod a-x "$0"; touch "$HOME/checked"; exit"#),
    );
    let runner = brew.start(
        &api,
        &[("CM_REFRESH_MS", "60000")],
        &["--refresh-from-brew"],
    );
    until(|| rig.path("home/checked").is_file().then_some(()));
    thread::sleep(Duration::from_secs(1));
    let outer = "trees.noindex/build/done";
    let inner = "trees.noindex/build/done/.cm/inner";
    assert_eq!(brew.lines("check-paths"), [outer]);
    fs::write(rig.path("home/continue"), "").unwrap();
    until(|| (!done.join(".git").exists() && !nested.exists()).then_some(()));
    cleanup::swept(rig);
    let log = text(&runner.stop()).1;
    assert!(log.contains("cm 0.31.0 did not start"), "{log}");
    // A pass during the final checks can invalidate a whole pair of proofs.
    let paths = brew.lines("check-paths");
    assert!(paths.len() >= 3, "{paths:?}: {log}");
    for pair in paths[1..].chunks(2) {
        assert_eq!(pair, [outer, inner], "{paths:?}: {log}");
    }
    assert!(!done.join(".git").exists() && !nested.exists(), "{log}");
}

#[test]
fn a_handover_rechecks_a_changed_checkout_and_a_restart_revisits_it() {
    let brew = Brew::new();
    let rig = &brew.rig;
    let (api, done) = held_sweep(&brew);
    brew.release(
        NEW,
        r#"
case " $* " in
    *" --check "*) touch "$HOME/checked" ;;
    *" run --loop "*) echo changed > trees.noindex/build/done/source ;;
esac
"#,
    );
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| rig.path("home/checked").is_file().then_some(()));
    thread::sleep(Duration::from_secs(1));
    fs::write(rig.path("home/continue"), "").unwrap();
    calls(&api, "/cards/done", 2);
    cleanup::wait_for_lock(rig, "cleanup.lock");
    // Carry the retention decision through another upgrade, then start afresh
    // through the same saved slot.
    brew.release("0.32.0", "");
    until(|| {
        brew.lines("loops")
            .iter()
            .any(|line| line.starts_with("0.32.0"))
            .then_some(())
    });
    brew.checked(
        runner.0.as_ref().unwrap().id(),
        brew.lines("brew/checks").len(),
        1,
    );
    let log = text(&runner.stop()).1;
    assert!(log.contains("uncommitted changes"), "{log}");
    assert_eq!(requests(&api, "/cards/done").len(), 2, "{log}");
    assert_eq!(brew.lines("checks").len(), 1);
    assert_eq!(
        fs::read_to_string(done.join("source")).unwrap(),
        "changed\n"
    );

    sh(&done, &["restore", "source"]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| (!done.join(".git").exists()).then_some(()));
    runner.stop();
    assert!(done.join(".cm/packet.md").exists());
}

#[test]
fn handover_waits_for_the_sweeps_git_process() {
    let brew = Brew::new();
    let rig = &brew.rig;
    let (api, done) = held_sweep(&brew);
    brew.release(
        NEW,
        r#"
case " $* " in
    *" --check "*) touch "$HOME/checked" ;;
    *" run --loop "*)
        if kill -0 "$(head -1 "$HOME/checks")" 2>/dev/null; then touch "$HOME/orphan"; fi
        cp "$HOME/checks" "$HOME/checks-at-handover" ;;
esac
"#,
    );
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| rig.path("home/checked").is_file().then_some(()));
    thread::sleep(Duration::from_secs(1));
    assert!(brew.lines("loops").is_empty());
    let held = brew.lines("checks");
    assert_eq!(held.len(), 1, "{held:?}");
    fs::write(rig.path("home/continue"), "").unwrap();
    until(|| (brew.lines("loops").len() == 1 && !done.join(".git").exists()).then_some(()));
    let log = text(&runner.stop()).1;
    assert_eq!(brew.lines("loops").len(), 1, "{log}");
    assert!(!rig.path("home/orphan").exists(), "{log}");
    assert_eq!(brew.lines("checks-at-handover"), held, "{log}");
    // A pass during the final checks can make the new loop check origin again.
    let checks = brew.lines("checks");
    assert!(checks.len() > held.len(), "{checks:?}: {log}");
    assert_eq!(
        brew.lines("check-paths"),
        vec!["trees.noindex/build/done"; checks.len()],
        "{log}"
    );
}

#[test]
fn handover_reaps_release_reads_and_joins_dispatches() {
    for path in ["tips", "write"] {
        let brew = Brew::new();
        let rig = &brew.rig;
        let (forge, head) = release::due(rig);
        let hold = forge.hold(path);
        let api = brew.serve(&[]);
        brew.flag(
            "on-update",
            &format!(
                r#"while [ ! -s "$HOME/gh/{path}.held" ] && [ -d "$HOME" ]; do sleep .05; done"#
            ),
        );
        brew.release(
            NEW,
            &format!(
                r#"
case " $* " in
    *" --check "*) touch "$HOME/checked" ;;
    *" run --loop "*)
        if kill -0 "$(cat "$HOME/gh/{path}.held")" 2>/dev/null; then touch "$HOME/orphan"; fi
        rm -f "$HOME/gh/{path}.hold" ;;
esac
"#
            ),
        );
        let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
        until(|| rig.path("home/checked").is_file().then_some(()));
        if path == "write" {
            thread::sleep(Duration::from_secs(1));
            assert!(brew.lines("loops").is_empty());
            hold.release();
        }
        until(|| (brew.lines("loops").len() == 1).then_some(()));
        calls(&api, FACTS, 2);
        let log = text(&runner.stop()).1;
        assert!(!rig.path("home/orphan").exists(), "{log}");
        assert_eq!(
            release::writes(rig),
            [release::publish_dispatch(&head)],
            "{log}"
        );
    }
}

#[test]
fn handover_waits_until_the_paid_turn_is_recorded() {
    let brew = Brew::new();
    let rig = &brew.rig;
    let api = release::deploy_for_handover(rig);
    let held = api.hold(1, |req| req.path == "/webhooks/check");
    let runner = brew.start(&api, QUICK, &["--refresh-from-brew"]);
    calls(&api, "/webhooks/check", 1);
    brew.release(NEW, &on_check(r#"touch "$HOME/checked""#));
    until(|| rig.path("home/checked").is_file().then_some(()));
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 3);
    assert!(brew.lines("loops").is_empty());
    let part = rig.path("state/cm/demo/deploy.part");
    until(|| fs::create_dir(&part).ok());
    drop(held);
    calls(&api, FACTS, requests(&api, FACTS).len() + 6);
    assert!(brew.lines("loops").is_empty());
    fs::remove_dir(part).unwrap();
    until(|| (brew.lines("loops").len() == 1).then_some(()));
    calls(&api, FACTS, requests(&api, FACTS).len() + 6);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/webhooks/check").len(), 1, "{log}");
    assert!(log.contains("deployed v0.123.0"), "{log}");
}
