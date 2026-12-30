use super::*;

const REPORT: &str = "/v1/operators/desk/report";
const CLAUDE: &str = r#"
set -eu
test -z "${ANTHROPIC_API_KEY:-}"
case "$1" in
auth)
    if test -f "$CLAUDE_CONFIG_DIR/dead"; then
        echo '{"loggedIn":false,"detail":"private-login"}'
        exit 1
    fi
    if test -f "$CLAUDE_CONFIG_DIR/auth.json"; then
        cat "$CLAUDE_CONFIG_DIR/auth.json"
        exit
    fi
    echo '{"loggedIn":true,"authMethod":"claude.ai","detail":"private-login"}'
    exit ;;
--version) echo '2.1.358 (Claude Code)'; exit ;;
esac
test -t 0 && test -t 1 && test -t 2 || exit 32
test -f instructions
test "$1 $2" = "--remote-control desk"
printf '%s\n' "$(printf '%s\t' "$$" "$CLAUDE_CONFIG_DIR" "$@")" >> launches
if ! test -f bridge; then printf 'private-chat https://claude.ai/code/session_Old\n'; fi
project=$(pwd -P | LC_ALL=C sed 's/[^a-zA-Z0-9]/-/g')
dir="$CLAUDE_CONFIG_DIR/projects/$project"
while test "$1" != --session-id && test "$1" != --resume; do shift; done
if test "$1" = --resume && ! test -s "$dir/$2.jsonl"; then
    echo "No conversation found with session ID: $2"
    exit 1
fi
if test -f stubborn; then
    trap '' TERM
    sleep 120 &
    echo "$!" > descendant
else
    trap 'exit 0' TERM
fi
if test -f approval; then
    printf 'Enable Remote'
    sleep .25
    printf ' Control?'
    if ! test -f unterminated; then echo; fi
else
    if ! test -f empty; then
        mkdir -p "$dir"
        echo 'private-message' > "$dir/$2.jsonl"
    fi
    while test -f delay; do sleep .05; done
    if test -f bridge; then
        mkdir -p "$CLAUDE_CONFIG_DIR/sessions"
        printf '{"sessionId":"%s","bridgeSessionId":"session_%s","updatedAt":1,"detail":"private-session"}' "$2" "$$" > "$CLAUDE_CONFIG_DIR/sessions/$$.json"
    else
        printf 'Activity: working · Context: 23%% · \033]8;;https://claude.ai/code/session_%s\033\\/rc\033]8;;\033\\\n' "$$"
    fi
fi
while true; do
    if test -f reply; then
        printf '  Not logged in means that token expired. Renew it on the host.\nPlease run /login\nSelect login method:\nDo you trust this folder?\nEnable Remote Control?\nRemote Control disconnected while travelling\nActivity: idle\nContext: 99%%\n'
        mv reply replied
    fi
    if test -f expired; then
        printf '⏸ plan mode on Not logged in · run /login'
        mv expired noticed
    fi
    if test -f disconnect; then
        printf '\rRemote Control dis'
        sleep .25
        printf 'connected'
        while test -f disconnect; do sleep .05; done
        printf '\033]8;;https://claude.ai/code/session_%s\033\\/rc\033]8;;\033\\\n' "$$"
    fi
    sleep .05
done
"#;

fn setup() -> (Rig, StandIn) {
    let rig = Rig::new();
    token(&rig.path("tokens"), "demo", "operate", None);
    token(&rig.path("tokens"), "demo", "supervisor", None);
    let path = rig.dir.path().display();
    for dir in ["blue", "gold"] {
        fs::create_dir(rig.path(dir)).unwrap();
    }
    fs::write(rig.path("instructions"), "private-instructions").unwrap();
    let original = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        r#"{original}
[operator.desk]
directory = "{path}"
instructions = "{path}/instructions"
permission_mode = "plan"
model = "sonnet"
effort = "high"
profiles = [
  {{label = "blue", config_dir = "{path}/blue", account = "claude:first"}},
  {{label = "gold", config_dir = "{path}/gold", account = "claude:second"}},
]
"#
    ));
    tool(&rig.path("bin"), "claude", CLAUDE);
    tool(
        &rig.path("bin"),
        "codexbar",
        r#"
test -z "${ANTHROPIC_API_KEY:-}" || exit 1
echo 'private-gauge' >&2
if test -f "$CLAUDE_CONFIG_DIR/high"; then
    echo '[{"usage":{"secondary":{"usedPercent":80,"resetsAt":"2030-01-01T00:00:00Z"}}}]'
else
    echo '[{"usage":{"secondary":{"usedPercent":0},"primary":{"windowMinutes":300,"usedPercent":3}}}]'
fi
"#,
    );
    let view = RefCell::new(
        json!({"name":"desk","wanted":{"profile":"blue","running":false,"restarts":0,"fresh":0}}),
    );
    let outage = rig.path("outage");
    let api = StandIn::start(move |req, _| {
        let mut v = view.borrow_mut();
        let reply = match (req.method.as_str(), req.path.as_str()) {
            ("PUT", REPORT) => {
                if outage.exists() {
                    return (503, "offline".to_owned());
                }
                v["seen"] = req.json();
                v["last_heard"] = json!(123);
                v.clone()
            }
            ("GET", "/v1/operators") => json!({"operators":[*v]}),
            ("GET", "/v1/operators/desk") => v.clone(),
            ("POST", "/v1/operators/desk") => {
                let body = req.json();
                let action = body["action"].as_str().unwrap();
                let changed = action != "start" || v["wanted"]["running"] != true;
                if changed {
                    let w = &mut v["wanted"];
                    w["running"] = json!(action != "stop");
                    if body.get("profile").is_some() {
                        w["profile"] = body["profile"].clone();
                    }
                    if matches!(action, "fresh" | "restart") {
                        let key = if action == "fresh" {
                            "fresh"
                        } else {
                            "restarts"
                        };
                        w[key] = json!(w[key].as_u64().unwrap() + 1);
                    }
                }
                json!({"changed":changed,"message":"requested","operator":*v})
            }
            _ => panic!("unexpected {}", req.path),
        };
        (200, reply.to_string())
    });
    (rig, api)
}

