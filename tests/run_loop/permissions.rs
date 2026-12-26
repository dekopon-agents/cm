//! `permissions.toml`, from the file to each harness's arguments, its check against the installed
//! programs, and the loop's word on what was refused.

use super::adjudicate::{MOVES, YIELD, move_list, yield_line, yield_view};
use super::refusals::one_at_a_time;
use super::*;

/// In the folder above the lane table's.
const FILE: &str = "cards/permissions.toml";
const TRUSTED: &str = "The folder \"/srv/our things\" is ours.\nSo is C:\\tools.";
const PERMISSIONS: &str = r#"
trusted = ['''The folder "/srv/our things" is ours.
So is C:\tools.''']
allow = ["Running the tests."]
stop = ["Starting a release."]
look_at = [["git", "push"], ["example-deploy"]]
"#;
const RULES: &str = "prefix_rule(pattern=[\"git\",\"push\"], decision=\"prompt\")\n\
                     prefix_rule(pattern=[\"example-deploy\"], decision=\"prompt\")\n";

/// Each argument with a NUL after it, what Git sees and the rules, for the start named by `$n`.
const RECORD: &str = r#"
cat > /dev/null
n=$(($(ls "$HOME" | grep -c "^$me-args") + 1))
printf '%s\0' "$@" > "$HOME/$me-args-$n"
pwd -P > "$HOME/$me-folder-$n"
if [ -d .git ]; then git status --porcelain --untracked-files=all > "$HOME/$me-status"; fi
if [ -d .codex ]; then cat .codex/rules/cm.rules > "$HOME/$me-rules"; fi
if [ -f "$HOME/$me-event" ]; then cat "$HOME/$me-event"; fi
if [ -d .cm ]; then printf '{"ask":"test worker finished"}' > .cm/result.json; fi
"#;

const LINES: &str = r#"
[harnesses]
codex-exec = ["codex", "exec", "--json", "--skip-git-repo-check", "{permissions}", "-"]
claude-print = ["claude", "-p", "{permissions}", "--model", "{model}"]
"#;

impl Rig {
    fn permitted(&self, settings: &str) {
        for (lane, harness) in [("build", "codex-exec"), ("other", "claude-print")] {
            token(&self.path("tokens"), "demo", "work", Some(lane));
            tool(
                &self.path("bin"),
                harness.split('-').next().unwrap(),
                &format!("me={}\n{RECORD}", harness.split('-').next().unwrap()),
            );
        }
        self.lane_table(
            &[
                ("build", "codex-exec", "model-a", "high"),
                ("other", "claude-print", "claude-model-a", "high"),
            ],
            &[],
        );
        create(&self.path("home/.claude-green"));
        fs::write(self.path(FILE), PERMISSIONS).unwrap();
        self.settings(&format!(
            "[run]\nprofiles = ['green']\n{LINES}{PRICES}{settings}"
        ));
    }

    fn seen(&self, name: &str) -> String {
        fs::read_to_string(self.path(&format!("home/{name}")))
            .unwrap_or_else(|error| panic!("{name}: {error}"))
    }

    fn args(&self, name: &str, start: usize) -> Vec<String> {
        let args = self.seen(&format!("{name}-args-{start}"));
        let args = args.strip_suffix('\0').unwrap();
        args.split('\0').map(str::to_owned).collect()
    }

    fn check(&self, api: &StandIn) -> (bool, String) {
        let out = self
            .run_with_args(self.cmd(api), "60", &["--check"])
            .output();
        assert!(api.requests().is_empty());
        (out.status.success(), text(&out).1)
    }
}

/// The value Codex reads from a `-c` setting.
fn setting(args: &[String], key: &str) -> toml::Value {
    let found = args.windows(2).find_map(|pair| match pair {
        [flag, setting] if flag == "-c" => setting.strip_prefix(&format!("{key}=")),
        _ => None,
    });
    let value = found.unwrap_or_else(|| panic!("no {key}: {args:?}"));
    let table: toml::Table = toml::from_str(&format!("value = {value}")).unwrap();
    table["value"].clone()
}

