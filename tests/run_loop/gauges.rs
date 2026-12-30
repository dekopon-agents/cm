use super::*;
use time::OffsetDateTime;

const CODEX_ARGS: &str = "usage --provider codex --json | none";

impl Rig {
    pub(super) fn profiles(&self, profiles: &[(&str, &str)]) {
        let mut lanes = vec![("build", "codex-exec", "model-a", "high")];
        lanes.extend(
            profiles
                .iter()
                .map(|&(lane, _)| (lane, "claude-print", "claude-model-b", "low")),
        );
        self.configure(&lanes);
        let mut settings = default_harnesses();
        settings.push_str(&self.lane_settings("build", ""));
        for &(lane, profile) in profiles {
            create(&self.path(&format!("home/.claude-{profile}")));
            settings.push_str(&self.lane_settings(lane, ""));
        }
        self.settings(&settings);
    }

    fn gauge(&self, account: &str, used: f64, reset: Option<&str>) {
        let mut weekly = json!({ "usedPercent": used, "windowMinutes": 10080 });
        if let Some(reset) = reset {
            weekly["resetsAt"] = json!(reset);
        }
        // The primary window and a second provider element are decoys.
        let stdout = json!([
            { "usage": { "primary": {"usedPercent": 100}, "secondary": weekly } },
            { "usage": { "secondary": {"usedPercent": 100} } }
        ]);
        fs::write(
            self.path(&format!("home/gauge-{account}.json")),
            stdout.to_string(),
        )
        .unwrap();
    }

    fn gauge_calls(&self) -> Vec<String> {
        match fs::read_to_string(self.path("home/gauge-calls")) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("{error}"),
        }
    }

    fn claude_args(&self, profile: &str) -> String {
        format!(
            "usage --provider claude --source cli --json | {}",
            self.path(&format!("home/.claude-{profile}")).display()
        )
    }
}

fn wall_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub(super) fn stamp(seconds: u64) -> String {
    let date = OffsetDateTime::from_unix_timestamp(seconds.try_into().unwrap()).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
    )
}

fn owner_notes(log: &str) -> Vec<&str> {
    run_lines(log)
        .filter(|line| line.starts_with("cm run: owner note:"))
        .collect()
}

fn start_lanes(api: &StandIn) -> Vec<String> {
    requests(api, "/starts")
        .iter()
        .map(|req| req.path.split('/').nth(5).unwrap().to_owned())
        .collect()
}

fn hold_lines(stderr: &str, account: &str) -> Vec<String> {
    let marker = format!(" held ({account} weekly gauge:");
    stderr
        .lines()
        .filter(|line| line.contains(&marker))
        .map(str::to_owned)
        .collect()
}

fn two_passes_with_demand(api: Api, before_answer: impl Fn(&Request) + Send + 'static) -> StandIn {
    // A slow worker or test thread may let the loop reach another pass before stop().
    let demands = Cell::new(0);
    StandIn::start(move |req, _| {
        if req.path == DEMAND {
            demands.set(demands.get() + 1);
            if demands.get() > 2 {
                return (200, json!({"lanes": []}).to_string());
            }
        }
        before_answer(req);
        api.answer(req)
    })
}

fn lane_demand(name: &str, count: u32) -> Value {
    let cards: Vec<_> = (1..=count).map(|n| format!("{name}-{n}")).collect();
    lane(
        name,
        &cards.iter().map(String::as_str).collect::<Vec<_>>(),
        count,
        0,
    )
}

// Install the FIFO before releasing the previous response. The writer can
// open only once the loop is reading the token for its next start.
pub(super) fn during_client_setup(rig: &Rig, release: mpsc::Sender<()>, action: impl FnOnce()) {
    use rustix::fs::{Mode, OFlags, open};
    use std::io::Write;

    let token = rig.path("tokens/demo/@run.jwt");
    let saved = token.with_extension("saved");
    fs::rename(&token, &saved).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&token)
            .status()
            .unwrap()
            .success()
    );
    release.send(()).unwrap();
    // A child another test starts meanwhile must not hold the FIFO open past our close.
    let writer = until(|| {
        match open(
            &token,
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(writer) => Some(writer),
            Err(rustix::io::Errno::NXIO) => None,
            Err(error) => panic!("opening test FIFO: {error}"),
        }
    });
    action();
    let contents = fs::read(&saved).unwrap();
    fs::rename(saved, token).unwrap();
    fs::File::from(writer).write_all(&contents).unwrap();
}

