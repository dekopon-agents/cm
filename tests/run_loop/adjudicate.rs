//! The adjudication duty: a session per yield, its own tokens, the skill as read, retries of
//! sessions that end without a move, and the loop's own escalation after the limit.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::sync::{Arc, Mutex};

pub(super) const YIELD: &str = "a~bug~1";
const YIELDS: &str = "/v1/epochs/demo/yields";
pub(super) const MOVES: &str = "/v1/epochs/demo/yields/a~bug~1/moves";

/// The skill as campaign-trail would keep it, with what a rewrite could lose: trailing
/// spaces, a tab, a section sign and no newline at the end.
const SKILL: &str = "# cm-adjudicator  \n\n\tEscalate anything in §5 (\"Always ask\").\n\
                     Example: cm decide --generation 3 --reason x";

/// The session: it keeps what it was handed and, when told to, waits or escalates with the
/// `cm` on its PATH.
const SESSION: &str = r#"
cat > prompt-seen
ls "$CM_TOKEN_DIR" > epochs-seen
ls "$CM_TOKEN_DIR/demo" > tokens-seen
cp "$CM_TOKEN_DIR/demo/@adjudicate.jwt" adjudicate-seen.jwt
printf 'kit=%s %s epoch=%s model=%s effort=%s\n' "$1" "$2" "$CM_EPOCH" "$CM_MODEL" "$CM_EFFORT"
if [ -f "$HOME/hold-session" ]; then
    touch session-ready
    i=0
    while [ ! -f "$HOME/end-session" ] && [ "$i" -lt 600 ]; do
        sleep .05
        i=$((i + 1))
    done
fi
if [ -f "$HOME/decide" ]; then
    sha=$(cm packet --card a~bug~1 | tail -n 1 | cut -d ' ' -f 2)
    printf 'rule = "r"\n' > why.toml
    cm escalate --card a~bug~1 --why-file why.toml --packet-sha256 "$sha"
fi
"#;

/// Codex exec as far as a session needs it: it refuses a schema file that is not there and a
/// folder that is no Git checkout unless told to skip the check, reports a million input
/// tokens, and escalates when told to.
const CODEX: &str = r#"
if [ "$*" = "login status" ]; then exit 2; fi
cat > prompt-seen
if test -f "$CODEX_HOME/AGENTS.md"; then touch personal; fi
printf '%s\n' "$@" > args-seen
prev=
skip=
for arg in "$@"; do
    if [ "$prev" = --output-schema ] && [ ! -f "$arg" ]; then
        echo "Failed to read output schema file $arg: No such file or directory" >&2
        exit 1
    fi
    [ "$arg" = --skip-git-repo-check ] && skip=1
    prev=$arg
done
if [ -z "$skip" ]; then
    echo 'Not inside a trusted directory and --skip-git-repo-check was not specified.' >&2
    exit 1
fi
cp "$CM_TOKEN_DIR/demo/@adjudicate.jwt" adjudicate-seen.jwt
echo '{"type":"thread.started","thread_id":"thread-j"}'
mkdir -p "$CODEX_HOME/sessions"
printf '%s\n' '{"type":"session_meta","payload":{"id":"thread-j"}}' '{"type":"turn_context","payload":{"turn_id":"j","model":"actual-j","effort":"low"}}' > "$CODEX_HOME/sessions/rollout-date-thread-j.jsonl"
echo '{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}}'
if [ -f "$HOME/decide" ]; then
    sha=$(cm packet --card a~bug~1 | tail -n 1 | cut -d ' ' -f 2)
    printf 'rule = "r"\n' > why.toml
    cm escalate --card a~bug~1 --why-file why.toml --packet-sha256 "$sha"
fi
"#;

/// Two dollars a million input tokens, for `model-j`.
const PRICE: &str = "[prices.model-j]\ninput = 2\ncached_input = 0\ncache_write = 0\noutput = 0\n";

pub(super) fn yield_line(card: &str, opened: u64) -> Value {
    json!({"card": card, "kind": "round_cap", "lane": "disputes", "subject": "a",
        "opened": opened, "age": 60})
}

pub(super) fn yield_view(card: &str) -> Value {
    let mut view = json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 3, "notes": [],
        "role": {"kind": "bug", "why": "cap_rounds",
            "reason": "Round two said fix: no test covers the empty lane.",
            "filed": {"kind": "hand", "body": "ab12"}},
        "seat": {"band": "bug", "position": 1},
        "standing": {"kind": "planned"}, "submissions": 0},
        "history": [],
        "line": {"card": card, "lane": "disputes", "stale": [], "state": "planned", "waits_on": []},
        "lineage": "l-1"});
    if card == YIELD {
        view["line"]["subject"] = json!("a");
    } else if card == "a" {
        view["detail"]["role"] = json!({"kind":"work","pin":1,"moves":0,"commits":[],
            "file":{"reference":"card/a@rev","hash":"01"},
            "relies_on":[{"reference":"rule/test@rev","hash":"02"}]});
    }
    view
}

/// The moves the API offers on a yield.
pub(super) fn move_list(card: &str) -> Value {
    json!({"card": card, "kind": "round_cap",
                    "moves": [
                        {"move": "drop", "step": "cancel_card", "card": "a", "dependents": "cancel",
                            "writes": {"repeated": false, "receipt": {"kind": "cancelled", "cards": ["a"]}, "opened": []}},
                        {"move": "escalate", "step": "file_bug", "card": card,
                            "writes": {"repeated": false, "receipt": {"kind": "filed", "bug": "b"}, "opened": ["b"]}}],
                    "refused": []})
}

/// The yields listed now; a move on one takes it off the list.
fn serve(rig: &Rig, yields: Vec<Value>) -> (StandIn, Arc<Mutex<Vec<Value>>>) {
    serve_with_workers(rig.basic(vec![]), yields)
}

fn serve_with_workers(state: Api, yields: Vec<Value>) -> (StandIn, Arc<Mutex<Vec<Value>>>) {
    let listed = Arc::new(Mutex::new(yields));
    let kept = listed.clone();
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        let card = path.strip_prefix("/v1/epochs/demo/cards/");
        let moved = path
            .strip_prefix("/v1/epochs/demo/yields/")
            .and_then(|rest| rest.strip_suffix("/moves"));
        match (req.method.as_str(), card, moved) {
            ("GET", Some(card), _) => (200, yield_view(card).to_string()),
            ("GET", _, Some(card)) => (200, move_list(card).to_string()),
            ("POST", _, Some(card)) => {
                kept.lock().unwrap().retain(|line| line["card"] != card);
                let filed = json!({"repeated": false,
                    "receipt": {"kind": "filed", "bug": format!("{card}~bug~1")},
                    "opened": [format!("{card}~bug~1")]});
                (200, filed.to_string())
            }
            _ if path == YIELDS => {
                let yields = kept.lock().unwrap().clone();
                (200, json!({ "yields": yields }).to_string())
            }
            _ => state.answer(req),
        }
    });
    (api, listed)
}