fn assert_codex(rig: &Rig, start: usize) -> Vec<String> {
    let args = rig.args("codex", start);
    let at = args.iter().position(|arg| arg == "--ignore-user-config");
    let at = at.unwrap_or_else(|| panic!("{args:?}"));
    let fixed = [
        "--ignore-user-config",
        "--strict-config",
        "-s",
        "danger-full-access",
    ];
    assert_eq!(args[at..at + 4], fixed);
    assert!(!args.iter().any(|arg| arg == "{permissions}"), "{args:?}");
    let said = |key| setting(&args, key).as_str().unwrap().to_owned();
    assert_eq!(said("approval_policy"), "on-request");
    assert_eq!(said("approvals_reviewer"), "auto_review");
    let policy = said("auto_review.policy");
    for sentence in [TRUSTED, "Running the tests.", "Starting a release."] {
        assert!(policy.contains(&format!("\n- {sentence}")), "{policy}");
    }
    let folder = rig.seen(&format!("codex-folder-{start}"));
    let trusted = json!({folder.trim_end(): {"trust_level": "trusted"}});
    assert_eq!(json!(setting(&args, "projects")), trusted);
    let rules = rig.seen("codex-rules");
    assert!(rules.ends_with(RULES), "{rules}");
    args
}

fn claude_settings(args: &[String]) -> Value {
    let at = args.iter().position(|arg| arg == "--permission-mode");
    let at = at.unwrap_or_else(|| panic!("{args:?}"));
    assert_eq!(
        args[at..at + 5],
        [
            "--permission-mode",
            "auto",
            "--setting-sources",
            "project",
            "--settings"
        ]
    );
    serde_json::from_str(&args[at + 5]).unwrap()
}

#[test]
fn both_harnesses_get_the_files_sentences_whole_and_an_edit_at_the_next_start() {
    let rig = Rig::new();
    // The repository has a rules file of its own.
    let own = "prefix_rule(pattern=[\"ls\"], decision=\"allow\")\n";
    commit(
        &rig.path("work"),
        &[(".codex/rules/own.rules", own)],
        "own rules",
    );
    sh(&rig.path("work"), &["push", "-q", "origin", "HEAD:main"]);
    rig.permitted("");
    let hooks = json!({"env": {"A": "b"}, "hooks": {}});
    fs::write(rig.path("cards/claude-settings.json"), hooks.to_string()).unwrap();
    let state = rig.basic(vec![
        lane("build", &["one", "two"], 1, 0),
        lane("other", &["three", "four"], 1, 0),
    ]);
    let (file, asks) = (rig.path(FILE), Cell::new(0));
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/asks") {
            asks.set(asks.get() + 1);
            if asks.get() == 2 {
                let edited = PERMISSIONS.replace("allow = [", "allow = [\"Added later.\", ");
                fs::write(&file, edited).unwrap();
            }
        }
        // The second card of each lane waits for the edit.
        if req.path == DEMAND && asks.get() < 2 {
            let started = |lane| state.starts.borrow().contains_key(lane);
            let first = |name, card| lane(name, &[card], u32::from(!started(name)), 0);
            let lanes = [first("build", "one"), first("other", "three")];
            return (200, json!({ "lanes": lanes }).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 4);
    runner.stop();

    let first = assert_codex(&rig, 1);
    assert_eq!(rig.seen("codex-status"), "");
    let folder = PathBuf::from(rig.seen("codex-folder-1").trim_end());
    assert_eq!(
        fs::read_to_string(folder.join(".codex/rules/own.rules")).unwrap(),
        own
    );
    let policy = |args: &[String]| setting(args, "auto_review.policy").to_string();
    assert!(!policy(&first).contains("Added later."));
    assert!(policy(&rig.args("codex", 2)).contains("Added later."));

    let first = claude_settings(&rig.args("claude", 1));
    let mut expected = hooks;
    expected["autoMode"] = json!({"environment": ["$defaults", TRUSTED],
        "allow": ["$defaults", "Running the tests."],
        "soft_deny": ["$defaults", "Starting a release."]});
    assert_eq!(first, expected);
    let second = claude_settings(&rig.args("claude", 2));
    assert_eq!(
        second["autoMode"]["allow"],
        json!(["$defaults", "Added later.", "Running the tests."])
    );
    assert_eq!(rig.seen("claude-status"), "");
}