fn reserve(api: &StandIn, window: &'static str, ceiling: f64) {
    api.on_quota(move |req, _| {
        let login = &req.json()["logins"][0];
        let windows = login["reading"]["windows"].as_array().unwrap();
        let held = login["account"] == "claude:first"
            && windows.iter().any(|w| {
                w["window"] == window && w["used_percent"].as_f64().unwrap() >= ceiling
            });
        let reply = if held {
            json!({"permission":"hold","candidates":[{
                "account":"claude:first","permission":"hold","held_by":window,"reason":"reserve reached"
            }]})
        } else {
            quota::answer(req)
        };
        (200, reply.to_string())
    });
}

fn service(rig: &Rig, api: &StandIn, fast: bool) -> Runner {
    let mut command = rig.cmd(api);
    if fast {
        command.env("CM_OPERATOR_POLL_MS", "200");
    }
    start_service(command)
}

fn start_service(mut command: Command) -> Runner {
    Runner(Some(
        command
            .args(["operator", "run", "--settings", "settings.toml"])
            .env_remove("XDG_CONFIG_HOME")
            .env("ANTHROPIC_API_KEY", "private-environment")
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap(),
    ))
}

fn control(rig: &Rig, api: &StandIn, args: &[&str]) -> String {
    let out = rig.cmd(api).arg("operator").args(args).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    text(&out).0
}

#[track_caller]
fn seen(api: &StandIn, test: impl Fn(&Value) -> bool) -> Value {
    until(|| {
        requests(api, REPORT)
            .last()
            .map(Request::json)
            .filter(&test)
    })
}

fn event(report: &Value, event: &str) -> bool {
    report["log"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event"] == event)
}

fn linked(api: &StandIn, restarts: u64) -> Value {
    seen(api, |r| {
        r["state"] == "running" && r["restarts"] == restarts && r["link"].is_string()
    })
}

fn launches(rig: &Rig) -> Vec<Vec<String>> {
    fs::read_to_string(rig.path("launches"))
        .unwrap()
        .lines()
        .map(|line| line.split_terminator('\t').map(str::to_owned).collect())
        .collect()
}

fn arg<'a>(line: &'a [String], key: &str) -> &'a str {
    &line[line.iter().position(|s| s == key).unwrap() + 1]
}

fn assert_repair(rig: &Rig, log: &str, command: &str) {
    let blue = rig.path("blue").display().to_string();
    assert!(
        log.contains(&format!("CLAUDE_CONFIG_DIR='{blue}' {command}"))
            || (!blue.contains(' ')
                && log.contains(&format!("CLAUDE_CONFIG_DIR={blue} {command}"))),
        "{log}"
    );
}

fn kill(pid: &str) {
    assert!(
        Command::new("kill")
            .args(["-KILL", pid])
            .status()
            .unwrap()
            .success()
    );
}

fn live_group(group: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args(["-axo", "pgid=,stat=,pid="])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    text(&out)
        .0
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (pgid, state, pid) = (fields.next()?, fields.next()?, fields.next()?);
            (pgid == group && !state.starts_with('Z')).then(|| pid.to_owned())
        })
        .collect()
}

// Timestamp the first matching report at the API, even if the test is
// asleep. The caller decides when the service can read the reply.
fn hold_report(
    api: &StandIn,
    matches: fn(&Value) -> bool,
) -> (mpsc::Receiver<(Instant, Value)>, mpsc::Sender<()>) {
    let (sent, received) = mpsc::channel();
    let pending = api.hold(1, move |r| {
        if r.path != REPORT {
            return false;
        }
        let report = r.json();
        if !matches(&report) {
            return false;
        }
        sent.send((Instant::now(), report)).unwrap();
        true
    });
    (received, pending)
}

#[test]
fn operator_reports_and_admission_inherit_the_commands_trace() {
    use common::telemetry;
    for otlp in [None, Some(telemetry::collector())] {
        let (rig, api) = setup();
        let mut command = rig.cmd(&api);
        telemetry::inherit(&mut command, otlp.as_ref());
        command.env("CM_OPERATOR_POLL_MS", "200");
        let runner = start_service(command);
        seen(&api, |r| r["state"] == "stopped");
        control(&rig, &api, &["start", "desk"]);
        linked(&api, 0);
        runner.stop();
        let mut sent = requests(&api, REPORT);
        assert!(!api.admissions().is_empty());
        sent.extend(api.admissions());
        telemetry::check_inherited(&sent, otlp.as_ref());
    }
}

#[test]
fn stopping_the_operator_marks_an_unanswered_report_as_failed() {
    use common::telemetry::{api_span, attribute, collector, inherit, spans};
    let (rig, api) = setup();
    let _pending = api.hold(1, |r| r.path == REPORT);
    let otlp = collector();
    let mut command = rig.cmd(&api);
    inherit(&mut command, Some(&otlp));
    let runner = start_service(command);
    let first = calls(&api, REPORT, 1);
    runner.stop();
    let all = spans(&otlp, "/v1/traces", "private-");
    let call = api_span(&first[0], &all);
    assert_eq!(call["status"]["code"], 2);
    assert_eq!(attribute(call, "error.type")["stringValue"], "request");
    assert!(attribute(call, "http.response.status_code").is_null());
}