impl Rig {
    /// Settings that start adjudicators for `demo` and no lane workers.
    fn adjudicating(&self, run: &str) {
        self.adjudicating_with(run, r#"["adjudicator", "{model}", "{effort}"]"#, PRICE);
    }

    /// As [`Rig::adjudicating`], with the `codex-exec` command and more settings.
    fn adjudicating_with(&self, run: &str, command: &str, more: &str) {
        tool(&self.path("bin"), "adjudicator", SESSION);
        tool(&self.path("bin"), "codex", CODEX);
        fs::write(self.path("skill.md"), SKILL).unwrap();
        self.settings(&format!(
            r#"
[run]
{run}

[harnesses]
codex-exec = {command}

{more}

[adjudicate]
skill = {skill:?}

[adjudicate.epochs.demo]
harness = "codex-exec"
model = "model-j"
effort = "medium"
"#,
            skill = self.path("skill.md"),
        ));
    }

    /// Each start's launch, by the second its record holds: two of one second come in any order.
    fn sessions(&self) -> Vec<(String, Value)> {
        let Ok(entries) = fs::read_dir(self.path("adjudicate/logs")) else {
            return Vec::new();
        };
        let mut starts: Vec<(String, Value)> = entries
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name()?.to_str()?;
                let launch = name.strip_suffix(".yield.json")?.to_owned();
                let record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                Some((launch, record))
            })
            .collect();
        starts.sort_by_key(|(_, record)| record["at"].as_u64());
        starts
    }
}

pub(super) fn claims(token: &str) -> Value {
    let body = token.trim().split('.').nth(1).unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap()
}

fn bearer(req: &Request) -> String {
    let value = req.header("authorization").unwrap();
    value.strip_prefix("Bearer ").unwrap().to_owned()
}

/// Waits for `more` passes after the yields reads seen so far.
fn passes(api: &StandIn, more: usize) {
    let seen = requests(api, YIELDS).len();
    calls(api, YIELDS, seen + more);
}

#[test]
fn a_yield_starts_one_session_with_its_own_adjudicate_token_and_the_skill_as_read() {
    let rig = Rig::new();
    rig.adjudicating("");
    fs::write(rig.path("home/hold-session"), b"").unwrap();
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    let folder = rig.path(&format!("adjudicate/sessions/{launch}"));
    until(|| folder.join("session-ready").exists().then_some(()));
    // Passes while the session runs start no other for its yield.
    passes(&api, 3);
    assert_eq!(
        rig.status()["running"],
        json!([{"card": YIELD, "opened": 41}])
    );
    let log = text(&runner.stop()).1;
    let sessions = rig.sessions();
    assert_eq!(sessions.len(), 1, "{log}");
    assert_eq!(sessions[0].1["card"], YIELD);
    assert_eq!(sessions[0].1["opened"], 41);
    assert!(
        log.contains(&format!("cm run: adjudicate: started {launch} for {YIELD}")),
        "{log}"
    );

    let token = fs::read_to_string(folder.join("adjudicate-seen.jwt")).unwrap();
    let claims = claims(&token);
    assert_eq!(claims["scopes"], crate::common::scopes("adjudicate"));
    assert_eq!(claims["epoch"], "demo");
    assert_eq!(read(&folder, "epochs-seen"), "demo\n");
    assert_eq!(read(&folder, "tokens-seen"), "@adjudicate.jwt\n@read.jwt\n");
    assert!(
        !rig.path("tokens/demo/@adjudicate.jwt").exists(),
        "the loop mints its own adjudicate token only to escalate"
    );

    let prompt = read(&folder, "prompt-seen");
    assert!(prompt.contains(SKILL), "{prompt}");
    let why = "--why-file <file> --packet-sha256 <sha256>";
    for command in [
        format!("cm decide --card {YIELD} <drop|resume> {why}"),
        format!("cm decide --card {YIELD} replace --file <path> --at <commit> --on <lane> {why}"),
        format!("cm escalate --card {YIELD} {why}"),
    ] {
        assert!(prompt.contains(&command), "{prompt}");
    }
    for instruction in [
        "when `cm moves` lists replace",
        "may first commit and push the new card's file and its why to main in the repository that holds the cards",
        "first commit and every correction",
        "--trailer 'Cm-Registration: explicit'",
        "does not count as your one write on the yield",
        "A refused replace wrote nothing on the yield",
        "If the new file was refused, correct it, push it and run replace again with the new commit",
        "If the line is stopped or replace is not listed, escalate the yield",
    ] {
        assert!(prompt.contains(instruction), "{prompt}");
    }
    assert!(!prompt.contains("Make no other write"), "{prompt}");
    assert!(
        prompt.contains("Round two said fix: no test covers the empty lane."),
        "{prompt}"
    );
    let (packet, last) = prompt.trim_end().rsplit_once('\n').unwrap();
    let packet = packet.split_once("# The packet\n\n").unwrap().1;
    let hash = last.strip_prefix("sha256 ").unwrap();
    assert_eq!(hash, sha256(&format!("{packet}\n")));

    let out = fs::read_to_string(rig.path(&format!("adjudicate/logs/{launch}.log"))).unwrap();
    assert!(
        out.contains("kit=model-j medium epoch=demo model=model-j effort=medium"),
        "{out}"
    );
    fs::write(rig.path("home/end-session"), b"").unwrap();
    let tokens = rig.path(&format!("adjudicate/sessions/{launch}.tokens"));
    until(|| (!tokens.exists()).then_some(()));
}