fn until_passes(boundary: u64) {
    until(|| (wall_seconds() >= boundary).then_some(()));
}

#[test]
fn a_good_retry_starts_in_the_same_pass_without_a_note() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"if [ ! -f "$HOME/gauge-calls" ]; then
    printf '%s | %s\n' "$*" "${{CLAUDE_CONFIG_DIR:-none}}" >> "$HOME/gauge-calls"
    echo 'invalid JSON'
    exit 0
fi
{CODEXBAR}"#
        ),
    );
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 2]);
    assert_eq!(start_lanes(&api), ["build"]);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert!(
        !log.contains("owner note:") && !log.contains("reads again"),
        "{log}"
    );
    assert!(hold_lines(&log, "codex").is_empty(), "{log}");
}

// Leave time to observe the live process group. Release builds ignore both overrides.
const GAUGE_SECONDS: u64 = if cfg!(debug_assertions) { 2 } else { 30 };
const PROVIDER_SECONDS: u64 = GAUGE_SECONDS + 8;

fn short_gauge_command(rig: &Rig, api: &StandIn) -> Command {
    let mut cmd = rig.cmd(api);
    cmd.env("CM_TEST_SHORT_GAUGE", "1")
        .env("CM_TEST_GRACE_MS", "200");
    cmd
}

fn assert_stopped_before_natural_exit(began: Instant, pids: &[u32]) {
    for pid in pids {
        until(|| {
            let status = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = text(&status).0;
            (!status.status.success() || state.trim().starts_with('Z')).then_some(())
        });
    }
    assert!(began.elapsed() < Duration::from_secs(PROVIDER_SECONDS));
}

#[test]
fn deadline_kills_the_gauge_group_preserves_stderr_and_reads_again() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"if [ ! -f "$HOME/gauge-recovered" ]; then
    printf '%s | %s\n' "$*" "${{CLAUDE_CONFIG_DIR:-none}}" >> "$HOME/gauge-calls"
    if [ ! -f "$HOME/first-failure" ]; then
        touch "$HOME/first-failure"
        exit 7
    fi
    echo 'waiting on provider' >&2
    sleep {PROVIDER_SECONDS} &
    child=$!
    printf '%s %s\n' "$$" "$child" > "$HOME/gauge-pids"
    wait "$child"
    exit 0
fi
{CODEXBAR}"#
        ),
    );
    let api = rig.basic(vec![lane_demand("build", 1)]);
    let recovered = rig.path("home/gauge-recovered");
    let (done, waited) = mpsc::channel();
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(api, move |req| {
        if req.path.ends_with("/starts") {
            assert!(!first_pass.get(), "started before gauge recovery");
        }
        if req.path == "/health" && first_pass.replace(false) {
            fs::write(&recovered, b"").unwrap();
            done.send(Instant::now()).unwrap();
        }
    });
    let began = Instant::now();
    let runner = rig.run_with(short_gauge_command(&rig, &api), "1");
    let pids = until(|| {
        let text = fs::read_to_string(rig.path("home/gauge-pids")).ok()?;
        let (group, child) = text.trim_end().split_once(' ')?;
        Some((group.parse::<u32>().ok()?, child.parse::<u32>().ok()?))
    });
    let pgid = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pids.1.to_string()])
        .output()
        .unwrap();
    assert!(pgid.status.success());
    assert_eq!(text(&pgid).0.trim(), pids.0.to_string());
    let time = waited.recv_timeout(Duration::from_secs(40)).unwrap();
    assert!(time.duration_since(began) >= Duration::from_secs(GAUGE_SECONDS));
    assert_stopped_before_natural_exit(began, &[pids.0, pids.1]);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(owner_notes(&stderr).len(), 1, "{stderr}");
    logging::has(
        &stderr,
        &[
            "owner note:",
            &format!("codexbar passed its {GAUGE_SECONDS}-second deadline"),
            "waiting on provider",
        ],
    );
    assert!(stderr.contains("gauge reads again"), "{stderr}");
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 3]);
    assert_eq!(start_lanes(&api), ["build"]);
}

