//! The adjudication duty: a session per yield, its own tokens, the skill as read, retries of
//! sessions that end without a move, and the loop's own escalation after the limit.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::sync::{Arc, Mutex};

const YIELD: &str = "a~bug~1";
const YIELDS: &str = "/v1/epochs/demo/yields";
const MOVES: &str = "/v1/epochs/demo/yields/a~bug~1/moves";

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
cp "$CM_TOKEN_DIR/demo/adjudicate.jwt" adjudicate-seen.jwt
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

fn yield_line(card: &str, opened: u64) -> Value {
    json!({"card": card, "kind": "round_cap", "lane": "owner", "subject": "a",
        "opened": opened, "age": 60})
}

fn yield_view(card: &str) -> Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 3, "notes": [],
        "role": {"kind": "bug", "why": "cap_rounds",
            "reason": "Round two said fix: no test covers the empty lane.",
            "filed": {"kind": "hand", "body": "ab12"}},
        "seat": {"band": "bug", "position": 1},
        "standing": {"kind": "planned"}, "submissions": 0},
        "history": [],
        "line": {"card": card, "lane": "owner", "stale": [], "state": "planned", "waits_on": []},
        "lineage": "l-1"})
}

/// The yields listed now; a move on one takes it off the list.
fn serve(rig: &Rig, yields: Vec<Value>) -> (StandIn, Arc<Mutex<Vec<Value>>>) {
    let state = rig.basic(vec![]);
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
            ("GET", _, Some(card)) => {
                let moves = json!({"card": card, "kind": "round_cap",
                    "moves": [
                        {"move": "drop", "step": "cancel_card", "card": "a", "dependents": "cancel",
                            "writes": {"repeated": false, "receipt": {"kind": "cancelled", "cards": ["a"]}, "opened": []}},
                        {"move": "escalate", "step": "file_bug", "card": card,
                            "writes": {"repeated": false, "receipt": {"kind": "filed", "bug": "b"}, "opened": ["b"]}}],
                    "refused": []});
                (200, moves.to_string())
            }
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
        tool(&self.path("bin"), "adjudicator", SESSION);
        fs::write(self.path("skill.md"), SKILL).unwrap();
        self.settings(&format!(
            r#"
[run]
{run}

[harnesses]
codex-exec = ["adjudicator", "{{model}}", "{{effort}}"]

[adjudicate]
skill = {skill:?}
logs = "logs/adjudicate"
sessions = "sessions"

[adjudicate.epochs.demo]
harness = "codex-exec"
model = "model-j"
effort = "medium"
"#,
            skill = self.path("skill.md"),
        ));
    }

    /// Each start's launch, in the order the records were written.
    fn sessions(&self) -> Vec<(String, Value)> {
        let Ok(entries) = fs::read_dir(self.path("logs/adjudicate")) else {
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

fn claims(token: &str) -> Value {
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
    let folder = rig.path(&format!("sessions/{launch}"));
    until(|| folder.join("session-ready").exists().then_some(()));
    // Passes while the session runs start no other for its yield.
    passes(&api, 3);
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
    assert_eq!(claims["scope"], "adjudicate");
    assert_eq!(claims["epoch"], "demo");
    assert_eq!(read(&folder, "epochs-seen"), "demo\n");
    assert_eq!(read(&folder, "tokens-seen"), "adjudicate.jwt\nread.jwt\n");
    assert!(
        !rig.path("tokens/demo/adjudicate.jwt").exists(),
        "the loop mints its own adjudicate token only to escalate"
    );

    let prompt = read(&folder, "prompt-seen");
    assert!(prompt.contains(SKILL), "{prompt}");
    assert!(
        prompt.contains(&format!("cm escalate --card {YIELD}")),
        "{prompt}"
    );
    assert!(
        prompt.contains("Round two said fix: no test covers the empty lane."),
        "{prompt}"
    );
    let (packet, last) = prompt.trim_end().rsplit_once('\n').unwrap();
    let packet = packet.split_once("# The packet\n\n").unwrap().1;
    let hash = last.strip_prefix("sha256 ").unwrap();
    assert_eq!(hash, sha256(&format!("{packet}\n")));

    let out = fs::read_to_string(rig.path(&format!("logs/adjudicate/{launch}.log"))).unwrap();
    assert!(
        out.contains("kit=model-j medium epoch=demo model=model-j effort=medium"),
        "{out}"
    );
    fs::write(rig.path("home/end-session"), b"").unwrap();
    let tokens = rig.path(&format!("sessions/{launch}.tokens"));
    until(|| (!tokens.exists()).then_some(()));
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
    assert!(listed.lock().unwrap().is_empty());
    let sessions = rig.sessions();
    let launches: Vec<&str> = sessions.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(launches.len(), 2, "{log}");
    let posts = requests(&api, MOVES)
        .into_iter()
        .filter(|req| req.method == "POST")
        .count();
    assert_eq!(posts, 1, "{log}");

    let token = claims(&bearer(&posted));
    assert_eq!(token["scope"], "adjudicate");
    assert_eq!(token["epoch"], "demo");
    let why: toml::Table = toml::from_str(posted.json()["why"].as_str().unwrap()).unwrap();
    assert_eq!(why["move"].as_str(), Some("escalate"));
    assert_eq!(why["yield"]["card"].as_str(), Some(YIELD));
    assert_eq!(why["yield"]["epoch"].as_str(), Some("demo"));
    assert_eq!(why["yield"]["generation"].as_integer(), Some(3));
    assert_eq!(why["yield"]["revision"].as_integer(), Some(41));
    let says = why["evidence"][0]["says"].as_str().unwrap();
    for launch in &launches {
        assert!(says.contains(launch), "{says}");
    }
    let alternatives = why["alternatives"].as_array().unwrap();
    assert_eq!(alternatives.len(), 1, "{why:?}");
    assert_eq!(alternatives[0]["move"].as_str(), Some("drop"));
    assert_eq!(alternatives[0]["dependents"].as_str(), Some("cancel"));
    assert!(why["provenance"]["packet_sha256"].is_str(), "{why:?}");
    assert!(
        log.contains(&format!(
            "cm run: adjudicate: escalated {YIELD} after 2 starts ended without a move: {}",
            launches.join(" ")
        )),
        "{log}"
    );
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
    let folder = rig.path(&format!("sessions/{}", sessions[0].0));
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