#[cfg(debug_assertions)]
#[test]
fn an_adjudicator_runs_for_an_hour_and_no_longer() {
    let rig = Rig::new();
    rig.adjudicating("");
    tool(
        &rig.path("bin"),
        "adjudicator",
        "cat >/dev/null\necho $$ > pid\ntouch session-ready\nexec sleep 15",
    );
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let clock = rig.path("home/clock");
    let mut command = rig.cmd(&api);
    command
        .env("CM_TEST_LEASE_CUTOFF", &clock)
        .env("CM_TEST_GRACE_MS", "100");
    let runner = rig.run_with(command, "60");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    let folder = rig.path(&format!("adjudicate/sessions/{launch}"));
    until(|| folder.join("session-ready").exists().then_some(()));
    runner.stop();

    let pid = read(&folder, "pid");
    let running = || {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap()
            .status
            .success()
    };
    let log = rig.path(&format!("adjudicate/logs/{launch}.log"));
    let tokens = rig.path(&format!("adjudicate/sessions/{launch}.tokens"));
    let start = UNIX_EPOCH.elapsed().unwrap().as_secs();
    let advance = |minutes: u64| {
        let at = start + minutes * 60;
        // Publish the time in one step. An empty file forces a cutoff.
        let next = clock.with_extension("next");
        fs::write(&next, at.to_string()).unwrap();
        fs::rename(next, &clock).unwrap();
        at
    };

    let at = advance(55);
    until(|| {
        let out = fs::read_to_string(&log).unwrap();
        assert!(tokens.exists(), "stopped by 55 minutes: {out}");
        out.contains(&format!("checked lease at {at}"))
            .then_some(())
    });
    assert!(running(), "judge gone at 55 minutes");

    advance(61);
    until(|| (!tokens.exists()).then_some(()));
    let out = fs::read_to_string(log).unwrap();
    assert!(!running(), "{out}");
    assert!(
        out.contains("cm adjudicate: the session was stopped after 60 minutes"),
        "{out}"
    );
}

#[test]
fn a_drain_waits_for_a_session_and_starts_none() {
    let rig = Rig::new();
    rig.adjudicating("");
    fs::write(rig.path("home/hold-session"), b"").unwrap();
    let (api, listed) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let mut runner = rig.run(&api, "1");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    let ready = rig.path(&format!("adjudicate/sessions/{launch}/session-ready"));
    until(|| ready.exists().then_some(()));
    drain::drain(&runner, &api);
    listed.lock().unwrap().push(yield_line("b~bug~1", 42));
    passes(&api, 2);
    assert!(runner.running());
    fs::write(rig.path("home/end-session"), b"").unwrap();
    let log = text(&runner.finish()).1;
    assert_eq!(rig.sessions().len(), 1, "{log}");
    assert!(log.contains("cm run: drained: "), "{log}");
}

#[test]
fn sessions_that_end_without_a_move_are_tried_again_then_escalated_by_the_loop() {
    let rig = Rig::new();
    rig.adjudicating("adjudicate_tries = 2");
    let (api, listed) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let posted = until(|| {
        requests(&api, MOVES)
            .into_iter()
            .find(|req| req.method == "POST")
    });
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.status()["running"], json!([]));
    assert!(listed.lock().unwrap().is_empty());
    let sessions = rig.sessions();
    let launches: Vec<&str> = sessions.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(launches.len(), 2, "{log}");
    let rows = attempts(&rig.path("state"));
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["attempt"], rows[1]["attempt"]);
    for launch in &launches {
        assert!(
            rows.iter()
                .any(|r| r["launch"] == *launch && r["opened"] == 41)
        );
    }
    let posts = requests(&api, MOVES)
        .into_iter()
        .filter(|req| req.method == "POST")
        .count();
    assert_eq!(posts, 1, "{log}");

    let token = claims(&bearer(&posted));
    assert_eq!(token["scopes"], json!(["yield:decide:epoch"]));
    assert!(
        (rig.now + 300..=UNIX_EPOCH.elapsed().unwrap().as_secs() + 300)
            .contains(&token["exp"].as_u64().unwrap())
    );
    assert_eq!(token["epoch"], "demo");
    let why: toml::Table = toml::from_str(posted.json()["why"].as_str().unwrap()).unwrap();
    assert_eq!(why["move"].as_str(), Some("escalate"));
    assert_eq!(why["yield"]["card"].as_str(), Some(YIELD));
    assert_eq!(why["yield"]["epoch"].as_str(), Some("demo"));
    assert_eq!(why["yield"]["generation"].as_integer(), Some(3));
    assert_eq!(why["yield"]["revision"].as_integer(), Some(41));
    let says = why["evidence"][0]["says"].as_str().unwrap();
    assert!(says.contains("reader sessions"), "{says}");
    for launch in &launches {
        assert!(says.contains(launch), "{says}");
    }
    let alternatives = why["alternatives"].as_array().unwrap();
    assert_eq!(alternatives.len(), 1, "{why:?}");
    assert_eq!(alternatives[0]["move"].as_str(), Some("drop"));
    assert_eq!(alternatives[0]["dependents"].as_str(), Some("cancel"));
    assert!(why["provenance"]["packet_sha256"].is_str(), "{why:?}");
    // Both starts can fall in one second, so `sessions` may give them in either order.
    let escalated = [[0, 1], [1, 0]].map(|[a, b]| {
        format!(
            "cm run: adjudicate: escalated {YIELD} after 2 starts ended without a move: {} {}",
            launches[a], launches[b]
        )
    });
    assert!(escalated.iter().any(|line| log.contains(line)), "{log}");
}

/// An adjudicator has no claim, so its yield record is what leads the loop to its log.
#[test]
fn what_a_killed_adjudicator_left_running_ends_before_the_next_session() {
    let rig = Rig::new();
    rig.adjudicating("adjudicate_tries = 2");
    let left = ended::Left::new(&rig);
    let script = format!(
        r#"
[ -f "$HOME/died" ] && exit 0
touch "$HOME/died"
printf %s "$TMPDIR" > "$HOME/temp"
touch "${{TMPDIR:?}}/data"
{}
kill -KILL "$PPID"
"#,
        left.script()
    );
    tool(&rig.path("bin"), "adjudicator", &script);
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    until(|| (rig.sessions().len() == 2).then_some(()));
    let log = text(&runner.stop()).1;
    assert!(!left.signal("-KILL"), "{log}");
    let tmp = PathBuf::from(read(&rig.path("home"), "temp"));
    assert!(
        tmp.is_absolute() && !tmp.try_exists().unwrap(),
        "{tmp:?}: {log}"
    );
    // The first by the log: two records of one second have no order.
    let launch = run_lines(&log)
        .find_map(|line| line.strip_prefix("cm run: adjudicate: started "))
        .and_then(|line| line.split(' ').next())
        .unwrap();
    let line = format!("launch {launch}, card {YIELD}: ended 1 process the agent left running: ");
    assert_eq!(log.matches(&line).count(), 1, "{log}");
}

