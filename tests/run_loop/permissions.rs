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

/// In `claude-settings.json`, and on a command line that was refused.
const SECRET: &str = "made-up-secret-7";

/// Each argument with a NUL after it, what Git sees and the rules, for the start named by `$n`.
/// Claude's settings file and who may read it, and what `ps` shows of the cm that started it.
/// The program prints its events once `hold` is gone.
const RECORD: &str = r#"
case "$*" in "auth status"|"login status") exit 2 ;; esac
cat > /dev/null
n=$(($(ls "$HOME" | grep -c "^$me-args") + 1))
printf '%s\0' "$@" > "$HOME/$me-args-$n"
pwd -P > "$HOME/$me-folder-$n"
if [ -d .git ]; then git status --porcelain --untracked-files=all > "$HOME/$me-status"; fi
if [ -d .codex ]; then cat .codex/rules/cm.rules > "$HOME/$me-rules"; fi
last=
for arg; do
    if [ "$last" = --settings ]; then
        cat "$arg" > "$HOME/$me-settings-$n"
        ls -l "$arg" | cut -c1-10 > "$HOME/$me-mode"
    fi
    last=$arg
done
ps -ww -o args= -p "$PPID" >> "$HOME/cm-args"
: > "$HOME/$me-ready"
while [ -e "$HOME/hold" ]; do sleep 0.05; done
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

    fn secret_setting(&self) -> Value {
        let settings = json!({"env": {"TOKEN": SECRET}, "hooks": {}});
        let path = self.path("cards/claude-settings.json");
        fs::write(path, settings.to_string()).unwrap();
        settings
    }

    /// Neither the program's arguments nor those of the cm that started it hold the secret.
    fn no_argument_holds_the_secret(&self) {
        let workers = self.seen("cm-args");
        assert!(workers.contains("--permissions "), "{workers}");
        for entry in fs::read_dir(self.path("home")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if name.contains("-args") {
                let args = fs::read_to_string(&path).unwrap();
                assert!(!args.contains(SECRET), "{name}: {args}");
            }
        }
    }

    /// The settings that start `start` of Claude read from the file its arguments name.
    fn claude_settings(&self, start: usize) -> Value {
        let args = self.args("claude", start);
        let at = args.iter().position(|arg| arg == "--permission-mode");
        let at = at.unwrap_or_else(|| panic!("{args:?}"));
        let folder = self.seen(&format!("claude-folder-{start}"));
        let file = format!("{}/.cm/claude-settings.json", folder.trim_end());
        assert_eq!(
            args[at..at + 6],
            [
                "--permission-mode",
                "auto",
                "--setting-sources",
                "project",
                "--settings",
                &file
            ]
        );
        assert_eq!(self.seen("claude-mode"), "-rw-------\n");
        serde_json::from_str(&self.seen(&format!("claude-settings-{start}"))).unwrap()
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
    let mut expected = rig.secret_setting();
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

    let first = rig.claude_settings(1);
    expected["autoMode"] = json!({"environment": ["$defaults", TRUSTED],
        "allow": ["$defaults", "Running the tests."],
        "soft_deny": ["$defaults", "Starting a release."]});
    assert_eq!(first, expected);
    let second = rig.claude_settings(2);
    assert_eq!(
        second["autoMode"]["allow"],
        json!(["$defaults", "Added later.", "Running the tests."])
    );
    assert_eq!(rig.seen("claude-status"), "");
    rig.no_argument_holds_the_secret();
}

