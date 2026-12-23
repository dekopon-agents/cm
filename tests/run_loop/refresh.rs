//! `--refresh-from-brew`, on the real loop with a stand-in Homebrew in its own prefix.

use super::*;

const OLD: &str = "0.30.0";
const NEW: &str = "0.31.0";
const COMMIT: &str = "1111111111111111111111111111111111111111";

/// The prefix is `$HOME/brew`. `released` is what the tap's origin has, `formula` what the
/// last `brew update` brought. Upgrades take one lock and refuse to wait, as Homebrew does.
const BREW: &str = r#"
set -eu
P="$HOME/brew"
echo "$*" >> "$P/calls"
[ "$HOMEBREW_NO_AUTO_UPDATE$HOMEBREW_NO_INSTALL_CLEANUP$HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK" = 111 ]
case "$*" in
"update --quiet")
    if [ -f "$P/on-update" ]; then . "$P/on-update"; fi
    if ! mkdir "$P/update-lock" 2>/dev/null; then
        echo "Error: Another \`brew update\` process is already running." >&2
        exit 1
    fi
    cp "$P/released" "$P/formula.new"
    mv "$P/formula.new" "$P/formula"
    rmdir "$P/update-lock"
    ;;
"info --json=v2 --formula dekopon-agents/tap/cm")
    stable=$(cat "$P/formula")
    installed='{}' pinned=false outdated=true
    if [ -f "$P/foreign" ]; then installed=; fi
    if [ -f "$P/pinned" ]; then pinned=true; fi
    if [ -d "$P/Cellar/cm/$stable" ]; then outdated=false; fi
    printf '{"formulae":[{"versions":{"stable":"%s"},"installed":[%s],"pinned":%s,"outdated":%s}],"casks":[]}\n' \
        "$stable" "$installed" "$pinned" "$outdated"
    ;;
"upgrade --formula dekopon-agents/tap/cm")
    if ! mkdir "$P/lock" 2>/dev/null; then
        echo "Error: A \`brew upgrade\` process has already locked $P/Cellar/cm." >&2
        exit 1
    fi
    sleep .5
    version=$(cat "$P/formula")
    mkdir -p "$P/Cellar/cm/$version/bin"
    cp "$P/releases/$version" "$P/Cellar/cm/$version/bin/cm"
    ln -sfn "../Cellar/cm/$version" "$P/opt/cm"
    echo "$version" >> "$P/upgrades"
    rmdir "$P/lock"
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

/// Runs before the rig's harness: the version and the file of the cm that started it.
const RECORD: &str = r#"
printf '%s %s\n' "$CM_RUN_VERSION" "$(ps -ww -o command= -p "$PPID")" >> "$HOME/workers"
"#;