#[test]
fn a_yield_its_session_decided_is_not_started_again() {
    let rig = Rig::new();
    rig.adjudicating("");
    fs::write(rig.path("home/decide"), b"").unwrap();
    let (api, listed) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let posted = until(|| {
        requests(&api, MOVES)
            .into_iter()
            .find(|req| req.method == "POST")
    });
    passes(&api, 3);
    let log = text(&runner.stop()).1;
    assert!(listed.lock().unwrap().is_empty());
    let sessions = rig.sessions();
    assert_eq!(sessions.len(), 1, "{log}");
    let folder = rig.path(&format!("adjudicate/sessions/{}", sessions[0].0));
    // The move went with the token minted for the session.
    let token = fs::read_to_string(folder.join("adjudicate-seen.jwt")).unwrap();
    assert_eq!(bearer(&posted), token.trim());
    let why: toml::Table = toml::from_str(posted.json()["why"].as_str().unwrap()).unwrap();
    assert_eq!(why["move"].as_str(), Some("escalate"));
    assert_eq!(why["provenance"]["model"].as_str(), Some("model-j"));
    assert!(!log.contains("escalated"), "{log}");
}

#[test]
fn starts_count_against_the_hourly_ceiling() {
    let rig = Rig::new();
    rig.adjudicating("ceiling = 1\nadjudicate_tries = 5");
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41), yield_line("b~bug~1", 42)]);
    let runner = rig.run(&api, "1");
    until(|| rig.sessions().first().map(|_| ()));
    passes(&api, 3);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.sessions().len(), 1, "{log}");
    let held: Vec<&str> = run_lines(&log)
        .filter(|line| line.starts_with("cm run: adjudicate held (hourly ceiling 1"))
        .collect();
    assert_eq!(held.len(), 1, "{log}");
}

const CODEX_EXEC: &str = r#"["codex", "exec", "--json", "-m", "{model}"]"#;