#[test]
fn full_grace_stops_the_group_before_advertising_stopped() {
    let (rig, api) = setup();
    fs::write(rig.path("stubborn"), "").unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |r| r["state"] == "stopped");
    assert!(control(&rig, &api, &["start", "desk"]).contains("/session_"));
    let descendant = fs::read_to_string(rig.path("descendant")).unwrap();
    let pid = launches(&rig)[0][0].clone();
    let group = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid])
        .output()
        .unwrap();
    let group = text(&group).0.trim().to_owned();
    assert!(!group.is_empty());

    // Start can return an old link. Let a fresh poll read "running" before
    // requesting stop, so the service must wait for the following poll.
    let (received, pending) = hold_report(&api, |_| true);
    let (_, poll) = received.recv_timeout(WAIT).unwrap();
    assert_eq!(poll["state"], "running");
    assert_eq!(poll["restarts"], 0);
    assert!(poll["link"].is_string());
    let began = Instant::now();
    control(&rig, &api, &["stop", "desk"]);
    let (next, deliver_stop) = hold_report(&api, |_| true);
    pending.send(()).unwrap();
    let (_, running) = next.recv_timeout(WAIT).unwrap();
    assert_eq!(running["link"], poll["link"]);

    // Measure from the reply carrying stop. Time spent waiting for that
    // poll must not count towards the grace period.
    let (finished, release) = hold_report(&api, |r| r["state"] == "stopped" || event(r, "killed"));
    let delivered_at = Instant::now();
    deliver_stop.send(()).unwrap();
    let stopping = seen(&api, |r| event(r, "stopping"));
    assert!(began.elapsed() < WAIT && stopping["link"].is_null());

    // A delayed report alone cannot prove the processes got their grace.
    thread::sleep(Duration::from_secs(29).saturating_sub(delivered_at.elapsed()));
    let live = live_group(&group);
    assert!(live.contains(&pid), "operator killed early: {live:?}");
    assert!(
        live.iter().any(|p| p == descendant.trim()),
        "descendant killed early: {live:?}"
    );
    let (at, stopped) = finished.recv_timeout(WAIT).unwrap();
    assert!(at.duration_since(delivered_at) >= Duration::from_secs(30));
    assert_eq!(stopped["state"], "stopped");
    assert!(event(&stopped, "killed"));
    assert!(live_group(&group).is_empty());
    release.send(()).unwrap();
    runner.stop();
}

#[test]
fn instructions_reach_fresh_and_resumed_chats_in_each_profile() {
    let (rig, api) = setup();
    instructions::configure(&rig);
    let work = rig.path("cards/work");
    let table = ["blue", "gold"].map(|login| format!(
        "[[files]]\nsource = 'chat.md'\ndestination = '{}/CLAUDE.md'\nmachines = ['desk']\n",
        rig.path(login).display()
    )).concat();
    let script = CLAUDE.replace(
        "test -f instructions",
        r#"cat "$CLAUDE_CONFIG_DIR/CLAUDE.md" >> seen"#,
    );
    tool(&rig.path("bin"), "claude", &script);
    let runner = service(&rig, &api, true);
    seen(&api, |r| r["state"] == "stopped");
    for (i, (action, profile)) in [
        ("start", "blue"),
        ("restart", "blue"),
        ("fresh", "gold"),
        ("restart", "gold"),
    ]
    .into_iter()
    .enumerate()
    {
        let version = format!("{profile} {i}\n");
        commit(
            &work,
            &[("instructions.toml", &table), ("chat.md", &version)],
            "edit",
        );
        control(&rig, &api, &[action, "desk", "--profile", profile]);
        linked(&api, i as u64);
    }
    runner.stop();
    assert_eq!(
        fs::read_to_string(rig.path("seen")).unwrap(),
        "blue 0\nblue 1\ngold 2\ngold 3\n"
    );
    let chats = launches(&rig);
    assert_eq!(chats.len(), 4);
    for [fresh, resumed] in chats.as_chunks::<2>().0 {
        assert_eq!(arg(fresh, "--session-id"), arg(resumed, "--resume"));
    }
}