#[test]
fn an_interrupt_is_observed_between_gauges_and_before_the_first_start() {
    for failed in [false, true] {
        let rig = Rig::new();
        rig.profiles(&[("review", "example")]);
        if failed {
            fs::write(rig.path("home/gauge-codex.json"), "[]").unwrap();
        }
        tool(
            &rig.path("bin"),
            "codexbar",
            &format!(
                r#"if [ "$3" = "codex" ]; then
    touch "$HOME/gauge-ready"
    i=0
    while [ ! -f "$HOME/gauge-release" ] && [ "$i" -lt 100 ]; do
        sleep .05
        i=$((i+1))
    done
fi
{CODEXBAR}"#
            ),
        );
        let api = rig
            .basic(vec![lane_demand("build", 1), lane_demand("review", 1)])
            .serve();
        let runner = rig.run(&api, "60");
        until(|| rig.path("home/gauge-ready").exists().then_some(()));
        runner.interrupt();
        fs::write(rig.path("home/gauge-release"), b"").unwrap();
        let log = text(&runner.finish()).1;
        assert!(!log.contains("owner note:"), "{log}");
        assert_eq!(rig.gauge_calls().len(), 1);
        assert!(start_lanes(&api).is_empty());
        assert!(requests(&api, "/health").is_empty());
        assert!(api.admissions().is_empty());
    }
}

#[test]
fn a_loop_worker_keeps_its_explicit_lane_when_operator_defaults_differ() {
    let rig = Rig::new();
    let config = rig.path("operator-config");
    create(&config.join("cm"));
    let table = fs::read_to_string(rig.path(LANES)).unwrap();
    assert!(table.contains("adopts = false"));
    fs::write(
        config.join("cm/lanes.toml"),
        table.replace("adopts = false", "adopts = true"),
    )
    .unwrap();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let mut command = rig.cmd(&api);
    command.env("XDG_CONFIG_HOME", config);
    let runner = rig.run_with(command, "60");
    let report = until(|| {
        api.requests()
            .into_iter()
            .find(|req| req.path.ends_with("/asks") || req.path.ends_with("/release"))
    });
    runner.stop();
    assert!(report.path.ends_with("/asks"), "{:?}", report.json());
    let claims = requests(&api, "/claims");
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS]);
}

#[test]
fn once_prints_counts_without_reading_a_weekly_gauge() {
    let rig = Rig::new();
    rig.gauge("codex", 99.0, None);
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let out = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("build: start 1 for build-1"));
    assert!(rig.gauge_calls().is_empty());
    assert!(start_lanes(&api).is_empty());
}

fn windows(five_hour: Option<u32>, weekly: Option<u32>) -> String {
    let primary = five_hour.map(|used| {
        json!({
            "windowMinutes": 300, "usedPercent": used, "resetsAt": "2099-01-02T03:04:05Z"
        })
    });
    let secondary = weekly.map(|used| json!({"usedPercent": used}));
    json!([{"usage": {"primary": primary, "secondary": secondary}}]).to_string()
}

impl Rig {
    /// The Codex `build` lane, and Claude lanes sharing local logins.
    pub(super) fn listing(&self, lanes: &[(&str, &[&str])]) {
        let singles: Vec<_> = lanes
            .iter()
            .map(|&(lane, names)| (lane, names[0]))
            .collect();
        self.profiles(&singles);
        let mut settings = default_harnesses() + &self.lane_settings("build", "");
        for (lane, names) in lanes {
            for name in *names {
                create(&self.path(&format!("home/.claude-{name}")));
            }
            settings.push_str(&self.lane_settings(lane, ""));
        }
        self.settings(&settings);
    }

    pub(super) fn reads(&self, profile: &str, answer: &str) {
        let path = self.path(&format!("home/gauge-claude:{profile}.json"));
        fs::write(path, answer).unwrap();
    }

    /// The profile each of the lane's workers ran on, in the order of their starts.
    fn ran_on(&self, api: &StandIn, lane: &str) -> Vec<String> {
        requests(api, &format!("/{lane}/starts"))
            .iter()
            .map(|start| {
                let launch = start.json()["launch"].as_str().unwrap().to_owned();
                let log = self.path(&format!("logs/{lane}/{launch}.log"));
                let log = fs::read_to_string(log).unwrap();
                let (_, dir) = log.split_once("profile=").expect(&log);
                let dir = Path::new(dir.lines().next().unwrap());
                assert_eq!(dir.parent().unwrap(), self.path("home"));
                dir.file_name().unwrap().to_str().unwrap().to_owned()
            })
            .collect()
    }
}