/// Codex and Claude as they print a refusal. The long command is cut at 200 characters.
#[test]
fn each_refused_command_is_a_line_in_the_loops_log_and_counted_with_the_run() {
    let rig = Rig::new();
    rig.permitted("");
    let long = format!("example-deploy {}", "x".repeat(400));
    let item = |id: &str, event: &str, status: &str, command: &str| {
        json!({"type": event, "item": {"id": id, "type": "command_execution",
            "command": format!("/bin/zsh -lc '{command}'"), "aggregated_output": "",
            "exit_code": null, "status": status}})
        .to_string()
    };
    let codex = [
        json!({"type": "thread.started", "thread_id": "thread-1"}).to_string(),
        item(
            "item_0",
            "item.started",
            "in_progress",
            "git push origin one",
        ),
        item(
            "item_0",
            "item.completed",
            "declined",
            "git push origin one",
        ),
        item("item_1", "item.completed", "completed", "git status"),
        item("item_2", "item.completed", "declined", &long),
        json!({"type": "turn.completed", "usage": {"input_tokens": 1,
            "cached_input_tokens": 0, "output_tokens": 1}})
        .to_string(),
    ];
    fs::write(rig.path("home/codex-event"), codex.join("\n") + "\n").unwrap();
    let claude = json!({"type": "result", "subtype": "success", "is_error": false,
        "session_id": "session-1", "result": "Done", "total_cost_usd": 0.1,
        "usage": {"input_tokens": 1, "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0, "output_tokens": 1},
        "permission_denials": [
            {"tool_name": "Bash", "tool_use_id": "call-1",
                "tool_input": {"command": "pkill\n-f example", "description": "Stop it"}},
            {"tool_name": "WebFetch", "tool_use_id": "call-2",
                "tool_input": {"url": "https://example.invalid"}}]});
    fs::write(rig.path("home/claude-event"), format!("{claude}\n")).unwrap();
    let api = rig
        .basic(vec![
            lane("build", &["one"], 1, 0),
            lane("other", &["two"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 2);
    let passes = requests(&api, DEMAND).len();
    calls(&api, DEMAND, passes + 3);
    let log = text(&runner.stop()).1;
    let cut: String = long.chars().take(200).collect();
    for (lane, card, command) in [
        ("build", "one", "git push origin one"),
        ("build", "one", &cut),
        ("other", "two", "pkill -f example"),
        ("other", "two", "WebFetch"),
    ] {
        let line = format!(
            "cm run: lane {lane}, card {card}: refused `{command}`. permissions.toml is the place to allow it"
        );
        let said = messages(&log).filter(|said| *said == line).count();
        assert_eq!(said, 1, "{line}\n{log}");
    }
    assert_eq!(log.matches(": refused `").count(), 4, "{log}");
    let spend = fs::read_to_string(rig.path("state/cm/spend.jsonl")).unwrap();
    let rows: Vec<Value> = (spend.lines())
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["shape"]["refused"], 2, "{row}");
    }
}

#[test]
fn an_adjudicator_gets_them_in_a_folder_that_is_no_checkout() {
    let rig = Rig::new();
    fs::write(rig.path("skill.md"), "Escalate.").unwrap();
    rig.permitted(&format!(
        "[adjudicate]\nskill = {:?}\n[adjudicate.epochs.demo]\n\
         harness = 'codex-exec'\nmodel = 'model-a'\neffort = 'high'\n",
        rig.path("skill.md")
    ));
    let declined = json!({"type": "item.completed", "item": {"id": "item_0",
        "type": "command_execution", "command": "git push", "status": "declined"}});
    fs::write(rig.path("home/codex-event"), format!("{declined}\n")).unwrap();
    let state = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        if let Some(card) = path.strip_prefix("/v1/epochs/demo/cards/") {
            return (200, yield_view(card).to_string());
        }
        match path {
            "/v1/epochs/demo/yields" => {
                (200, json!({"yields": [yield_line(YIELD, 41)]}).to_string())
            }
            MOVES => (200, move_list(YIELD).to_string()),
            _ => state.answer(req),
        }
    });
    let runner = rig.run(&api, "60");
    let runs = "/v1/epochs/demo/runs";
    calls(&api, runs, 1);
    let log = text(&runner.stop()).1;
    let args = assert_codex(&rig, 1);
    assert!(args.iter().any(|arg| arg == "--skip-git-repo-check"));
    assert!(!rig.path("home/codex-status").exists());
    assert_eq!(requests(&api, runs)[0].json()["shape"]["refused"], 1);
    // The loop may have ended before the session did. The next pass of any loop says it.
    let log = match log.contains(": refused `") {
        true => log,
        false => {
            let passes = requests(&api, DEMAND).len();
            let runner = rig.run(&api, "60");
            calls(&api, DEMAND, passes + 1);
            log + &text(&runner.stop()).1
        }
    };
    let line = format!("cm run: lane adjudicate, card {YIELD}: refused `git push`. permissions");
    assert_eq!(log.matches(&line).count(), 1, "{log}");
}