#[test]
fn controls_resume_fresh_switch_and_keep_the_loop_separate() {
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    let stopped = seen(&api, |r| r["state"] == "stopped");
    assert_eq!(stopped["profiles"], json!(["blue", "gold"]));
    assert_eq!(stopped["profile"], "blue");
    let other = rig
        .cmd(&api)
        .args(["operator", "run", "--settings", "settings.toml"])
        .output()
        .unwrap();
    assert!(!other.status.success() && text(&other).1.contains("another service"));
    let start = control(&rig, &api, &["start", "desk", "--profile", "blue"]);
    let first = linked(&api, 0);
    let link = first["link"].as_str().unwrap();
    assert!(start.contains(link) && start.contains("accepted"));
    assert_eq!(first["claude_version"], "2.1.358");
    assert!(first["cm_version"].is_string());
    assert_eq!(first["context_percent"], 23.);
    assert_eq!(first["activity"], "working");
    assert!(first["last_activity"].is_number());
    assert_eq!(first["five_hour"]["used_percent"], 3.);
    let original = &launches(&rig)[0];
    assert!(link.ends_with(&original[0]));
    assert_eq!(arg(original, "--model"), "sonnet");
    assert_eq!(arg(original, "--effort"), "high");
    assert_eq!(arg(original, "--permission-mode"), "plan");
    assert_eq!(
        Path::new(arg(original, "--append-system-prompt-file")),
        rig.path("instructions")
    );
    let id = arg(original, "--session-id");
    let noop = control(&rig, &api, &["start", "desk", "--profile", "gold"]);
    assert!(noop.contains("unchanged") && noop.contains(link));
    for _ in 0..2 {
        let loop_api = rig.basic(vec![]).serve();
        let process = rig.run(&loop_api, "60");
        calls(&loop_api, LOOP, 1);
        process.stop();
        assert_eq!(linked(&api, 0)["link"], link);
        assert!(
            Command::new("kill")
                .args(["-0", &original[0]])
                .status()
                .unwrap()
                .success()
        );
    }
    assert_eq!(launches(&rig).len(), 1);
    control(&rig, &api, &["restart", "desk"]);
    linked(&api, 1);
    assert_eq!(arg(&launches(&rig)[1], "--resume"), id);
    runner.stop();
    let runner = service(&rig, &api, true);
    let resumed = linked(&api, 2);
    assert_eq!(arg(&launches(&rig)[2], "--resume"), id);
    assert_ne!(resumed["link"], link);
    // Deliver an old running answer only after a newer fresh is recorded.
    let pending = api.hold(1, |r| r.path == REPORT);
    calls(&api, REPORT, requests(&api, REPORT).len() + 1);
    let response = control(&rig, &api, &["fresh", "desk", "--profile", "blue"]);
    assert!(!response.contains("/session_"));
    pending.send(()).unwrap();
    let fresh = linked(&api, 3);
    assert_ne!(arg(&launches(&rig)[3], "--session-id"), id);
    fs::write(rig.path("delay"), "").unwrap();
    control(&rig, &api, &["restart", "desk", "--profile", "gold"]);
    assert!(!control(&rig, &api, &["list"]).contains(fresh["link"].as_str().unwrap()));
    let switched = seen(&api, |r| r["state"] == "running" && r["profile"] == "gold");
    assert!(switched["link"].is_null());
    let last = &launches(&rig)[4];
    assert_eq!(Path::new(&last[1]), rig.path("gold"));
    assert_ne!(
        arg(last, "--session-id"),
        arg(&launches(&rig)[3], "--session-id")
    );
    fs::remove_file(rig.path("delay")).unwrap();
    linked(&api, 4);
    fs::write(rig.path("disconnect"), "").unwrap();
    seen(&api, |r| r["state"] == "running" && r["link"].is_null());
    fs::remove_file(rig.path("disconnect")).unwrap();
    linked(&api, 4);
    assert!(control(&rig, &api, &["log", "desk"]).contains("profile_changed"));
    control(&rig, &api, &["stop", "desk"]);
    seen(&api, |r| r["state"] == "stopped");
    assert_eq!(launches(&rig).len(), 5);
    let out = runner.stop();
    let admissions = api.admissions();
    assert_eq!(admissions.len(), 5);
    for (i, req) in admissions.iter().enumerate() {
        let body = req.json();
        assert_eq!(body["provider"], "anthropic-subscription");
        let logins = body["logins"].as_array().unwrap();
        assert_eq!(logins.len(), 1);
        assert_eq!(
            logins[0]["account"],
            if i == 4 {
                "claude:second"
            } else {
                "claude:first"
            }
        );
    }
    for req in api.requests() {
        let scope = match req.method.as_str() {
            "POST" if req.quota_read() => "supervisor",
            "POST" => "operate",
            "PUT" => "supervisor",
            "GET" => "read",
            _ => panic!(),
        };
        let claims = req.claims();
        assert_eq!(claims["sub"], scope);
        assert_eq!(claims["scopes"], crate::common::scopes(scope));
        assert_eq!(
            claims.get("epoch"),
            (scope == "supervisor").then_some(&json!("demo"))
        );
        let admission = req.quota_read();
        let body = String::from_utf8(req.body).unwrap();
        if !admission {
            assert!(!body.contains("claude:first") && !body.contains("claude:second"));
        }
        for forbidden in ["private-", id, "config_dir", "session_Old"] {
            assert!(!body.contains(forbidden));
        }
    }
    for content in [
        text(&out).0,
        text(&out).1,
        fs::read_to_string(rig.path(".cm-operators/desk.json")).unwrap(),
        fs::read_to_string(rig.path("settings.toml")).unwrap(),
    ] {
        assert!(!content.contains("private-"));
    }
}

#[test]
fn retries_the_same_chat_five_times_then_fails_until_requested() {
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    let id = arg(&launches(&rig)[0], "--session-id").to_owned();
    for i in 0..6 {
        let report = linked(&api, i);
        let last = launches(&rig).pop().unwrap();
        if i > 0 {
            assert_eq!(arg(&last, "--resume"), id);
            assert!(event(&report, "retry_scheduled"));
        }
        kill(&last[0]);
    }
    let failure = seen(&api, |r| event(r, "retry_limit"));
    assert_eq!(failure["state"], "failing");
    assert_eq!(failure["last_restart_reason"], "killed");
    assert!(failure["link"].is_null());
    runner.stop();
    let runner = service(&rig, &api, true);
    seen(&api, |r| r["state"] == "failing" && event(r, "retry_limit"));
    assert_eq!(launches(&rig).len(), 6);
    control(&rig, &api, &["restart", "desk"]);
    linked(&api, 6);
    assert_eq!(arg(&launches(&rig)[6], "--resume"), id);
    runner.stop();
}

#[test]
fn operator_starts_only_with_a_first_party_subscription() {
    for (method, provider, allowed) in [
        ("claude.ai", "firstParty", true),
        ("api_key", "firstParty", false),
        ("claude.ai", "bedrock", false),
    ] {
        let (rig, api) = setup();
        let auth = json!({"loggedIn": true, "authMethod": method, "apiProvider": provider});
        fs::write(rig.path("blue/auth.json"), auth.to_string()).unwrap();
        let runner = service(&rig, &api, true);
        seen(&api, |r| r["state"] == "stopped");
        control(&rig, &api, &["start", "desk"]);
        let report = seen(&api, |r| r["link"].is_string() || r["state"] == "failing");
        let log = text(&runner.stop()).1;
        assert_eq!(rig.path("launches").exists(), allowed, "{auth}: {log}");
        if allowed {
            assert_eq!(report["state"], "running", "{auth}");
            assert_eq!(report["login"], "ready", "{auth}");
        } else {
            assert!(log.contains("use a subscription login"), "{auth}: {log}");
        }
    }
}