/// The spend records `cm spend` reads.
fn spent(rig: &Rig) -> Vec<Value> {
    fs::read_to_string(rig.path("state/cm/spend.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The epoch's kit is a root kit like a lane's: an alias or a model with no price starts no
/// adjudicator, and the lanes go on.
#[test]
fn an_epoch_kit_needs_a_full_claude_id_and_a_price() {
    let row =
        "[prices.claude-opus-5-5]\ninput = 2\ncached_input = 0\ncache_write = 0\noutput = 0\n";
    let alias = "cm run: adjudicate held (settings: [adjudicate.epochs.demo]: model opus is not \
                 a full Claude model ID: write it in full, such as claude-opus-5-6)";
    let unpriced = "cm run: adjudicate held (settings: [adjudicate.epochs.demo]: \
                    model claude-opus-5-5 has no [prices] row)";
    for (model, price, held) in [
        ("opus", row, Some(alias)),
        ("claude-opus-5-5", "", Some(unpriced)),
        ("claude-opus-5-5", row, None),
    ] {
        let rig = Rig::new();
        create(&rig.path("home/.claude-example"));
        let more = [
            r#"claude-print = ["adjudicator", "{model}", "{effort}"]"#,
            PRICES,
            price,
            &rig.lane_settings("build", ""),
        ]
        .join("\n");
        rig.adjudicating_with("", r#"["harness", "{model}", "{effort}"]"#, &more);
        let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
        let kit = "harness = \"codex-exec\"\nmodel = \"model-j\"";
        assert!(settings.contains(kit), "{settings}");
        rig.settings(&settings.replace(
            kit,
            &format!("harness = \"claude-print\"\nmodel = {model:?}"),
        ));
        let lanes = vec![lane("build", &["card-1"], 1, 0)];
        let (api, _) = serve_with_workers(rig.basic(lanes), vec![yield_line(YIELD, 41)]);
        let runner = rig.run(&api, "1");
        calls(&api, "/asks", 1);
        match held {
            Some(_) => {
                calls(&api, "/health", 3);
            }
            None => {
                until(|| (!rig.sessions().is_empty()).then_some(()));
            }
        }
        let log = text(&runner.stop()).1;
        match held {
            Some(held) => {
                assert!(rig.sessions().is_empty(), "{log}");
                assert_eq!(log.matches(held).count(), 1, "{held}: {log}");
            }
            None => assert!(!log.contains("adjudicate held (settings"), "{log}"),
        }
    }
}

#[test]
fn a_codex_exec_session_runs_outside_a_checkout_and_its_spend_is_recorded() {
    let rig = Rig::new();
    create(&rig.path("codex"));
    fs::write(rig.path("codex/AGENTS.md"), "personal").unwrap();
    rig.adjudicating_with("", CODEX_EXEC, PRICE);
    fs::write(rig.path("home/decide"), b"").unwrap();
    let (api, listed) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let posted = until(|| {
        requests(&api, MOVES)
            .into_iter()
            .find(|req| req.method == "POST")
    });
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    // The loop can retry the appended row before the session posts it.
    let session = bearer(&posted);
    let run = until(|| {
        spend::posts(&api)
            .into_iter()
            .find(|req| bearer(req) == session)
    })
    .json();
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert!(listed.lock().unwrap().is_empty());
    assert_eq!(rig.sessions().len(), 1, "{log}");
    assert!(!log.contains("escalated"), "{log}");
    let folder = rig.path(&format!("adjudicate/sessions/{launch}"));
    // The move is the session's, not the loop's.
    let token = fs::read_to_string(folder.join("adjudicate-seen.jwt")).unwrap();
    assert!(session == token.trim(), "move used a different grant");
    let args = read(&folder, "args-seen");
    assert!(args.contains("--skip-git-repo-check\n"), "{args}");
    assert!(!args.contains("--output"), "{args}");
    assert!(read(&folder, "prompt-seen").contains(SKILL));
    assert!(!folder.join("personal").exists());

    let record = spent(&rig).into_iter().next().unwrap();
    let why: toml::Table = toml::from_str(posted.json()["why"].as_str().unwrap()).unwrap();
    assert_eq!(
        run["packet_hash"],
        why["provenance"]["packet_sha256"].as_str().unwrap()
    );
    assert_eq!(run["generation"], 3);
    assert_eq!(run["record"], record["record"]);
    let rows = attempts(&rig.path("state"));
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    for post in spend::posts(&api) {
        assert_eq!(post.json()["id"], row["attempt"]);
        if bearer(&post) != session {
            let grant = post.claims();
            assert!(grant["sub"] == "adjudicate");
            assert!(grant["scopes"] == json!(["run:record-decision:epoch"]));
        }
    }
    assert_eq!(run["pins"], row["pins"]);
    assert_eq!(row["stage"], "adjudication");
    assert_eq!(row["launch"], launch.as_str());
    assert_eq!(row["generation"], 3);
    assert_eq!(row["requested"]["model"], "model-j");
    assert_eq!(
        row["pins"],
        json!([{"reference":"card/a@rev","hash":"01"},{"reference":"rule/test@rev","hash":"02"}])
    );
    assert_eq!(row["evidence"]["model"], "actual-j");
    assert_eq!(row["evidence"]["effort"], "low");
    assert_eq!(row["packet_sha256"], sha256(&read(&folder, "prompt-seen")));
    assert_eq!(row["outcome"], json!({"exit":0}));
    assert_eq!(row["evidence"]["usage"]["input_tokens"], 1_000_000);
    assert_eq!(record["epoch"], "demo");
    assert_eq!(record["card"], YIELD);
    assert_eq!(record["lane"], "adjudicate");
    assert_eq!(record["launch"], launch.as_str());
    assert_eq!(record["harness"], "codex-exec");
    assert_eq!(record["model"], "model-j");
    assert_eq!(record["usage"]["input_tokens"], 1_000_000);
    assert_eq!(record["cost_usd"], 2.0);
}

#[test]
fn a_spend_retry_that_fails_or_reaches_the_limit_holds_ship_and_adjudication() {
    for offline in [true, false] {
        let rig = Rig::new();
        rig.adjudicating("spend_limit_usd = 1");
        script_lane(&rig, "ship");
        let state = rig.basic(vec![lane("ship", &["one"], 1, 0)]);
        let first = Cell::new(true);
        let api = StandIn::start(move |req, _| {
            if req.method == "GET" && req.path.ends_with("/runs?limit=1") {
                if first.replace(false) || offline {
                    return (503, problem("store", "runs offline"));
                }
                return (
                    200,
                    json!({"runs":[],"by_model":{},"by_stage":{"build":{"runs":1,"cost_usd":1.}}})
                        .to_string(),
                );
            }
            if req.path == YIELDS {
                return (200, json!({"yields":[yield_line(YIELD, 41)]}).to_string());
            }
            state.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let log = text(&runner.stop()).1;
        assert_eq!(spend::spend_reads(&api).len(), 2, "{log}");
        assert_eq!(requests(&api, YIELDS).len(), 1);
        assert!(requests(&api, "/starts").is_empty(), "{log}");
        assert!(api.admissions().is_empty(), "{log}");
        assert!(rig.sessions().is_empty(), "{log}");
        if offline {
            logging::has(
                &log,
                &[
                    "epoch demo's runs can't be read",
                    "runs offline. Skipping starts",
                ],
            );
        } else {
            logging::has(&log, &["spent $1.00 (limit $1.00)", "1 from API"]);
        }
    }
}

#[test]
fn a_stalled_session_s_spend_holds_the_next_start() {
    let rig = Rig::new();
    rig.adjudicating_with(
        "spend_limit_usd = 1\nadjudicate_tries = 5",
        CODEX_EXEC,
        PRICE,
    );
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    let record = until(|| spent(&rig).into_iter().next());
    passes(&api, 3);
    let log = text(&runner.stop()).1;
    assert_eq!(record["launch"], launch.as_str());
    assert_eq!(record["cost_usd"], 2.0);
    assert_eq!(rig.sessions().len(), 1, "{log}");
    logging::has(&log, &["cm run: owner note:", "$2.00", "limit $1.00"]);
}

/// A gauge read that takes over a second, and notes when it ended.
fn slow_gauge(rig: &Rig, also: &str) {
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            "sleep 1.2\n{also}\ndate +%s > \"$HOME/gauge-read\"\nprintf '[{{\"usage\":{{\"secondary\":{{\"usedPercent\":0}}}}}}]\\n'\n"
        ),
    );
}

#[test]
fn a_start_is_timed_from_after_the_gauge_read() {
    let rig = Rig::new();
    rig.adjudicating("");
    fs::write(rig.path("home/hold-session"), b"").unwrap();
    slow_gauge(&rig, "");
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let (_, record) = until(|| rig.sessions().into_iter().next());
    let log = text(&runner.stop()).1;
    let read: u64 = read(&rig.path("home"), "gauge-read")
        .trim()
        .parse()
        .unwrap();
    let at = record["at"].as_u64().unwrap();
    assert!(
        at >= read,
        "started at {at}, the gauge read ended at {read}: {log}"
    );
    fs::write(rig.path("home/end-session"), b"").unwrap();
}

#[test]
fn spend_recorded_during_the_gauge_read_holds_the_start() {
    let rig = Rig::new();
    rig.adjudicating("spend_limit_usd = 1");
    let spend = rig.path("state/cm/spend.jsonl");
    let row =
        r#"{"epoch":"demo","card":"x","lane":"build","launch":"one","ended_at":42,"cost_usd":1.5}"#;
    slow_gauge(
        &rig,
        &format!(
            "mkdir -p {dir:?}\nprintf '%s\\n' '{row}' >> {spend:?}",
            dir = spend.parent().unwrap(),
        ),
    );
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    until(|| rig.path("home/gauge-read").exists().then_some(()));
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert!(rig.sessions().is_empty(), "{log}");
    logging::has(&log, &["cm run: owner note:", "$1.50"]);
}

#[test]
fn a_local_finish_before_stalls_holds_stalls_and_adjudication() {
    let rig = Rig::new();
    rig.adjudicating("spend_limit_usd = 1");
    let mut state = rig.basic(vec![lane("build", &["one"], 0, 0)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let (api, _) = serve_with_workers(state, vec![yield_line(YIELD, 41)]);
    let release = api.hold(1, board_read);
    let runner = rig.run(&api, "60");
    calls(&api, BOARD, 1);
    spend::record(&rig.path("state/cm/spend.jsonl"), Some(1.));
    release.send(()).unwrap();
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["cm run: owner note:", "spent $1.00"]);
    assert_eq!(spend::spend_reads(&api).len(), 1);
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    assert!(api.admissions().is_empty(), "{log}");
    assert!(rig.sessions().is_empty(), "{log}");
}

#[test]
fn an_interrupt_during_admission_starts_no_session() {
    let rig = Rig::new();
    rig.adjudicating("spend_limit_usd = 5000");
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let release = api.hold(1, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    calls(&api, "/quota/admit", 1);
    runner.interrupt();
    release.send(()).unwrap();
    let log = text(&runner.finish()).1;
    assert_eq!(spend::spend_reads(&api).len(), 1);
    assert!(rig.path("home/gauge-calls").exists(), "{log}");
    assert!(rig.sessions().is_empty(), "{log}");
}

#[test]
fn another_epoch_s_stalled_starts_on_the_same_card_count_for_nothing_here() {
    let rig = Rig::new();
    rig.adjudicating("adjudicate_tries = 2");
    fs::write(rig.path("home/hold-session"), b"").unwrap();
    let logs = rig.path("adjudicate/logs");
    fs::create_dir_all(&logs).unwrap();
    for launch in ["other1", "other2"] {
        let record = json!({"epoch": "other", "card": YIELD, "opened": 41, "at": rig.now});
        fs::write(
            logs.join(format!("{launch}.yield.json")),
            record.to_string(),
        )
        .unwrap();
    }
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let (launch, _) = until(|| {
        rig.sessions()
            .into_iter()
            .find(|(_, record)| record["epoch"] == "demo")
    });
    until(|| {
        rig.path(&format!("adjudicate/sessions/{launch}/session-ready"))
            .exists()
            .then_some(())
    });
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    let posts = requests(&api, MOVES)
        .into_iter()
        .filter(|req| req.method == "POST")
        .count();
    assert_eq!(posts, 0, "{log}");
    assert_eq!(rig.sessions().len(), 3, "{log}");
    fs::write(rig.path("home/end-session"), b"").unwrap();
}

#[test]
fn a_pass_another_loop_holds_starts_nothing_until_it_lets_go() {
    let rig = Rig::new();
    rig.adjudicating("");
    fs::write(rig.path("home/hold-session"), b"").unwrap();
    let logs = rig.path("adjudicate/logs");
    fs::create_dir_all(&logs).unwrap();
    let lock = fs::File::create(logs.join("adjudicate.lock")).unwrap();
    lock.try_lock().unwrap();
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    // The held pass reads no yields, so count passes by the loop's health checks.
    calls(&api, "/health", 3);
    assert!(requests(&api, YIELDS).is_empty());
    assert!(rig.sessions().is_empty());
    drop(lock);
    until(|| rig.sessions().first().map(|_| ()));
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.sessions().len(), 1, "{log}");
    fs::write(rig.path("home/end-session"), b"").unwrap();
}

fn read(folder: &Path, name: &str) -> String {
    fs::read_to_string(folder.join(name)).unwrap()
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn a_retry_after_session_cleanup_still_uses_the_adjudication_grant() {
    let rig = Rig::new();
    rig.adjudicating("");
    let state = rig.basic(vec![]);
    let file = rig.path("state/cm/spend.jsonl");
    create(file.parent().unwrap());
    let line = json!({"epoch":"demo","card":YIELD,"lane":"adjudicate","launch":"previous","ended_at":42,
        "delivery":{"id":"1234567890abcdef1234567890abcdef","generation":1,"client_version":"previous","packet_hash":"hash"}});
    fs::write(file, format!("{line}\n")).unwrap();
    let api = StandIn::start(move |req, _| {
        if req.path == YIELDS {
            return (200, json!({"yields":[]}).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    let sent = calls(&api, "/runs", 1);
    calls(&api, "/health", 1);
    runner.stop();
    let grant = claims(&bearer(&sent[0]));
    assert_eq!(grant["scopes"], json!(["run:record-decision:epoch"]));
    assert_eq!(grant["epoch"], "demo");
    assert_eq!(grant["sub"], "adjudicate");
    assert!(
        (rig.now + 300..=UNIX_EPOCH.elapsed().unwrap().as_secs() + 300)
            .contains(&grant["exp"].as_u64().unwrap())
    );
    assert!(!rig.path("tokens/demo/@adjudicate.jwt").exists());
}

#[test]
fn spend_push_uses_a_dedicated_grant_after_decision_cleanup() {
    let rig = Rig::new();
    let file = rig.path("state/cm/spend.jsonl");
    create(file.parent().unwrap());
    let line = json!({"epoch":"demo","card":YIELD,"lane":"adjudicate","launch":"previous","ended_at":42,
        "delivery":{"id":"1234567890abcdef1234567890abcdef","generation":1,"client_version":"previous","packet_hash":"hash"}});
    fs::write(file, format!("{line}\n")).unwrap();
    let api = rig.basic(vec![]).serve();
    let minted = rig
        .cmd(&api)
        .args([
            "token",
            "mint",
            "--key",
            rig.key.to_str().unwrap(),
            "--slot",
            "adjudicate",
            "--template",
            "run:record-decision:epoch",
            "--for",
            "5m",
        ])
        .output()
        .unwrap();
    assert!(minted.status.success(), "{:?}", text(&minted));
    let out = rig.cmd(&api).args(["spend", "push"]).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let reqs = requests(&api, "/runs");
    assert_eq!(reqs.len(), 1, "{:?}", text(&out));
    assert_eq!(
        reqs[0].claims()["scopes"],
        json!(["run:record-decision:epoch"])
    );
    assert_eq!(reqs[0].claims()["sub"], "adjudicate");
}

#[test]
fn two_empty_usage_refusals_hold_the_account_without_escalating() {
    let rig = Rig::new();
    rig.adjudicating("adjudicate_tries = 2");
    fs::write(rig.path("home/event"), refusals::CODEX).unwrap();
    tool(
        &rig.path("bin"),
        "adjudicator",
        "cat >/dev/null\ncat \"$HOME/event\"\nexit 1",
    );
    let (api, listed) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let mut seen = BTreeSet::new();
    for count in 1..=2 {
        let prior = api.admissions().len();
        let runner = rig.run(&api, "1");
        let launch = until(|| {
            rig.sessions()
                .into_iter()
                .map(|(launch, _)| launch)
                .find(|launch| !seen.contains(launch))
        });
        until(|| {
            (!rig
                .path(&format!("adjudicate/sessions/{launch}.tokens"))
                .exists())
            .then_some(())
        });
        // This yield gets one admission per pass. Let the loop handle the second
        // hold before interrupting it so a repeated notice would be counted.
        until(|| {
            api.admissions()
                .into_iter()
                .skip(prior)
                .filter(|req| req.json()["logins"][0]["refused_at"].is_number())
                .nth(1)
        });
        passes(&api, 1);
        let log = text(&runner.stop()).1;
        assert_eq!(rig.sessions().len(), count, "{log}");
        assert_eq!(
            log.matches("the vendor refused: usage limit").count(),
            1,
            "{log}"
        );
        assert_eq!(listed.lock().unwrap().len(), 1);
        refusals::age(&rig, &launch, 1800);
        seen.insert(launch);
    }
    // Another loop shares only the logs. The next two real stalls still count.
    fs::write(rig.path("home/event"), "command failed").unwrap();
    let mut other = rig.cmd(&api);
    other.env("XDG_STATE_HOME", rig.path("other-state"));
    let runner = rig.run_with(other, "1");
    let posted = until(|| {
        requests(&api, MOVES)
            .into_iter()
            .find(|req| req.method == "POST")
    });
    runner.stop();
    assert_eq!(rig.sessions().len(), 4);
    for launch in seen {
        assert!(!posted.json()["why"].as_str().unwrap().contains(&launch));
    }
}

#[test]
fn a_worker_refusal_holds_adjudication_and_manual_usage() {
    let rig = Rig::new();
    let more = [PRICES, PRICE, &rig.lane_settings("build", "")].concat();
    rig.adjudicating_with("", r#"["harness"]"#, &more);
    fs::write(rig.path("home/event"), refusals::CODEX).unwrap();
    tool(
        &rig.path("bin"),
        "harness",
        "cat >/dev/null\ncat \"$HOME/event\"\nexit 1",
    );
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let (api, listed) = serve_with_workers(state, Vec::new());
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    listed.lock().unwrap().push(yield_line(YIELD, 41));
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert!(rig.sessions().is_empty(), "{log}");
    assert!(log.contains("the vendor refused: usage limit"), "{log}");
    token(&rig.path("tokens"), "demo", "admit", None);
    let out = rig
        .cmd(&api)
        .args(["usage", "codex", "--settings", "settings.toml"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("the vendor refused: usage limit"));
    assert!(api.admissions().last().unwrap().json()["logins"][0]["refused_at"].is_number());
    let start = requests(&api, "/starts")[0].json();
    refusals::age(&rig, start["launch"].as_str().unwrap(), 1800);
    let runner = rig.run(&api, "60");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    runner.stop();
    until(|| {
        (!rig
            .path(&format!("adjudicate/sessions/{launch}.tokens"))
            .exists())
        .then_some(())
    });
}

#[test]
fn assistant_tokens_before_a_claude_refusal_still_count_as_a_stall() {
    let rig = Rig::new();
    rig.adjudicating("adjudicate_tries = 1");
    create(&rig.path("home/.claude-blue"));
    let settings = read(rig.dir.path(), "settings.toml")
        .replace("codex-exec", "claude-print")
        .replace("model-j", "claude-model-j");
    rig.settings(&settings);
    fs::write(rig.path("home/event"), refusals::paid_claude()).unwrap();
    tool(
        &rig.path("bin"),
        "adjudicator",
        "cat >/dev/null\ncat \"$HOME/event\"\nexit 1",
    );
    let (api, listed) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    until(|| {
        (!rig
            .path(&format!("adjudicate/sessions/{launch}.tokens"))
            .exists())
        .then_some(())
    });
    let move_posts = || {
        requests(&api, MOVES)
            .into_iter()
            .filter(|req| req.method == "POST")
    };
    let posted = until(|| move_posts().next());
    let log = text(&runner.stop()).1;
    assert_eq!(move_posts().count(), 1, "{log}");
    let why: toml::Table = toml::from_str(posted.json()["why"].as_str().unwrap()).unwrap();
    assert_eq!(why["move"].as_str(), Some("escalate"));
    assert!(listed.lock().unwrap().is_empty(), "{log}");
    assert_eq!(rig.sessions().len(), 1);
}

#[test]
fn a_claude_adjudicator_runs_without_the_file_diff_watcher() {
    let rig = Rig::new();
    rig.adjudicating("");
    create(&rig.path("home/.claude-blue"));
    let settings = read(rig.dir.path(), "settings.toml")
        .replace("codex-exec", "claude-print")
        .replace("model-j", "claude-model-j");
    rig.settings(&settings);
    tool(
        &rig.path("bin"),
        "adjudicator",
        "cat >/dev/null\nprintf '%s' \"${CLAUDE_CODE_BASH_EDIT_DIFF:-none}\" > edit-diff-seen",
    );
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let mut command = rig.cmd(&api);
    command.env("CLAUDE_CODE_BASH_EDIT_DIFF", "1");
    let runner = rig.run_with(command, "60");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    until(|| {
        (!rig
            .path(&format!("adjudicate/sessions/{launch}.tokens"))
            .exists())
        .then_some(())
    });
    runner.stop();
    let folder = rig.path(&format!("adjudicate/sessions/{launch}"));
    assert_eq!(read(&folder, "edit-diff-seen"), "0");
}

#[test]
fn five_hour_ceiling_holds_adjudication() {
    let rig = Rig::new();
    rig.adjudicating("");
    tool(&rig.path("bin"), "codexbar", common::FULL_FIVE_HOUR);
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    tool(
        &rig.path("bin"),
        "codexbar",
        r#"printf '[{"usage":{"primary":{"windowMinutes":300,"usedPercent":101}}}]'"#,
    );
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    assert!(rig.sessions().is_empty(), "{log}");
    assert_eq!(log.matches("cm run: adjudicate held").count(), 1, "{log}");
    logging::has(
        &log,
        &[
            "cm run: adjudicate held",
            "codex 5-hour gauge",
            "100% 5-hour",
        ],
    );
}

/// Sessions that report which of the two local profiles the API chose.
fn listing(rig: &Rig, more: &str) {
    rig.adjudicating_with("", r#"["unused"]"#, &format!("{PRICES}{more}"));
    tool(
        &rig.path("bin"),
        "adjudicator",
        "cat >/dev/null\nprintf 'profile=%s\\n' \"${CLAUDE_CONFIG_DIR##*/}\"",
    );
    for name in ["one", "two"] {
        create(&rig.path(&format!("home/.claude-{name}")));
    }
    let settings = read(rig.dir.path(), "settings.toml")
        .replace(
            "[harnesses]",
            "[harnesses]\nclaude-print = [\"adjudicator\"]",
        )
        .replace("harness = \"codex-exec\"", "harness = \"claude-print\"")
        .replace("model = \"model-j\"", "model = \"claude-model-a\"");
    rig.settings(&settings);
}

#[test]
fn a_session_starts_on_the_second_account_while_the_first_is_held() {
    let rig = Rig::new();
    listing(&rig, "");
    rig.reads("one", r#"[{"usage":{"secondary":{"usedPercent":99}}}]"#);
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "60");
    let launch = until(|| rig.sessions().first().map(|(launch, _)| launch.clone()));
    until(|| {
        (!rig
            .path(&format!("adjudicate/sessions/{launch}.tokens"))
            .exists())
        .then_some(())
    });
    let log = text(&runner.stop()).1;
    let session = fs::read_to_string(rig.path(&format!("adjudicate/logs/{launch}.log"))).unwrap();
    assert!(session.contains("profile=.claude-two"), "{session}\n{log}");
    logging::has(
        &log,
        &[
            &format!("cm run: adjudicate: started {launch} for {YIELD} on claude:two"),
            r#"account="claude:two""#,
        ],
    );
    assert!(!log.contains("adjudicate held"), "{log}");
}

#[test]
fn an_adjudicator_retries_accounts_and_admission_in_the_same_pass() {
    let rig = Rig::new();
    rig.adjudicating("");
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let first = Cell::new(true);
    api.on_quota(move |req, n| match req.method.as_str() {
        "GET" if first.replace(false) => (503, problem("store", "accounts offline")),
        "POST" if n == 0 => (503, problem("store", "admission offline")),
        _ => quota::after_grant(req, n, false),
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, YIELDS).len(), 1);
    assert_eq!(requests(&api, "/quota/accounts").len(), 2);
    assert_eq!(api.admissions().len(), 2);
    assert_eq!(rig.sessions().len(), 1, "{log}");
}

#[test]
fn a_worker_and_adjudicator_share_readings_but_need_separate_permissions() {
    for hold in [true, false] {
        let rig = Rig::new();
        let more = [PRICES, PRICE, &rig.lane_settings("build", "")].concat();
        rig.adjudicating_with("", r#"["harness"]"#, &more);
        let state = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
        let (api, _) = serve_with_workers(state, vec![yield_line(YIELD, 41)]);
        api.on_quota(move |req, n| quota::after_grant(req, n, hold));
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        calls(&api, "/asks", 1);
        let log = text(&runner.stop()).1;
        let requests = api.admissions();
        assert_eq!(requests.len(), 2, "{log}");
        assert_eq!(requests[0].json(), requests[1].json());
        assert_eq!(read(&rig.path("home"), "gauge-calls").lines().count(), 1);
        assert_eq!(rig.sessions().len(), usize::from(!hold), "{log}");
        assert_eq!(log.contains("paid permission withdrawn"), hold, "{log}");
    }
}

#[test]
fn adjudication_is_held_once_for_every_listed_account() {
    let rig = Rig::new();
    listing(&rig, "");
    rig.reads("one", r#"[{"usage":{"secondary":{"usedPercent":95}}}]"#);
    rig.reads(
        "two",
        r#"[{"usage":{"primary":{"windowMinutes":300,"usedPercent":100}}}]"#,
    );
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    passes(&api, 3);
    let log = text(&runner.stop()).1;
    assert!(rig.sessions().is_empty(), "{log}");
    let holds: Vec<_> = run_lines(&log)
        .filter(|line| line.starts_with("cm run: adjudicate held"))
        .collect();
    assert_eq!(
        holds,
        [
            "cm run: adjudicate held (claude:one weekly gauge: 95% weekly; claude:two 5-hour gauge: 100% 5-hour)"
        ],
        "{log}"
    );
}

#[test]
fn an_adjudicators_failed_trace_export_reaches_the_loops_log() {
    let rig = Rig::new();
    rig.adjudicating("");
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run_with(exports::to_nowhere(&rig, &api), "1");
    calls(&api, "/v1/epochs/demo/runs", 1);
    exports::taken(&rig);
    passes(&api, 2);
    exports::one_outage(&text(&runner.stop()).1);
}

#[test]
fn signed_out_adjudicator_is_exempt_from_stalls_and_skips_stale_usage() {
    let rig = Rig::new();
    rig.adjudicating("adjudicate_tries = 1");
    tool(
        &rig.path("bin"),
        "adjudicator",
        &format!(
            "cat >/dev/null\ntouch \"$HOME/refused\"\necho '{}'\nexit 1",
            refusals::REUSED
        ),
    );
    tool(
        &rig.path("bin"),
        "codex",
        r#"test "$*" = "login status" || exit 2
if test ! -f "$HOME/refused"; then echo 'Logged in'; exit 0; fi
echo 'Not logged in' >&2
exit 1"#,
    );
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    let runner = rig.run(&api, "1");
    until(|| rig.sessions().first().cloned());
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.sessions().len(), 1, "{log}");
    assert_eq!(log.matches("codex login --device-auth").count(), 1, "{log}");
    assert!(
        !requests(&api, MOVES).iter().any(|req| req.method == "POST"),
        "{log}"
    );
}

#[test]
fn an_idle_adjudicator_warns_about_a_known_login_expiry_without_a_gauge() {
    let rig = Rig::new();
    rig.adjudicating("");
    create(&rig.path("home/.claude-blue"));
    let settings = read(rig.dir.path(), "settings.toml")
        .replace("codex-exec", "claude-print")
        .replace("model-j", "claude-model-j");
    rig.settings(&settings);
    let end = gauges::stamp(rig.now + 7200);
    tool(
        &rig.path("bin"),
        "claude",
        &format!(r#"echo '{{"loggedIn":true,"loginExpiresAt":"{end}"}}'"#),
    );
    let (api, _) = serve(&rig, vec![]);
    let runner = rig.run(&api, "1");
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    assert_eq!(
        log.matches(&format!("claude:blue login expires at {end}"))
            .count(),
        1,
        "{log}"
    );
    assert!(!rig.path("home/gauge-calls").exists());
}

#[test]
fn expired_adjudication_permission_leaves_no_session_or_grants() {
    let rig = Rig::new();
    rig.adjudicating("");
    let (api, _) = serve(&rig, vec![yield_line(YIELD, 41)]);
    api.on_quota(|req, _| {
        let reply = if req.method == "GET" {
            quota::accounts(&["codex"])
        } else {
            quota::grant("codex", 1)
        };
        (200, reply)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert!(log.contains("quota permission expired"), "{log}");
    assert!(rig.sessions().is_empty());
    assert_eq!(
        fs::read_dir(rig.path("adjudicate/sessions"))
            .unwrap()
            .count(),
        0
    );
}