/// Programs that answer the check as the real ones do.
const CODEX: &str = r#"
printf '%s\n' "$*" >> "$HOME/codex-checked"
case "$*" in
    --version) echo 'codex-cli 1.2.3' ;;
    *"features list") [ "$(cd "$CODEX_HOME" && pwd -P)" = "$(pwd -P)" ] && [ -z "$(ls "$CODEX_HOME")" ] ;;
    "execpolicy check --rules "*) grep -q prefix_rule "$4" && echo '{"decision":"prompt"}' ;;
    *) exit 9 ;;
esac
"#;
const CLAUDE: &str = r#"
case "$*" in
    --version) echo '4.5.6 (Claude Code)' ;;
    "--setting-sources project --settings "*" auto-mode config")
        printf '%s' "$4" | sed 's/.*"autoMode"://; s/}$//' ;;
    *) exit 9 ;;
esac
"#;

#[test]
fn the_check_tries_the_settings_on_each_installed_program() {
    let rig = Rig::new();
    rig.permitted("");
    let api = rig.basic(vec![]).serve();
    let programs = |codex: &str, claude: &str| {
        tool(&rig.path("bin"), "codex", codex);
        tool(&rig.path("bin"), "claude", claude);
    };
    programs(CODEX, CLAUDE);
    let (taken, error) = rig.check(&api);
    assert!(taken, "{error}");
    let checked = rig.seen("codex-checked");
    assert!(
        checked.contains("-c approval_policy=\"on-request\" "),
        "{checked}"
    );
    assert!(!checked.contains("--strict-config"), "{checked}");
    assert!(checked.contains(" git push\n") && checked.contains(" example-deploy\n"));

    let codex = "codex (codex-cli 1.2.3) does not take the settings from permissions.toml: ";
    let claude = "claude (4.5.6 (Claude Code)) does not take the settings from permissions.toml: ";
    let refusing = CODEX.replace(
        "*\"features list\") ",
        "*\"features list\") echo 'unknown field `auto_review.policy`' >&2; exit 1; ",
    );
    let allowing = CODEX.replace(r#""decision":"prompt""#, r#""decision":"allow""#);
    let forgetful = CLAUDE.replace("sed '", "sed 's/Starting a release.//; ");
    let broken = CLAUDE.replace(
        "printf '%s' \"$4\" |",
        "echo 'no such command' >&2; exit 3;",
    );
    for (codex_stub, claude_stub, said) in [
        (
            refusing.as_str(),
            CLAUDE,
            format!(
                "harness codex-exec: {codex}unknown field `auto_review.policy` (exit status: 1)"
            ),
        ),
        (
            &allowing,
            CLAUDE,
            format!(
                "harness codex-exec: {codex}its rule for \"git push\" answers {{\"decision\":\"allow\"}}"
            ),
        ),
        (
            CODEX,
            &forgetful,
            format!(
                "harness claude-print: {claude}`auto-mode config` leaves this out of soft_deny: \"Starting a release.\""
            ),
        ),
        (
            CODEX,
            &broken,
            format!("harness claude-print: {claude}no such command (exit status: 3)"),
        ),
    ] {
        programs(codex_stub, claude_stub);
        let (taken, error) = rig.check(&api);
        assert!(!taken && error.contains(&said), "{said}\n{error}");
    }
}

#[test]
fn the_check_names_what_is_wrong_with_the_file_or_the_line() {
    let rig = Rig::new();
    rig.permitted("");
    tool(&rig.path("bin"), "codex", CODEX);
    tool(&rig.path("bin"), "claude", CLAUDE);
    let api = rig.basic(vec![]).serve();
    let refused = |said: &str| {
        let (taken, error) = rig.check(&api);
        assert!(!taken && error.contains(said), "{said}\n{error}");
        error
    };
    fs::write(rig.path(FILE), "allowed = ['Anything.']\n").unwrap();
    let error = refused("unknown field `allowed`");
    // Said of the lane, and not again of its harness.
    assert_eq!(
        error.matches("harness codex-exec asks").count(),
        1,
        "{error}"
    );
    fs::remove_file(rig.path(FILE)).unwrap();
    refused("lane build: harness codex-exec asks for {permissions}: ");
    refused("cards/permissions.toml: No such file");

    fs::write(rig.path(FILE), PERMISSIONS).unwrap();
    let claude = rig.path("cards/claude-settings.json");
    fs::write(&claude, r#"{"autoMode": {}}"#).unwrap();
    refused("claude-settings.json: autoMode comes from permissions.toml");
    fs::remove_file(claude).unwrap();

    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace(r#"["codex", "#, r#"["wrapper", "#));
    refused("harness codex-exec: no argument names the program codex");
    rig.settings(&settings.replace("[harnesses]", "[harnesses]\nmine = ['x', '{permissions}']"));
    refused("harness mine asks for {permissions}, which cm fills only for");
    rig.settings(&settings);
    let (taken, error) = rig.check(&api);
    assert!(taken, "{error}");
}

/// A start whose program refuses a setting ends as any failed worker does, with its words.
#[test]
fn a_start_the_program_refuses_gives_the_card_back_and_the_repositorys_own_file_stays() {
    let rig = Rig::new();
    rig.permitted("");
    tool(
        &rig.path("bin"),
        "codex",
        "echo 'unknown configuration field' >&2; exit 1",
    );
    let api = one_at_a_time(rig.basic(vec![lane("build", &["one"], 1, 0)]), Api::answer);
    let runner = rig.run(&api, "60");
    let release = calls(&api, "/release", 1)[0].json();
    runner.stop();
    let reason = release["reason"].as_str().unwrap();
    assert!(
        reason.contains("the worker's command failed: exit status: 1"),
        "{reason}"
    );
    let log = fs::read_dir(rig.path("logs/build")).unwrap();
    let log = log
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "log"));
    let log = fs::read_to_string(log.unwrap()).unwrap();
    assert!(log.contains("unknown configuration field"), "{log}");

    // cm's own file name, taken by the repository: the start stops and the file stays.
    let rig = Rig::new();
    let own = "# ours\n";
    commit(
        &rig.path("work"),
        &[(".codex/rules/cm.rules", own)],
        "own rules",
    );
    sh(&rig.path("work"), &["push", "-q", "origin", "HEAD:main"]);
    rig.permitted("");
    let api = one_at_a_time(rig.basic(vec![lane("build", &["one"], 1, 0)]), Api::answer);
    let runner = rig.run(&api, "60");
    let release = calls(&api, "/release", 1)[0].json();
    runner.stop();
    let reason = release["reason"].as_str().unwrap();
    assert!(
        reason.contains("cm.rules is the repository's own"),
        "{reason}"
    );
    assert!(!rig.path("home/codex-args-1").exists());
}