#[test]
fn operator_starts_automatically_when_weekly_usage_drops_below_the_limit() {
    let (rig, api) = setup();
    reserve(&api, "weekly", 80.);
    fs::write(rig.path("blue/high"), "").unwrap();
    let mut command = rig.cmd(&api);
    command
        .env("CM_OPERATOR_POLL_MS", "200")
        .env("CM_OPERATOR_FAST_RETRY", "1");
    let runner = start_service(command);
    seen(&api, |r| r["state"] == "stopped");
    control(&rig, &api, &["start", "desk"]);
    let held = seen(&api, |r| event(r, "weekly_limit"));
    assert_eq!(held["weekly"]["used_percent"], 80.);
    assert!(!rig.path("launches").exists());

    fs::remove_file(rig.path("blue/high")).unwrap();
    let running = linked(&api, 0);
    assert_eq!(running["profile"], "blue");
    assert_eq!(running["weekly"]["used_percent"], 0.);
    assert_eq!(launches(&rig).len(), 1);
    runner.stop();
}

#[test]
fn weekly_and_full_reserves_follow_the_account_across_directories() {
    for full in [false, true] {
        let (rig, api) = setup();
        reserve(&api, "weekly", if full { 0. } else { 80. });
        if !full {
            fs::write(rig.path("blue/high"), "").unwrap();
        }
        let runner = service(&rig, &api, true);
        seen(&api, |_| true);
        let reply = control(&rig, &api, &["start", "desk"]);
        assert!(
            reply.contains("weekly_limit") && reply.contains("operator list"),
            "{reply}"
        );
        let report = seen(&api, |r| event(r, "weekly_limit"));
        assert_eq!(report["profiles"], json!(["blue", "gold"]));
        assert_eq!(report["profile"], "blue");
        if full {
            assert_eq!(report["weekly"]["used_percent"], 0.);
        } else {
            assert_eq!(report["weekly"]["resets_at"], 1893456000);
        }
        assert!(!rig.path("launches").exists());
        control(&rig, &api, &["restart", "desk", "--profile", "gold"]);
        assert_eq!(linked(&api, 0)["profile"], "gold");
        assert_eq!(launches(&rig).len(), 1);
        runner.stop();
    }
}

#[test]
fn login_and_first_approval_give_local_repairs() {
    let (rig, api) = setup();
    fs::write(rig.path("blue/dead"), "").unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    let start = control(&rig, &api, &["start", "desk"]);
    assert!(start.contains("sign_in_required"));
    assert!(!rig.path("launches").exists());
    fs::remove_file(rig.path("blue/dead")).unwrap();
    fs::write(rig.path("approval"), "").unwrap();
    control(&rig, &api, &["restart", "desk"]);
    let approval = seen(&api, |r| r["login"] == "approval_required");
    assert!(approval["link"].is_null());
    fs::remove_file(rig.path("approval")).unwrap();
    control(&rig, &api, &["restart", "desk"]);
    seen(&api, |r| r["link"].is_string() || event(r, "exited"));
    let attempts = launches(&rig);
    let id = arg(&attempts[0], "--session-id");
    assert_eq!(arg(&attempts[1], "--session-id"), id);
    assert_eq!(
        Path::new(arg(&attempts[1], "--append-system-prompt-file")),
        rig.path("instructions")
    );
    linked(&api, 1);
    let log = text(&runner.stop()).1;
    assert_repair(&rig, &log, "claude auth login");
    assert_repair(&rig, &log, "claude --remote-control");
    for req in requests(&api, REPORT) {
        let body = String::from_utf8(req.body).unwrap();
        assert!(!body.contains("CLAUDE_CONFIG_DIR") && !body.contains("private-"));
    }
}

#[test]
fn outage_keeps_the_child_and_stop_supersedes_a_pending_retry() {
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    let first = linked(&api, 0);
    fs::write(rig.path("outage"), "").unwrap();
    // Twenty failed 15s polls, compressed in CI. Also allow a wall-clock run.
    if std::env::var_os("CM_TEST_LONG_OUTAGE").is_some() {
        thread::sleep(Duration::from_secs(300));
    } else {
        calls(&api, REPORT, requests(&api, REPORT).len() + 20);
    }
    fs::remove_file(rig.path("outage")).unwrap();
    let recovered = seen(&api, |r| event(r, "reconnected"));
    assert!(event(&recovered, "api_unavailable"));
    assert_eq!(recovered["link"], first["link"]);
    assert_eq!(launches(&rig).len(), 1);
    let pending = api.hold(1, |r| {
        r.path == REPORT && event(&r.json(), "retry_scheduled")
    });
    kill(&launches(&rig)[0][0]);
    seen(&api, |r| event(r, "retry_scheduled"));
    control(&rig, &api, &["stop", "desk"]);
    pending.send(()).unwrap();
    seen(&api, |r| r["state"] == "stopped");
    thread::sleep(Duration::from_secs(2));
    assert_eq!(launches(&rig).len(), 1);
    runner.stop();
}