fn claude_event(denials: Value) -> String {
    json!({"type": "result", "subtype": "success", "is_error": false,
        "session_id": "session-1", "result": "Done", "total_cost_usd": 0.1,
        "usage": {"input_tokens": 1, "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0, "output_tokens": 1},
        "permission_denials": denials})
    .to_string()
        + "\n"
}

/// Codex and Claude as they print a refusal. The loop ends before its workers do, so the file
/// that carries each line can be read before the next loop takes it.
#[test]
fn a_run_with_refused_commands_is_one_line_with_no_part_of_them_and_counted() {
    let rig = Rig::new();
    rig.permitted("");
    let item = |id: &str, event: &str, status: &str, command: &str| {
        json!({"type": event, "item": {"id": id, "type": "command_execution",
            "command": format!("/bin/zsh -lc '{command}'"), "aggregated_output": "",
            "exit_code": null, "status": status}})
        .to_string()
    };
    let push = format!("git push https://{SECRET}@example.invalid/one");
    let codex = [
        json!({"type": "thread.started", "thread_id": "thread-1"}).to_string(),
        item("item_0", "item.started", "in_progress", &push),
        item("item_0", "item.completed", "declined", &push),
        item("item_1", "item.completed", "completed", "git status"),
        item("item_2", "item.completed", "declined", "example-deploy"),
        json!({"type": "turn.completed", "usage": {"input_tokens": 1,
            "cached_input_tokens": 0, "output_tokens": 1}})
        .to_string(),
    ];
    let codex = codex.join("\n") + "\n";
    let claude = claude_event(json!([
        {"tool_name": "Bash", "tool_use_id": "call-1",
            "tool_input": {"command": format!("deploy\n--token {SECRET}"), "description": "Go"}},
        {"tool_name": "WebFetch", "tool_use_id": "call-2",
            "tool_input": {"url": "https://example.invalid"}}]));
    fs::write(rig.path("home/codex-event"), &codex).unwrap();
    fs::write(rig.path("home/claude-event"), &claude).unwrap();
    fs::write(rig.path("home/hold"), "").unwrap();
    let api = rig
        .basic(vec![
            lane("build", &["one"], 1, 0),
            lane("other", &["two"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "1");
    for name in ["home/codex-ready", "home/claude-ready"] {
        until(|| rig.path(name).exists().then_some(()));
    }
    let first = text(&runner.stop()).1;
    fs::remove_file(rig.path("home/hold")).unwrap();
    calls(&api, "/asks", 2);

    let dir = fs::read_dir(rig.path("state/cm/demo/refusals")).unwrap();
    let mut lines: Vec<String> = dir
        .flat_map(|key| fs::read_dir(key.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "commands"))
        .map(|path| serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap())
        .collect();
    lines.sort();
    assert_eq!(lines.len(), 2, "{lines:?}");

    let runner = rig.run(&api, "1");
    let passes = requests(&api, DEMAND).len();
    calls(&api, DEMAND, passes + 3);
    let log = first + &text(&runner.stop()).1;
    for (line, lane, card, printed) in [
        (&lines[0], "build", "one", &codex),
        (&lines[1], "other", "two", &claude),
    ] {
        let start =
            format!("lane {lane}, card {card}: its harness refused 2 commands, printed in ");
        let own = (line.strip_prefix(&start))
            .and_then(|rest| rest.strip_suffix(". permissions.toml is the place to allow them"));
        let own = PathBuf::from(own.unwrap_or_else(|| panic!("{line}")));
        assert!(own.is_absolute() && own.parent().unwrap().ends_with(format!("logs/{lane}")));
        let own = fs::read_to_string(own).unwrap();
        assert!(own.contains(printed.as_str()), "{own}");
        let copies = |text: &str| text.matches(SECRET).count();
        assert_eq!(copies(&own), copies(printed), "{own}");
        assert!(!line.contains(SECRET), "{line}");
        let line = format!("cm run: {line}");
        assert_eq!(
            messages(&log).filter(|said| *said == line).count(),
            1,
            "{log}"
        );
    }
    assert_eq!(log.matches("harness refused").count(), 2, "{log}");
    assert!(!log.contains(SECRET), "{log}");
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
    let declined = json!({"type": "item.completed", "item": {"id": "item_0",
        "type": "command_execution", "command": format!("deploy {SECRET}"),
        "status": "declined"}});
    let rig = adjudicated("codex-exec", "model-a", &format!("{declined}\n"));
    let args = assert_codex(&rig, 1);
    assert!(args.iter().any(|arg| arg == "--skip-git-repo-check"));

    let denied = json!([{"tool_name": "Bash", "tool_use_id": "call-1",
        "tool_input": {"command": format!("deploy {SECRET}")}}]);
    let rig = adjudicated("claude-print", "claude-model-a", &claude_event(denied));
    assert_eq!(rig.claude_settings(1)["env"]["TOKEN"], SECRET);
    rig.no_argument_holds_the_secret();
}

/// One session of `harness`, which prints `event` with one refused command.
fn adjudicated(harness: &str, model: &str, event: &str) -> Rig {
    let name = harness.split('-').next().unwrap();
    let rig = Rig::new();
    rig.secret_setting();
    fs::write(rig.path("skill.md"), "Escalate.").unwrap();
    rig.permitted(&format!(
        "[adjudicate]\nskill = {:?}\n[adjudicate.epochs.demo]\n\
         harness = '{harness}'\nmodel = '{model}'\neffort = 'high'\n",
        rig.path("skill.md")
    ));
    fs::write(rig.path(&format!("home/{name}-event")), event).unwrap();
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
    assert!(!rig.path(&format!("home/{name}-status")).exists());
    assert_eq!(requests(&api, runs)[0].json()["shape"]["refused"], 1);
    // The loop may have ended before the session did. The next pass of any loop says it.
    let log = match log.contains("harness refused") {
        true => log,
        false => {
            let passes = requests(&api, DEMAND).len();
            let runner = rig.run(&api, "60");
            calls(&api, DEMAND, passes + 1);
            log + &text(&runner.stop()).1
        }
    };
    let line = format!(
        "cm run: lane adjudicate, card {YIELD}: its harness refused 1 command, printed in "
    );
    assert_eq!(log.matches(&line).count(), 1, "{log}");
    assert!(!log.contains(SECRET), "{log}");
    rig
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
printf '%s\n' "$*" >> "$HOME/claude-checked"
case "$*" in
    --version) echo '4.5.6 (Claude Code)' ;;
    "--setting-sources project --settings "*" auto-mode config")
        grep -o '"TOKEN":"[^"]*"' "$4" > "$HOME/claude-token"
        ls -l "$4" | cut -c1-10 > "$HOME/claude-mode"
        sed 's/.*"autoMode":\({[^}]*}\).*/\1/' "$4" ;;
    *) exit 9 ;;
esac
"#;

#[test]
fn the_check_tries_the_settings_on_each_installed_program() {
    let rig = Rig::new();
    rig.permitted("");
    rig.secret_setting();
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
    let checked = rig.seen("claude-checked");
    assert!(
        checked.contains("/.cm/claude-settings.json auto-mode config\n"),
        "{checked}"
    );
    assert!(!checked.contains(SECRET), "{checked}");
    assert!(rig.seen("claude-token").contains(SECRET));
    assert_eq!(rig.seen("claude-mode"), "-rw-------\n");

    let codex = "codex (codex-cli 1.2.3) does not take the settings from permissions.toml: ";
    let claude = "claude (4.5.6 (Claude Code)) does not take the settings from permissions.toml: ";
    let refusing = CODEX.replace(
        "*\"features list\") ",
        "*\"features list\") echo 'unknown field `auto_review.policy`' >&2; exit 1; ",
    );
    let allowing = CODEX.replace(r#""decision":"prompt""#, r#""decision":"allow""#);
    let forgetful = CLAUDE.replace("sed '", "sed 's/Starting a release.//; ");
    let broken = CLAUDE.replace("sed '", "echo 'no such command' >&2; exit 3; sed '");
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
        reason.contains("the builder's command failed: exit status: 1"),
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