/// The first worker on `profile` is refused by the vendor. Every other one finishes.
pub(super) fn refused_once_on(rig: &Rig, profile: &str) {
    fs::write(rig.path("home/event"), refusals::CLAUDE).unwrap();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
cat >/dev/null
printf 'profile=%s\n' "$CLAUDE_CONFIG_DIR"
if [ "${{CLAUDE_CONFIG_DIR##*/}}" = '.claude-{profile}' ] && mkdir "$HOME/refused" 2>/dev/null; then
    cat "$HOME/event"
    exit 1
fi
echo '{{"ask":"finished"}}' > .cm/result.json
"#
        ),
    );
}

#[test]
fn signed_out_skips_cached_readings_until_positive_status_and_switches_only_on_starts() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    tool(
        &rig.path("bin"),
        "claude",
        r#"
test "$*" = "auth status" || exit 2
if test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-one"; then
    cat "$HOME/status"
else
    echo '{"loggedIn":true}'
fi
"#,
    );
    let status = rig.path("home/status");
    let gauge = rig.path("home/gauge-claude:one.json");
    fs::write(&status, r#"{"loggedIn":true}"#).unwrap();
    let pass = Cell::new(0);
    let state = rig.basic(vec![lane("review", &["a", "b", "c", "d"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            pass.set(pass.get() + 1);
            match pass.get() {
                1 => {
                    fs::write(&status, r#"{"loggedIn":false}"#).unwrap();
                    fs::write(&gauge, "unread").unwrap();
                }
                2 => {
                    // A stale low gauge and an inconclusive status cannot clear a sign-out.
                    fs::write(&gauge, windows(None, Some(1))).unwrap();
                    fs::write(&status, "unknown").unwrap();
                }
                3 => fs::write(&status, r#"{"loggedIn":true}"#).unwrap(),
                _ => {}
            }
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 4);
    let log = text(&runner.stop()).1;
    assert_eq!(
        rig.ran_on(&api, "review"),
        [".claude-one", ".claude-two", ".claude-two", ".claude-one"],
        "{log}"
    );
    let one = rig.claude_args("one");
    let two = rig.claude_args("two");
    let calls = rig.gauge_calls();
    assert_eq!(calls.iter().filter(|v| *v == &one).count(), 2);
    assert_eq!(calls.iter().filter(|v| *v == &two).count(), 1);
    assert_eq!(
        api.admissions()[1].json()["logins"][0],
        json!({"account":"claude:one","signed_out":true})
    );
    let host = Command::new("hostname").output().unwrap();
    let note = format!(
        "claude:one signed out on {}. Run CLAUDE_CONFIG_DIR=~/.claude-one claude auth login",
        text(&host).0.trim()
    );
    assert_eq!(owner_notes(&log).len(), 1, "{log}");
    assert!(owner_notes(&log)[0].contains(&note), "{log}");
    assert_eq!(
        log.matches("claude:one signed in again").count(),
        1,
        "{log}"
    );
    assert_eq!(log.matches("switched from").count(), 2, "{log}");
    logging::has(
        &log,
        &[
            "switched from claude:one to claude:two",
            "because claude:one signed out",
        ],
    );
    logging::has(
        &log,
        &["switched from claude:two to claude:one", "comes first"],
    );
    assert!(!log.contains("gauge reads again"), "{log}");
}

#[test]
fn signed_out_survives_restart_and_a_stale_gauge() {
    let rig = Rig::new();
    rig.profiles(&[("review", "one")]);
    rig.reads("one", "unread");
    tool(
        &rig.path("bin"),
        "claude",
        r#"echo '{"loggedIn":false}'; exit 1"#,
    );
    let api = rig.basic(vec![lane_demand("review", 1)]).serve();
    let mut log = String::new();
    for pass in 1..=2 {
        let runner = rig.run(&api, "60");
        calls(&api, "/health", pass);
        log += &text(&runner.stop()).1;
        rig.reads("one", &windows(None, Some(99)));
    }
    assert!(start_lanes(&api).is_empty(), "{log}");
    assert_eq!(rig.gauge_calls().len(), 2, "{log}");
    assert_eq!(log.matches("claude auth login").count(), 1, "{log}");
    assert!(!log.contains("gauge unread"), "{log}");
}

#[test]
fn healthy_login_expiry_prefers_status_and_never_logs_private_fields() {
    let rig = Rig::new();
    rig.profiles(&[
        ("first", "one"),
        ("second", "two"),
        ("third", "three"),
        ("fourth", "four"),
    ]);
    let soon = stamp(rig.now + 3600);
    let later = stamp(rig.now + 4 * 86400);
    tool(
        &rig.path("bin"),
        "claude",
        &format!(
            r#"
echo 'private-status-output' >&2
case "$CLAUDE_CONFIG_DIR" in
    */.claude-one) echo '{{"loggedIn":true,"loginExpiresAt":"{soon}","other":"private-status-output"}}' ;;
    */.claude-two) echo '{{"loggedIn":true,"loginExpiresAt":null}}' ;;
    */.claude-three) echo '{{"loggedIn":true,"loginExpiresAt":"{later}"}}' ;;
    *) echo 'private-status-output' ;;
esac
"#
        ),
    );
    for name in ["one", "two", "three", "four"] {
        let path = rig.path(&format!("home/.claude-{name}/.credentials.json"));
        let file = json!({"claudeAiOauth":{"refreshTokenExpiresAt":(rig.now + 7200)*1000, "other":"private-file-field"}});
        fs::write(
            path,
            if name == "four" {
                "private-file-field".to_string()
            } else {
                file.to_string()
            },
        )
        .unwrap();
    }
    let lanes = ["first", "second", "third", "fourth"]
        .map(|name| lane(name, &[name, &format!("{name}-again")], 1, 0));
    let api = rig.basic(lanes.to_vec()).serve();
    let mut cmd = rig.cmd(&api);
    cmd.env("RUST_LOG", "info,cm::run::login=debug");
    let runner = rig.run_with(cmd, "1");
    calls(&api, "/asks", 8);
    let log = text(&runner.stop()).1;
    assert_eq!(log.matches("login expires at").count(), 2, "{log}");
    for (profile, end) in [("one", soon), ("two", stamp(rig.now + 7200))] {
        logging::has(
            &log,
            &[
                &format!("claude:{profile} login expires at {end}"),
                &format!("CLAUDE_CONFIG_DIR=~/.claude-{profile} claude auth login"),
            ],
        );
    }
    assert!(
        !log.contains("private-status-output") && !log.contains("private-file-field"),
        "{log}"
    );
}

#[test]
fn inconclusive_and_timed_out_status_keep_the_unread_note_without_login_output() {
    let rig = Rig::new();
    rig.profiles(&[("review", "one")]);
    rig.reads("one", "unread");
    tool(
        &rig.path("bin"),
        "claude",
        &format!(
            r#"
echo 'private-status-output' >&2
if [ ! -f "$HOME/status-calls" ]; then
    echo "$$" > "$HOME/status-calls"
    echo '{{"loggedIn":false}}'
    exec sleep {PROVIDER_SECONDS}
fi
echo "$*" >> "$HOME/status-calls"
echo '{{"loggedIn":"false"}}'
"#
        ),
    );
    let (done, waited) = mpsc::channel();
    let state = rig.basic(vec![lane_demand("review", 1)]);
    let probes = rig.path("home/status-calls");
    let api = two_passes_with_demand(state, move |req| {
        if req.path == "/health" {
            done.send(fs::read_to_string(&probes).unwrap()).unwrap();
        }
    });
    let began = Instant::now();
    let mut cmd = short_gauge_command(&rig, &api);
    cmd.env("RUST_LOG", "cm=debug");
    let runner = rig.run_with(cmd, "1");
    let first = waited.recv_timeout(Duration::from_secs(45)).unwrap();
    assert!(began.elapsed() >= Duration::from_secs(GAUGE_SECONDS));
    assert_stopped_before_natural_exit(began, &[first.trim().parse().unwrap()]);
    assert_eq!(
        waited.recv_timeout(WAIT).unwrap(),
        format!("{first}auth status\n")
    );
    let (stdout, log) = text(&runner.stop());
    assert_eq!(owner_notes(&log).len(), 1, "{log}");
    assert!(
        owner_notes(&log)[0].contains("failed to read the claude:one weekly gauge twice"),
        "{log}"
    );
    assert_eq!(rig.gauge_calls().len(), 4);
    assert!(start_lanes(&api).is_empty());
    for unwanted in [
        "private-status-output",
        "loggedIn",
        "signed out",
        "claude auth login",
    ] {
        assert!(
            !stdout.contains(unwanted) && !log.contains(unwanted),
            "{stdout}\n{log}"
        );
    }
}

#[test]
fn signed_out_holds_reach_watch_and_clear_on_recovery() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    for profile in ["one", "two"] {
        rig.reads(profile, "unread");
    }
    tool(
        &rig.path("bin"),
        "claude",
        r#"
if test -f "$HOME/recovered"; then echo '{"loggedIn":true}'; else echo '{"loggedIn":false}'; fi"#,
    );
    let state = rig.basic(vec![lane_demand("review", 1)]);
    let recovered = rig.path("home/recovered");
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && recovered.exists() {
            return (200, json!({"lanes":[]}).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(
        rig.status()["signed_out"],
        json!(["claude:one", "claude:two"]),
        "{log}"
    );
    assert_eq!(rig.status()["unread"], json!([]));
    assert!(start_lanes(&api).is_empty());
    fs::write(rig.path("home/recovered"), "").unwrap();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.status()["signed_out"], json!([]), "{log}");
    assert_eq!(log.matches("signed in again").count(), 2, "{log}");
}

#[test]
fn idle_and_backup_logins_warn_when_the_known_end_enters_three_days() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "backup"]), ("other", &["two"])]);
    let set_expiry = |end: u64| {
        let date = stamp(end);
        tool(
            &rig.path("bin"),
            "claude",
            &format!(
                r#"
echo "${{CLAUDE_CONFIG_DIR##*/}}" >> "$HOME/status-calls"
case "$CLAUDE_CONFIG_DIR" in
    */.claude-two) echo '{{"loggedIn":true,"loginExpiresAt":null}}' ;;
    *) echo '{{"loggedIn":true,"loginExpiresAt":"{date}"}}' ;;
esac"#
            ),
        );
        fs::write(
            rig.path("home/.claude-two/.credentials.json"),
            json!({"claudeAiOauth":{"refreshTokenExpiresAt":end*1000}}).to_string(),
        )
        .unwrap();
    };
    let later = rig.now + 4 * 86400;
    set_expiry(later);
    let api = rig
        .basic(vec![lane_demand("review", 1), lane_demand("other", 1)])
        .serve();
    let release = api.hold(1, |req| req.path == LOOP);
    let mut cmd = rig.cmd(&api);
    cmd.env("CM_TEST_AGAIN_SECONDS", "0");
    let runner = rig.run_with(cmd, "1");
    calls(&api, "/asks", 2);
    calls(&api, LOOP, 1);

    // Between passes, move both the saved ends and the provider's answers a day closer.
    let path = fs::read_dir(rig.path("state/cm/demo/refusals"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("logins");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let end = wall_seconds() + 3 * 86400;
    let profiles = ["one", "two", "backup"];
    for profile in profiles {
        let notice = &mut saved["notices"][format!("claude:{profile}")];
        assert_eq!(*notice, json!({"Upcoming": later}));
        *notice = json!({"Upcoming": end});
    }
    fs::write(path, saved.to_string()).unwrap();
    set_expiry(end);
    let date = stamp(end);
    release.send(()).unwrap();
    calls(&api, LOOP, 3);
    let log = text(&runner.stop()).1;
    assert!(
        !log.contains(&format!("login expires at {}", stamp(later))),
        "{log}"
    );
    assert_eq!(rig.gauge_calls().len(), 3, "{log}");
    let checks = fs::read_to_string(rig.path("home/status-calls")).unwrap();
    for profile in profiles {
        // One check shared by both lanes, then one idle check at the boundary.
        let dir = format!(".claude-{profile}");
        assert_eq!(
            checks.lines().filter(|line| *line == dir).count(),
            2,
            "{checks}"
        );
        assert_eq!(
            log.matches(&format!("claude:{profile} login expires at {date}"))
                .count(),
            1,
            "{log}"
        );
    }
}

#[test]
fn fresh_api_choices_reuse_parallel_readings_and_leave_live_workers_alone() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"
if [ "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-one" ]; then
    i=0
    while [ ! -f "$HOME/second" ] && [ "$i" -lt 100 ]; do
        sleep .02
        i=$((i+1))
    done
    test -f "$HOME/second" || touch "$HOME/serialized"
else
    touch "$HOME/second"
fi
{CODEXBAR}"#
        ),
    );
    let api = rig
        .basic(vec![lane("review", &["a", "b", "c"], 1, 0)])
        .serve();
    api.on_quota(|req, n| {
        if req.method == "GET" {
            let names = ["codex", "claude:remote", "claude:one", "claude:two"];
            return (200, quota::accounts(&names));
        }
        let answer = if n == 1 {
            json!({"permission":"start","account":"claude:two","candidates":[
                {"account":"claude:one","permission":"hold","reason":"is full this week","held_by":"weekly"},
                {"account":"claude:two","permission":"start","reason":"room"}
            ]})
        } else {
            quota::answer(req)
        };
        (200, answer.to_string())
    });
    let runner = rig.run(&api, "1");
    for start in calls(&api, "/starts", 3) {
        let launch = start.json()["launch"].as_str().unwrap().to_owned();
        until(|| {
            rig.path(&format!("trees.noindex/review/{launch}/worker-ready"))
                .exists()
                .then_some(())
        });
    }
    assert!(requests(&api, "/asks").is_empty());
    fs::write(rig.path("home/let-worker-finish"), "").unwrap();
    calls(&api, "/asks", 3);
    let log = text(&runner.stop()).1;
    assert_eq!(
        rig.ran_on(&api, "review"),
        [".claude-one", ".claude-two", ".claude-one"],
        "{log}"
    );
    assert_eq!(
        log.matches("switched from claude:one to claude:two because claude:one is full this week")
            .count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches("switched from claude:two to claude:one")
            .count(),
        1
    );
    let mut reads = rig.gauge_calls();
    reads.sort();
    assert_eq!(reads, [rig.claude_args("one"), rig.claude_args("two")]);
    assert!(!rig.path("home/serialized").exists());
    let sent = api.admissions();
    assert_eq!(sent.len(), 3);
    let first = sent[0].json();
    assert_eq!(
        first["machine"],
        text(&Command::new("hostname").output().unwrap()).0.trim()
    );
    assert_eq!(first["provider"], "anthropic-subscription");
    let logins = first["logins"].as_array().unwrap();
    assert_eq!(logins.len(), 2);
    for login in logins {
        assert!(login["reading"]["read_at"].as_u64().unwrap() >= rig.now);
    }
    assert_eq!(first, sent[1].json());
    assert_eq!(first, sent[2].json());
    for req in api.requests().iter().filter(|r| r.quota_read()) {
        quota::assert_scope(req, if req.method == "POST" { "run" } else { "read" });
    }
}