#[test]
fn operator_links_only_the_live_process_session() {
    let (rig, api) = setup();
    fs::write(rig.path("bridge"), "").unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    let start = control(&rig, &api, &["start", "desk"]);
    let first = &launches(&rig)[0];
    let id = arg(first, "--session-id");
    let link = format!("https://claude.ai/code/session_{}", first[0]);
    assert!(start.contains(&link), "{start}");
    assert_eq!(linked(&api, 0)["link"], link);
    assert!(control(&rig, &api, &["list"]).contains(&link));

    // The old process leaves a matching sessionId in the same profile.
    fs::write(rig.path("delay"), "").unwrap();
    kill(&first[0]);
    assert!(seen(&api, |r| event(r, "retry_scheduled"))["link"].is_null());
    seen(&api, |r| r["state"] == "running" && r["restarts"] == 1);
    let before = requests(&api, REPORT).len();
    for req in &calls(&api, REPORT, before + 2)[before..] {
        assert!(req.json()["link"].is_null());
    }
    let retry = &launches(&rig)[1];
    assert_eq!(arg(retry, "--resume"), id);
    fs::remove_file(rig.path("delay")).unwrap();
    assert_eq!(
        linked(&api, 1)["link"],
        format!("https://claude.ai/code/session_{}", retry[0])
    );

    control(&rig, &api, &["stop", "desk"]);
    assert!(seen(&api, |r| r["state"] == "stopped")["link"].is_null());
    control(&rig, &api, &["restart", "desk", "--profile", "gold"]);
    let switched = linked(&api, 2);
    let next = &launches(&rig)[2];
    assert_ne!(arg(next, "--session-id"), id);
    assert_eq!(
        switched["link"],
        format!("https://claude.ai/code/session_{}", next[0])
    );
    let out = runner.stop();
    for req in requests(&api, REPORT) {
        let body = String::from_utf8(req.body).unwrap();
        assert!(!body.contains("private-") && !body.contains(id));
    }
    for output in [text(&out).0, text(&out).1] {
        assert!(!output.contains("private-") && !output.contains(id));
    }
}

#[test]
fn start_waits_for_a_delayed_link_and_times_out_on_silence() {
    let (rig, api) = setup();
    fs::write(rig.path("delay"), "").unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    let mut child = rig
        .cmd(&api)
        .args(["operator", "start", "desk"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let waiting = seen(&api, |r| r["state"] == "running");
    assert!(waiting["link"].is_null());
    assert!(child.try_wait().unwrap().is_none());
    fs::remove_file(rig.path("delay")).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        text(&out)
            .0
            .contains(linked(&api, 0)["link"].as_str().unwrap())
    );
    runner.stop();

    let api = StandIn::start(|req, _| {
        let view = json!({"name":"desk","wanted":{"profile":"blue","running":true,"restarts":1,"fresh":2},
            "notice":"not heard from since 123","last_heard":123});
        let answer = match req.method.as_str() {
            "POST" => json!({"changed":false,"message":"already requested","operator":view}),
            _ if req.path == "/v1/operators" => json!({"operators":[view]}),
            _ => view,
        };
        (200, answer.to_string())
    });
    let list = control(&rig, &api, &["list"]);
    assert!(list.contains("not heard from since 123") && list.contains("wants running on blue"));
    let start = Instant::now();
    let result = control(&rig, &api, &["start", "desk"]);
    assert!(start.elapsed() < WAIT && requests(&api, "/desk").len() > 1);
    assert!(
        result.contains("unchanged")
            && result.contains("not heard")
            && result.contains("operator list")
    );
}

#[test]
fn stop_during_admission_prevents_a_late_launch() {
    let (rig, api) = setup();
    tool(
        &rig.path("bin"),
        "codexbar",
        r#"
touch checking
while test ! -f release; do sleep .05; done
echo '[{"usage":{"secondary":{"usedPercent":1}}}]'
"#,
    );
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["fresh", "desk"]);
    until(|| rig.path("checking").exists().then_some(()));
    control(&rig, &api, &["stop", "desk"]);
    seen(&api, |r| r["state"] == "stopped");
    fs::write(rig.path("release"), "").unwrap();
    calls(&api, REPORT, requests(&api, REPORT).len() + 2);
    assert!(!rig.path("launches").exists());
    runner.stop();
}

#[test]
fn corrupt_saved_state_never_starts_another_chat() {
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    linked(&api, 0);
    runner.stop();
    fs::write(rig.path(".cm-operators/desk.json"), "broken").unwrap();
    let out = rig
        .cmd(&api)
        .args(["operator", "run", "--settings", "settings.toml"])
        .output()
        .unwrap();
    assert!(!out.status.success() && text(&out).1.contains("restore"));
    assert_eq!(launches(&rig).len(), 1);
}