struct Brew {
    rig: Rig,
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
            second: rig.path("home/second"),
            rig,
        };
        for dir in ["Cellar/cm/0.30.0/bin", "opt", "releases"] {
            create(&brew.path(dir));
        }
        let installed = brew.path("Cellar/cm/0.30.0/bin/cm");
        copy_executable(Path::new(env!("CARGO_BIN_EXE_cm")), &installed);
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
        let script = format!(
            r#"{first}
if [ "$1" = --version ]; then echo "cm {version} (commit {COMMIT})"; exit; fi
export CM_RUN_VERSION={version}
case " $* " in *" run --loop "*) echo "{version} $$ $0 $*" >> "$HOME/loops" ;; esac
exec "$TEST_CM" "$@""#
        );
        tool(&self.path("releases"), version, &script);
        self.flag("released", version);
    }

    fn start(&self, api: &StandIn, env: &[(&str, &str)], extra: &[&str]) -> Runner {
        let mut command = self.rig.command(api, &self.path("opt/cm/bin/cm"));
        // Never this machine's own Homebrew, even where a test takes the stand-in away.
        let path = std::env::var_os("PATH").unwrap();
        let path = std::env::split_paths(&path).filter(|dir| !dir.join("brew").exists());
        let path = std::env::join_paths([self.rig.path("bin")].into_iter().chain(path)).unwrap();
        command
            .env("PATH", path)
            .env("TEST_CM", env!("CARGO_BIN_EXE_cm"))
            .env("CM_RUN_VERSION", OLD)
            .env("CM_REFRESH_MS", "200")
            .envs(env.iter().copied());
        self.rig.run_with_args(command, "1", extra)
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

fn count(log: &str, text: &str) -> usize {
    log.matches(text).count()
}

#[test]
fn two_loops_take_one_upgrade_and_then_stay() {
    let brew = Brew::new();
    let api = brew.serve(&[]);
    let runners = [0, 1].map(|_| brew.start(&api, &[], &["--refresh-from-brew"]));
    until(|| (brew.called("update") >= 4).then_some(()));
    assert!(brew.lines("loops").is_empty());
    brew.release(NEW, "");
    until(|| (brew.lines("loops").len() == 2).then_some(()));
    let updates = brew.called("update");
    until(|| (brew.called("update") >= updates + 6).then_some(()));
    let pids = runners.each_ref().map(|r| r.0.as_ref().unwrap().id());
    let logs = runners.map(|runner| text(&runner.stop()).1);

    let loops = brew.lines("loops");
    assert_eq!(loops.len(), 2, "{loops:?}");
    assert_eq!(brew.lines("brew/upgrades"), [NEW]);
    let mut homes = BTreeSet::new();
    for (pid, log) in pids.iter().zip(&logs) {
        let line = loops
            .iter()
            .find(|line| line.starts_with(&format!("{NEW} {pid} ")))
            .unwrap_or_else(|| panic!("{pid} in {loops:?}"));
        let slot = line.split(' ').nth(2).unwrap();
        let home = slot.strip_suffix("/b/cm").expect(slot);
        homes.insert(home.to_owned());
        let key = brew.rig.key.display();
        assert!(
            line.ends_with(&format!(
                "--epoch demo run --loop --every 1 --key {key} --lanes lanes.toml \
                 --settings settings.toml --refresh-from-brew"
            )),
            "{line}"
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
    assert_eq!(homes.len(), 2, "each loop has its own folder: {homes:?}");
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
        "trees/build/{}/worker-ready",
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
        first.starts_with(OLD) && first.contains("/loops/0/a/cm"),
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
            |brew| brew.release(NEW, r#"if [ "$1" = api ]; then rm "$0"; exit; fi"#),
            &[],
            "did not start",
        ),
        (
            "missing brew",
            |brew| fs::remove_file(brew.rig.path("bin/brew")).unwrap(),
            &[],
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
                create(&brew.path("lock"));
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
            &[("CM_BREW_MS", "300")],
            "brew update --quiet",
        ),
    ];
    thread::scope(|scope| {
        for (name, set, env, why) in cases {
            scope.spawn(move || {
                let brew = Brew::new();
                set(&brew);
                let api = brew.serve(&[]);
                let runner = brew.start(&api, env, &["--refresh-from-brew"]);
                calls(&api, "/health", 4);
                let worker = brew.next_worker(&api);
                assert!(
                    worker.starts_with(OLD) && worker.contains("/loops/0/a/cm"),
                    "{name}: {worker}"
                );
                calls(&api, "/health", requests(&api, "/health").len() + 2);
                let log = text(&runner.stop()).1;
                assert_eq!(count(&log, "keeping cm 0.30.0 ("), 1, "{name}: {log}");
                logging::has(&log, &["keeping cm 0.30.0 (", why, "next refresh"]);
                assert!(brew.lines("loops").is_empty(), "{name}: {log}");
                assert_eq!(requests(&api, "/starts").len(), 1, "{name}");
                assert_eq!(requests(&api, "/claims").len(), 1, "{name}");
            });
        }
    });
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
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| (brew.called("update") >= 6).then_some(()));
    let log = text(&runner.stop()).1;
    assert_eq!(count(&log, "holds its lock"), 1, "{log}");
    assert_eq!(count(&log, "has 0.30.0, which is not newer"), 1, "{log}");
}

#[test]
fn a_client_the_live_api_refuses_is_taken_once_the_api_moves() {
    let brew = Brew::new();
    brew.release(NEW, "");
    // The deployed API leaves out a property this cm requires.
    let mut deployed: Value = serde_json::from_str(DOCUMENT).unwrap();
    let view = &mut deployed["components"]["schemas"]["StateView_ClaimView"];
    view["properties"].as_object_mut().unwrap().remove("launch");
    view["required"] = json!(["kind", "generation", "cut"]);
    let moved = brew.rig.path("home/api-moved");
    let (stand_in, flag) = (brew.api(&[]), moved.clone());
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/openapi.json" if !flag.exists() => (200, deployed.to_string()),
        _ => stand_in(req),
    });
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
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
            "cm 0.31.0 from dekopon-agents/tap/cm is not fit to run",
            "StateView_ClaimView: this cm requires `launch`",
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
    brew.release(
        NEW,
        r#"if [ "$1" = api ] && [ ! -f "$HOME/killed" ]; then touch "$HOME/checking"; sleep 5; exit 1; fi"#,
    );
    let api = brew.serve(&[]);
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    until(|| brew.rig.path("home/checking").exists().then_some(()));
    let state = brew.rig.path("state/cm/demo/loops/0");
    assert!(state.join("b/cm").is_file());
    drop(runner);
    // A copy cut short, too.
    fs::write(state.join("a/cm.part"), "half").unwrap();
    fs::write(brew.rig.path("home/killed"), "").unwrap();
    // The launcher's path now holds the new version.
    let runner = brew.start(&api, &[], &["--refresh-from-brew"]);
    let worker = brew.next_worker(&api);
    assert!(
        worker.starts_with(NEW) && worker.contains("/loops/0/a/cm"),
        "{worker}"
    );
    let log = text(&runner.stop()).1;
    logging::has(&log, &["running cm 0.31.0 ("]);
    assert!(!log.contains("handing over"), "{log}");
}

#[test]
fn an_interrupt_stops_homebrew_and_ends_the_loop() {
    let brew = Brew::new();
    brew.release(NEW, "");
    brew.flag(
        "on-update",
        r#"trap 'touch "$HOME/stopped"; exit 1' TERM; touch "$HOME/updating"; sleep 20 & wait"#,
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