#[test]
fn a_second_worker_needs_permission_even_before_the_first_expires() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane_demand("build", 2)]).serve();
    api.on_quota(|req, n| quota::after_grant(req, n, true));
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(api.admissions().len(), 2);
    assert!(log.contains("codex paid permission withdrawn"), "{log}");
}

#[test]
fn expiry_during_client_setup_stops_the_first_send() {
    let rig = Rig::new();
    let mut state = rig.basic(vec![lane_demand("build", 1)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let api = state.serve();
    let boundary = wall_seconds() + 3;
    api.on_quota(move |req, _| {
        (
            200,
            if req.method == "GET" {
                quota::accounts(&["codex"])
            } else {
                quota::grant("codex", boundary)
            },
        )
    });
    let release = api.hold(1, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    calls(&api, "/quota/admit", 1);
    during_client_setup(&rig, release, || until_passes(boundary));
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert!(log.contains("permission expired"), "{log}");
    assert!(start_lanes(&api).is_empty());
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
}

#[test]
fn missing_accounts_and_admission_outages_each_give_one_note_and_no_start() {
    for registered in [true, false] {
        let rig = Rig::new();
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        api.on_quota(move |req, _| {
            if req.method == "GET" {
                (
                    200,
                    quota::accounts(if registered { &["codex"] } else { &[] }),
                )
            } else {
                (503, problem("unavailable", "admission offline"))
            }
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/health", 2);
        let log = text(&runner.stop()).1;
        assert!(start_lanes(&api).is_empty());
        assert_eq!(owner_notes(&log).len(), 1, "{log}");
        assert_eq!(log.matches("quota admit:").count(), 1, "{log}");
        if registered {
            assert!(log.contains("503"), "{log}");
            assert!(api.admissions().len() >= 2);
        } else {
            assert!(
                log.contains(
                    "cm quota account add codex --provider openai-chatgpt-subscription --reason"
                ),
                "{log}"
            );
            assert!(api.admissions().is_empty());
        }
    }
}

#[test]
fn renewal_check_refuses_all_retired_keys_before_contacting_the_api() {
    let rig = Rig::new();
    rig.settings(&format!(
        "push_through=[]\ngauge_override=[]\n[reserve]\n[run]\nprofiles=['one']\n{}",
        default_harnesses()
    ));
    let api = rig.basic(vec![]).serve();
    let out = rig
        .cmd(&api)
        .args(["run", "--loop", "--check", "--key"])
        .arg(&rig.key)
        .args(["--lanes", LANES, "--settings", "settings.toml"])
        .output()
        .unwrap();
    let err = text(&out).1;
    assert!(!out.status.success(), "{err}");
    for key in ["push_through", "gauge_override", "[reserve]", "profiles"] {
        assert!(err.contains(key), "{err}");
    }
    assert!(api.requests().is_empty());
}

#[test]
fn the_admitted_login_replaces_the_parent_profile_only_for_claude() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let api = rig
        .basic(vec![
            lane("review", &["check-me"], 1, 0),
            lane("build", &["make-me"], 1, 0),
        ])
        .serve();
    let mut cmd = rig.cmd(&api);
    cmd.env("CLAUDE_CONFIG_DIR", rig.path("home/.claude-parent"))
        .env("CLAUDE_CODE_BASH_EDIT_DIFF", "1");
    let runner = rig.run_with(cmd, "60");
    calls(&api, "/asks", 2);
    let (stdout, log) = text(&runner.stop());
    for (lane, card, kit, profile, watcher) in [
        ("review", "check-me", "claude-model-b low", "example", "0"),
        ("build", "make-me", "model-a high", "-", "1"),
    ] {
        assert!(
            stdout.contains(&format!("card={card} profile={profile}")),
            "{stdout}\n{log}"
        );
        let claim = &requests(&api, &format!("/{lane}/claims"))[0];
        let folder = if profile == "-" {
            "none".into()
        } else {
            rig.path(&format!("home/.claude-{profile}"))
                .display()
                .to_string()
        };
        rig.assert_worker(claim, lane, card, kit, &folder);
        let launch = claim.json()["launch"].as_str().unwrap().to_owned();
        let seen = rig.path(&format!("trees.noindex/{lane}/{launch}/edit-diff-seen"));
        assert_eq!(fs::read_to_string(seen).unwrap(), watcher);
    }
}

#[test]
fn one_provider_hold_covers_the_queue_and_a_full_lane_for_one_pass() {
    let rig = Rig::new();
    rig.profiles(&[("review", "one"), ("test", "one"), ("other", "one")]);
    rig.reads("one", "bad JSON");
    let mut state = rig.basic(vec![
        lane("test", &["full"], 0, 0),
        lane("review", &["a", "b", "c"], 1, 0),
        lane("other", &["x", "y"], 1, 0),
        lane("build", &["ready"], 1, 0),
    ]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let api = state.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build"], "{log}");
    assert_eq!(api.admissions().len(), 3);
    assert_eq!(
        rig.gauge_calls()
            .iter()
            .filter(|c| **c == rig.claude_args("one"))
            .count(),
        2
    );
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
}

#[test]
fn a_failed_gauge_is_omitted_on_each_fresh_ask_in_the_pass() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.reads("one", "bad JSON");
    let api = rig.basic(vec![lane_demand("review", 2)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review", "review"], "{log}");
    let asks = api.admissions();
    assert_eq!(asks.len(), 2);
    for req in asks {
        assert_eq!(
            req.json()["logins"][0],
            json!({"account":"claude:one","signed_out":false})
        );
    }
    assert_eq!(
        rig.gauge_calls()
            .iter()
            .filter(|c| **c == rig.claude_args("one"))
            .count(),
        2
    );
}

#[test]
fn registration_followed_by_a_missing_folder_reports_both_remedies() {
    let rig = Rig::new();
    rig.configure(&[("review", "claude-print", "claude-model-a", "high")]);
    let api = rig.basic(vec![lane_demand("review", 1)]).serve();
    let registered = Cell::new(false);
    api.on_quota(move |req, _| {
        assert_eq!(req.method, "GET");
        (
            200,
            quota::accounts(if registered.replace(true) {
                &["claude:example"]
            } else {
                &[]
            }),
        )
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    let log = text(&runner.stop()).1;
    assert_eq!(log.matches("cm quota account add").count(), 1, "{log}");
    assert_eq!(
        log.matches("no registered Claude login here").count(),
        1,
        "{log}"
    );
    assert!(start_lanes(&api).is_empty());
}