#[test]
fn shared_settings_explain_profile_and_account_conflicts_together() {
    let (rig, api) = setup();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        "{}\n[reserve]\n'claude:first' = {{ weekly = 101 }}",
        settings
            .replace("[operator.desk]", "[operator.desk-2]")
            .replace("gold", "blue")
    ));
    let out = rig
        .cmd(&api)
        .args(["operator", "run", "--settings", "settings.toml"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let errors = text(&out).1;
    for problem in ["distinct label", "same account", "Delete [reserve]"] {
        assert!(errors.contains(problem), "{errors}");
    }
    assert!(!errors.contains("operator name"), "{errors}");
    assert!(api.requests().is_empty());
}

#[test]
fn a_new_fresh_request_hides_an_old_same_profile_link() {
    let (rig, _) = setup();
    for count in [1, 2] {
        let api = StandIn::start(move |req, _| {
            let mut view = json!({"name":"desk","wanted":{"profile":"blue","running":true,"restarts":0,"fresh":count},
            "seen":{"state":"running","since":123,"uptime_seconds":0,"restarts":0,"restarts_since":123,
            "profile":"blue","profiles":["blue"],"cm_version":"1.0.0","log":[],
            "link":"https://claude.ai/code/session_Old"}});
            if count == 2 {
                view["seen"]["log"] =
                    json!([{"event":"fresh_requested","at":123},{"event":"running","at":123}]);
            }
            if req.path == "/v1/operators" {
                (200, json!({"operators":[view]}).to_string())
            } else {
                view["history"] = json!(vec![
                    json!({"action":"fresh","profile":"blue","at":123,"actor":"desk"});
                    count
                ]);
                (200, view.to_string())
            }
        });
        let list = control(&rig, &api, &["list"]);
        assert!(
            !list.contains("session_Old") && list.contains("pending"),
            "{list}"
        );
    }
}

#[test]
fn operator_children_only_receive_the_subscription_environment() {
    let (rig, api) = setup();
    for tool_name in ["claude", "codexbar"] {
        let script = fs::read_to_string(rig.path(&format!("bin/{tool_name}"))).unwrap();
        let guard = r#"
if env | grep -Eq '^(OTEL_EXPORTER_|CM_TRACES_|OTEL_TRACES_EXPORTER=|CM_TOKEN_DIR=)|=private-fixture$' ||
    test "${PATH%%:*}" != "${HOME%/*}/bin" ||
    test "$CLAUDE_CONFIG_DIR" != "${HOME%/*}/blue" ||
    { test "$1" = --remote-control && test "$TERM:$FORCE_HYPERLINK" != xterm-256color:1; } ||
    test "$OTEL_LOGS_EXPORTER:$OTEL_METRICS_EXPORTER" != none:none ||
    test "$OTEL_LOG_USER_PROMPTS:$OTEL_LOG_ASSISTANT_RESPONSES:$OTEL_LOG_TOOL_CONTENT:$OTEL_LOG_TOOL_DETAILS:$OTEL_LOG_RAW_API_BODIES:$ENABLE_BETA_TRACING_DETAILED" != 0:0:0:0:0:0; then
    echo "$1 unexpected environment" >> "$HOME/checked"
else
    echo "$1" >> "$HOME/checked"
fi
"#;
        tool(&rig.path("bin"), tool_name, &format!("{guard}\n{script}"));
    }
    let mut command = rig.cmd(&api);
    for key in [
        "OP_SERVICE_ACCOUNT_TOKEN",
        "OPENAI_API_KEY",
        "GH_TOKEN",
        "ANTHROPIC_CUSTOM_HEADERS",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CONFIG_DIR",
        "TERM",
        "FORCE_HYPERLINK",
        "UNRELATED_SETTING",
    ] {
        command.env(key, "private-fixture");
    }
    let runner = Runner(Some(
        command
            .env("CM_OPERATOR_POLL_MS", "200")
            .env("OTEL_EXPORTER_OTLP_HEADERS", "authorization=fixture")
            .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "authorization=fixture")
            .env("CM_TRACES_HEADERS_FILE", "fixture")
            .env("OTEL_LOG_USER_PROMPTS", "1")
            .env("OTEL_LOG_ASSISTANT_RESPONSES", "1")
            .args(["operator", "run", "--settings", "settings.toml"])
            .process_group(0)
            .spawn()
            .unwrap(),
    ));
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    linked(&api, 0);
    fs::write(rig.path("blue/dead"), "").unwrap();
    fs::write(rig.path("expired"), "").unwrap();
    seen(&api, |r| r["login"] == "sign_in_required");
    runner.stop();
    let checked = fs::read_to_string(rig.path("home/checked")).unwrap();
    assert_eq!(checked, "auth\n--version\nusage\n--remote-control\nauth\n");
}

#[test]
fn idle_terminal_prompts_and_disconnects_survive_split_reads() {
    let (rig, api) = setup();
    fs::write(rig.path("approval"), "").unwrap();
    fs::write(rig.path("unterminated"), "").unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["fresh", "desk"]);
    seen(&api, |r| r["login"] == "approval_required");
    fs::remove_file(rig.path("approval")).unwrap();
    control(&rig, &api, &["restart", "desk"]);
    linked(&api, 1);
    fs::write(rig.path("disconnect"), "").unwrap();
    seen(&api, |r| r["state"] == "running" && r["link"].is_null());
    fs::remove_file(rig.path("disconnect")).unwrap();
    linked(&api, 1);
    assert_repair(&rig, &text(&runner.stop()).1, "claude --remote-control");
}

#[test]
fn chat_prose_cannot_change_status_but_a_confirmed_sign_out_can() {
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    let first = linked(&api, 0);
    fs::write(rig.path("reply"), "").unwrap();
    until(|| rig.path("replied").exists().then_some(()));
    let before = requests(&api, REPORT).len();
    for req in &calls(&api, REPORT, before + 4)[before..] {
        let report = req.json();
        assert_eq!(report["login"], "ready");
        assert_eq!(report["link"], first["link"]);
        assert_eq!(report["context_percent"], 23.);
        assert_eq!(report["activity"], "working");
    }
    fs::write(rig.path("blue/dead"), "").unwrap();
    fs::write(rig.path("expired"), "").unwrap();
    let failed = seen(&api, |r| r["login"] == "sign_in_required");
    assert!(failed["link"].is_null());
    let log = text(&runner.stop()).1;
    assert_repair(&rig, &log, "claude auth login");
    assert!(!log.contains("approval_required"), "{log}");
}

#[test]
fn a_link_alone_never_makes_an_empty_chat_resumable() {
    let (rig, api) = setup();
    fs::write(rig.path("empty"), "").unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    let first = &launches(&rig)[0];
    let id = arg(first, "--session-id");
    kill(&first[0]);
    seen(&api, |r| {
        r["restarts"] == 1 && (r["link"].is_string() || event(r, "exited"))
    });
    assert_eq!(arg(&launches(&rig)[1], "--session-id"), id);
    runner.stop();
    fs::remove_file(rig.path("empty")).unwrap();
    let runner = service(&rig, &api, true);
    linked(&api, 2);
    assert_eq!(arg(&launches(&rig)[2], "--session-id"), id);
    control(&rig, &api, &["stop", "desk"]);
    seen(&api, |r| r["state"] == "stopped");
    control(&rig, &api, &["start", "desk"]);
    linked(&api, 3);
    assert_eq!(arg(&launches(&rig)[3], "--resume"), id);
    runner.stop();
}

#[test]
fn a_lost_saved_session_needs_explicit_recovery() {
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["start", "desk"]);
    linked(&api, 0);
    let id = arg(&launches(&rig)[0], "--session-id").to_owned();
    runner.stop();
    fs::rename(rig.path("blue/projects"), rig.path("backup")).unwrap();
    let runner = service(&rig, &api, true);
    seen(&api, |r| r["state"] == "failing" || r["link"].is_string());
    let out = text(&runner.stop()).1;
    assert_eq!(arg(&launches(&rig)[1], "--resume"), id);
    assert!(
        out.contains("cm operator fresh desk") && !out.contains(&id),
        "{out}"
    );
}

#[test]
fn account_refusal_survives_a_dedicated_folder_and_a_low_gauge() {
    use sha2::{Digest, Sha256};
    let (rig, api) = setup();
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    let settings = rig.path("settings.toml").canonicalize().unwrap();
    let key = format!("{}\0{}", api.url, settings.display());
    let hash: String = Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = rig.path("state/cm/demo/refusals").join(hash);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("worker.json");
    let refusal =
        json!({"account":"claude:first","at":SystemTime::now(),"used_tokens":true,"hold":"Retry"});
    fs::write(&path, refusal.to_string()).unwrap();
    control(&rig, &api, &["start", "desk"]);
    let report = seen(&api, |r| r["state"] == "failing" || r["link"].is_string());
    assert_eq!(report["state"], "failing");
    assert!(!rig.path("launches").exists());
    assert_eq!(fs::read_to_string(&path).unwrap(), refusal.to_string());
    assert!(api.admissions()[0].json()["logins"][0]["refused_at"].is_number());
    control(&rig, &api, &["restart", "desk", "--profile", "gold"]);
    linked(&api, 0);
    refusals::age(&rig, "worker", 1801);
    control(&rig, &api, &["restart", "desk", "--profile", "blue"]);
    linked(&api, 1);
    assert!(api.admissions()[2].json()["logins"][0]["refused_at"].is_null());

    // A worker can leave a new refusal after the API has decided to start.
    let pending = api.hold(1, Request::quota_read);
    control(&rig, &api, &["restart", "desk"]);
    calls(&api, "/quota/admit", 4);
    let mut late = refusal;
    late["at"] = json!(SystemTime::now());
    fs::write(&path, late.to_string()).unwrap();
    pending.send(()).unwrap();
    seen(&api, |r| r["state"] == "failing");
    assert_eq!(launches(&rig).len(), 2);
    assert_eq!(fs::read_to_string(path).unwrap(), late.to_string());
    assert!(text(&runner.stop()).1.contains("vendor"));
}

#[test]
fn new_reserves_win_while_the_gauge_is_in_flight() {
    for window in ["weekly", "five_hour"] {
        let (rig, api) = setup();
        tool(
            &rig.path("bin"),
            "codexbar",
            r#"
touch checking
while test ! -f release; do sleep .05; done
echo '[{"usage":{"secondary":{"usedPercent":0},"primary":{"windowMinutes":300,"usedPercent":0,"resetsAt":"2030-01-01T00:00:00Z"}}}]'
"#,
        );
        let runner = service(&rig, &api, true);
        seen(&api, |_| true);
        control(&rig, &api, &["fresh", "desk"]);
        until(|| rig.path("checking").exists().then_some(()));
        reserve(&api, window, 0.);
        fs::write(rig.path("release"), "").unwrap();
        let report = seen(&api, |r| {
            matches!(r["state"].as_str(), Some("failing" | "running"))
        });
        assert_eq!(report["state"], "failing", "{window}");
        assert!(!rig.path("launches").exists());
        if window == "weekly" {
            assert!(event(&report, "weekly_limit"));
        } else {
            assert!(control(&rig, &api, &["list"]).contains("five-hour reset 1893456000"));
        }
        let log = text(&runner.stop()).1;
        assert!(log.contains(window), "{log}");
    }
}

#[test]
fn operator_never_uses_paid_expired_redirected_or_unavailable_admission() {
    for case in ["paid", "expired", "redirected", "unavailable"] {
        let (rig, api) = setup();
        api.on_quota(move |req, _| {
            let mut answer = quota::answer(req);
            match case {
                "paid" => {
                    answer =
                        serde_json::from_str(&quota::grant("claude:first", 4102444800)).unwrap();
                    answer["candidates"][0]["reading"] = json!({
                        "read_at": 123, "confidence":"exact",
                        "windows":[{"window":"weekly","used_percent":100.0,"resets_at":4102444800u64}]
                    });
                }
                "expired" => answer["until"] = json!(1),
                "redirected" => answer["account"] = json!("claude:second"),
                _ => return (503, "offline".into()),
            }
            (200, answer.to_string())
        });
        let runner = service(&rig, &api, true);
        seen(&api, |_| true);
        control(&rig, &api, &["fresh", "desk"]);
        let report = seen(&api, |r| r["state"] == "failing" || r["state"] == "running");
        assert_eq!(report["state"], "failing", "{case}");
        assert_eq!(event(&report, "weekly_limit"), case == "paid");
        if case == "paid" {
            assert_eq!(report["weekly"]["resets_at"], 4102444800u64);
        }
        assert!(!rig.path("launches").exists());
        runner.stop();
    }
}

#[test]
fn stop_during_quota_request_prevents_a_late_launch() {
    let (rig, api) = setup();
    let pending = api.hold(1, Request::quota_read);
    let runner = service(&rig, &api, true);
    seen(&api, |_| true);
    control(&rig, &api, &["fresh", "desk"]);
    calls(&api, "/quota/admit", 1);
    control(&rig, &api, &["stop", "desk"]);
    pending.send(()).unwrap();
    seen(&api, |r| r["state"] == "stopped");
    assert!(!rig.path("launches").exists());
    runner.stop();
}
