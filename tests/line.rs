//! A card line stops after two failed builds. `cm card create` and `cm child` say which card a new one
//! follows, or that it starts a line. For one that follows another they read the line from the
//! API, and at two failed builds register nothing and file one stop card on `disputes`. The owner's
//! answer, by that card or by `cm card note --answer`, starts the count again, and `cm card
//! show --line` prints it all. Runs against a stand-in that keeps an epoch's events, cards and
//! lines, with real card files in a scratch repository.

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};

/// A card as the stand-in keeps it.
#[derive(Clone)]
struct Card {
    id: String,
    lane: String,
    state: &'static str,
    /// A bug card's `why`; `None` for a work card.
    why: Option<&'static str>,
    subject: Option<String>,
    claim: Option<String>,
    history: Vec<Value>,
    /// A work card's current pin: its file's reference and the sha256 of its bytes.
    file: Value,
    /// The write that made it.
    seq: usize,
    /// The card it names as the version before it.
    follows: Option<String>,
    refusals: Vec<Value>,
    /// The write that shipped it.
    shipped: Option<usize>,
}

#[derive(Default)]
enum Registration {
    #[default]
    Ready,
    Down,
    /// Another caller registered the name on this lane first.
    Taken(&'static str),
}

#[derive(Default, Clone, Copy)]
enum QuestionRead {
    #[default]
    Normal,
    NoCreation,
    NoReceipt,
    OtherReceipt,
    Malformed,
    Refused(u16, &'static str),
    NeitherScope,
}

/// The epoch `demo`, as the API keeps it.
#[derive(Default)]
struct World {
    events: Vec<Value>,
    cards: BTreeMap<String, Card>,
    /// The owner's answers, as the line read gives them.
    answers: Vec<Value>,
    /// The commit the files of cards created here are registered at.
    pin: String,
    /// The checkout the card files are read from, for their hashes.
    work: PathBuf,
    /// Whether the epoch's events were pruned.
    pruned: bool,
    registration: Registration,
    question_read: QuestionRead,
    /// Whether the API gives no events for now.
    mute: bool,
}

impl World {
    /// Logs `event`, and gives its sequence.
    fn log(&mut self, actor: &str, event: Value, receipt: Value, opened: &[&str]) -> usize {
        let seq = self.events.len() + 1;
        let mut row = json!({"seq": seq, "at": seq * 60, "actor": actor, "verb": event["verb"],
            "event": event, "opened": opened});
        if !receipt.is_null() {
            row["receipt"] = receipt;
        }
        self.events.push(row);
        seq
    }

    /// Logs `event` on `card` and keeps it in the card's history, with the same sequence.
    fn history(&mut self, card: &str, actor: &str, event: Value) -> usize {
        let seq = self.log(actor, event, Value::Null, &[]);
        let row = self.events.last().unwrap().clone();
        self.get(card).history.push(row);
        seq
    }

    fn get(&mut self, card: &str) -> &mut Card {
        self.cards.get_mut(&card.to_ascii_lowercase()).unwrap()
    }

    /// A version on `lane-a` that follows `follows`, or starts a line.
    fn create(&mut self, id: &str, follows: Option<&str>) {
        self.create_on(id, "lane-a", follows);
    }

    /// As `create`, on `lane`, its file registered from `cards/demo/`.
    fn create_on(&mut self, id: &str, lane: &str, follows: Option<&str>) {
        self.create_from(id, lane, follows, &format!("cards/demo/{id}.md"));
    }

    /// As `create_on`, its file registered from `path` at the current commit.
    fn create_from(&mut self, id: &str, lane: &str, follows: Option<&str>, path: &str) {
        let file = self.pin_of(id, &self.pin, path);
        self.create_pinned(id, lane, follows, file);
    }

    /// A card's pin: `path` at `commit`, with the sha256 of the bytes there. A fixture that
    /// pins a file the commit lacks is a mistake, and fails the test.
    fn pin_of(&self, id: &str, commit: &str, path: &str) -> Value {
        let shown = std::process::Command::new("git")
            .current_dir(&self.work)
            .args(["show", &format!("{commit}:{path}")])
            .output()
            .unwrap();
        assert!(
            shown.status.success(),
            "{commit} holds no {path}: {}",
            String::from_utf8_lossy(&shown.stderr)
        );
        Self::pin(id, commit, &shown.stdout)
    }

    /// A pin of `bytes` at `commit`.
    fn pin(id: &str, commit: &str, bytes: &[u8]) -> Value {
        json!({"reference": format!("cmrn:demo:card/{id}@{commit}"), "hash": sha256(bytes)})
    }

    fn create_pinned(&mut self, id: &str, lane: &str, follows: Option<&str>, file: Value) {
        let mut event = json!({"verb": "create", "lane": lane, "file": file});
        if let Some(follows) = follows {
            event["follows"] = json!(follows);
        }
        let seq = self.log(
            "planner",
            event,
            json!({"kind": "created", "card": id}),
            &[],
        );
        let card = Card {
            id: id.to_owned(),
            lane: lane.to_owned(),
            state: "planned",
            why: None,
            subject: None,
            claim: None,
            history: vec![self.events[seq - 1].clone()],
            file,
            seq,
            follows: follows.map(str::to_owned),
            refusals: Vec::new(),
            shipped: None,
        };
        self.cards.insert(id.to_ascii_lowercase(), card);
    }

    /// A gate's `fix` on `card`, opening its bug card with `why`.
    fn fix(&mut self, card: &str, gate: &str, why: &'static str, reason: &str) {
        let bug = format!("{card}~bug~1");
        let gate = format!("{card}~{gate}");
        let event = json!({"verb": "verdict", "card": gate, "generation": 1, "verdict": "fix",
            "findings": [{"row": "new", "text": reason}]});
        let receipt = json!({"kind": "judged", "card": gate, "verdict": "fix"});
        let seq = self.log("gate", event, receipt, &[&bug]);
        self.get(card)
            .refusals
            .push(json!({"card": card, "bug": bug, "why": why, "seq": seq,
            "at": seq * 60, "reason": reason}));
        let made = Card {
            id: bug.clone(),
            lane: "triage".to_owned(),
            why: Some(why),
            subject: Some(card.to_owned()),
            history: Vec::new(),
            refusals: Vec::new(),
            follows: None,
            seq,
            ..self.get(card).clone()
        };
        self.cards.insert(bug, made);
    }

    /// `card`'s preflight refuses it.
    fn refuse(&mut self, card: &str) {
        let reason = format!("fizzle: {card} cannot work as written");
        self.fix(card, "pre~1", "refusal", &reason);
    }

    /// `card`'s reviews spend its rounds.
    fn cap(&mut self, card: &str) {
        self.fix(card, "review~3", "cap_rounds", "still wrong");
    }

    fn ship(&mut self, card: &str) {
        let event =
            json!({"verb": "force", "card": card, "reason": "set", "form": {"kind": "ship"}});
        let seq = self.history(card, "admin", event);
        let card = self.get(card);
        (card.state, card.shipped) = ("shipped", Some(seq));
    }

    /// The owner ships a stop card with a summary, as `cm answer ship` keeps it: a note.
    fn answer(&mut self, card: &str, note: &str) {
        let event = json!({"verb": "note", "card": card, "generation": 1, "note": note});
        self.history(card, "disputes", event);
        self.get(card).state = "shipped";
    }

    fn line(card: &Card) -> Value {
        let mut line = json!({"card": card.id, "lane": card.lane, "state": card.state,
            "stale": [], "waits_on": []});
        if let Some(subject) = &card.subject {
            line["subject"] = json!(subject);
        }
        line
    }

    fn view(card: &Card) -> Value {
        let role = match card.why {
            Some(why) => json!({"kind": "bug", "why": why}),
            None => json!({"kind": "work", "commits": [], "moves": 0, "pin": 1,
                "relies_on": [], "file": card.file}),
        };
        let standing = match card.state {
            "planned" => json!({"kind": "planned"}),
            "working" => json!({"kind": "working", "generation": 1, "cut": false,
                "launch": "launch-1", "claim": card.claim}),
            "submitted" => json!({"kind": "submitted", "stage": 0, "submission": {"adopts": []}}),
            "shipped" => json!({"kind": "done", "submission": {"adopts": []}}),
            _ => json!({"kind": "cancelled"}),
        };
        json!({"line": Self::line(card), "history": card.history, "lineage": "l-1",
            "detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
                "edits": 0, "generation": 1, "notes": [], "role": role,
                "seat": {"band": "work", "position": 1}, "standing": standing,
                "submissions": 0}})
    }

    /// The first card of the line `card` is in.
    fn root(&self, card: &str) -> String {
        let card = &self.cards[&card.to_ascii_lowercase()];
        match &card.follows {
            Some(before) => self.root(before),
            None => card.id.clone(),
        }
    }

    /// The line of `card`, as the API reads it.
    fn line_view(&self, card: &str) -> Value {
        let line = self.root(card);
        let mut versions: Vec<&Card> = self
            .cards
            .values()
            .filter(|c| c.why.is_none() && self.root(&c.id) == line)
            .collect();
        versions.sort_by_key(|c| c.seq);
        let answers: Vec<&Value> = self
            .answers
            .iter()
            .filter(|a| self.root(a["card"].as_str().unwrap()) == line)
            .collect();
        let shipped = versions
            .iter()
            .filter_map(|c| c.shipped.map(|seq| (seq, "shipped", c.id.as_str())));
        let answered = answers.iter().map(|a| {
            let seq = usize::try_from(a["seq"].as_u64().unwrap()).unwrap();
            (seq, "answer", a["card"].as_str().unwrap())
        });
        let restart = shipped.chain(answered).max();
        let since = restart.map_or(0, |(seq, _, _)| seq as u64);
        let refusals: Vec<&Value> = versions
            .iter()
            .flat_map(|c| &c.refusals)
            .filter(|r| r["why"] == "cap_rounds" && r["seq"].as_u64().unwrap() > since)
            .collect();
        let cards: Vec<Value> = versions
            .iter()
            .enumerate()
            .map(|(n, c)| {
                let mut row = json!({"card": c.id, "seq": c.seq, "version": n + 1,
                    "lane": c.lane, "state": c.state, "refusals": c.refusals});
                if let Some(follows) = &c.follows {
                    row["follows"] = json!(follows);
                }
                row
            })
            .collect();
        let mut view = json!({"line": line, "cards": cards, "answers": answers,
            "refusals_since": refusals});
        if let Some((seq, kind, card)) = restart {
            view["restart"] = json!({"kind": kind, "card": card, "seq": seq});
        }
        view
    }

    /// Registers the card a `PUT` names, unless its file names another.
    fn put(&mut self, card: &str, req: &Request) -> (u16, String) {
        let body = req.json();
        if let Some(refused) = misnamed("demo", card, &body["file"]) {
            return refused;
        }
        let commit = body["file"]["commit"].as_str().unwrap();
        let file = json!({"reference": format!("cmrn:demo:card/{card}@{commit}"),
            "hash": body["file"]["hash"]});
        let lane = body["lane"].as_str().unwrap();
        self.create_pinned(card, lane, body["follows"].as_str(), file);
        written(json!({"kind": "created", "card": card}))
    }

    fn answer_to(&mut self, req: &Request) -> (u16, String) {
        let path = req.path.split('?').next().unwrap().to_owned();
        let parts: Vec<&str> = path.trim_start_matches("/v1/epochs/").split('/').collect();
        if parts[0] != "demo" {
            return (404, problem("no_such_epoch", "no such epoch"));
        }
        let ok = |body: Value| (200, body.to_string());
        let unknown = || (404, problem("no_such_card", "no such card"));
        match (req.method.as_str(), &parts[1..]) {
            ("GET", ["events"])
                if matches!(self.question_read, QuestionRead::NeitherScope)
                    && self.cards.contains_key("x-stopped") =>
            {
                (403, problem("wrong_scope", "cannot read events"))
            }
            ("GET", ["events"]) if self.mute => (503, json!({"error": "unavailable"}).to_string()),
            ("GET", ["events"]) => {
                ok(json!({"lineage": "l-1", "page": "all", "entries": self.events}))
            }
            ("GET", ["board"]) => {
                let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
                board["cards"] = self
                    .cards
                    .values()
                    .filter(|c| !matches!(c.state, "shipped" | "cancelled"))
                    .map(Self::line)
                    .collect();
                ok(board)
            }
            ("GET", ["cards", card]) => {
                let Some(found) = self.cards.get(&card.to_ascii_lowercase()) else {
                    return unknown();
                };
                let mut view = Self::view(found);
                if *card != "x-stopped" {
                    return ok(view);
                }
                match self.question_read {
                    QuestionRead::Normal => (),
                    QuestionRead::NoCreation => view["history"] = json!([]),
                    QuestionRead::NoReceipt => {
                        view["history"][0]
                            .as_object_mut()
                            .unwrap()
                            .remove("receipt");
                    }
                    QuestionRead::OtherReceipt => {
                        view["history"][0]["receipt"]["card"] = json!("other")
                    }
                    QuestionRead::Malformed => view["history"] = json!("unreadable"),
                    QuestionRead::Refused(status, code) => {
                        return (status, problem(code, "cannot read card"));
                    }
                    QuestionRead::NeitherScope => {
                        return (403, problem("wrong_scope", "cannot read card"));
                    }
                }
                ok(view)
            }
            ("GET", ["cards", _, "line"]) if self.pruned => (
                409,
                problem("history_unavailable", "the epoch's events were pruned"),
            ),
            ("GET", ["cards", card, "line"]) => match self.cards.get(&card.to_ascii_lowercase()) {
                Some(found) if found.why.is_some() => {
                    (409, problem("not_work", "the card is no work card"))
                }
                Some(_) => ok(self.line_view(card)),
                None => unknown(),
            },
            ("POST", ["cards", card, "register"]) => {
                quota::assert_scope(req, "run");
                assert_eq!(req.json(), json!({"lane":"disputes"}));
                if matches!(self.registration, Registration::Down) {
                    return (503, problem("github_timeout", "read timed out"));
                }
                let tip = sh(&self.work, &["rev-parse", "origin/main"]);
                let path = sh(
                    &self.work,
                    &["diff-tree", "--no-commit-id", "--name-only", "-r", &tip],
                );
                let pin = self.pin_of(card, &tip, &path);
                if let Registration::Taken(lane) = self.registration {
                    self.create_pinned(card, lane, None, pin);
                    return (409, problem("card_exists", "already filed"));
                }
                self.create_pinned(card, "disputes", None, pin);
                written(json!({"kind":"created","card":card}))
            }
            ("PUT", ["cards", card] | ["claims", _, "children", card]) => self.put(card, req),
            ("POST", ["cards", card, "notes"]) => {
                let body = req.json();
                let note = json!({"verb": "card_note", "card": card, "note": body["note"]});
                let seq = self.history(card, "admin", note);
                if let Some(commit) = body["answer"].as_str() {
                    self.answers
                        .push(json!({"card": card, "seq": seq, "at": seq * 60,
                        "actor": "admin", "commit": commit, "words": body["note"]}));
                }
                written(json!({"kind": "card_noted", "card": card, "actor": "admin", "at": 1}))
            }
            // What `cm answer <card> ship` sends: a start, the claim, its note and its result.
            ("POST", ["lanes", "disputes", "starts"]) => {
                ok(json!({"lane": "disputes", "launch": req.json()["launch"]}))
            }
            ("POST", ["lanes", "disputes", "claims"]) => {
                let card = req.json()["card"].as_str().unwrap().to_owned();
                ok(
                    json!({"kind": "claimed", "repeated": false, "claim": card, "card": card,
                    "card_kind": "work", "generation": 1, "pins": []}),
                )
            }
            ("POST", ["claims", card, "notes"]) => {
                let note = json!({"verb": "note", "card": card, "generation": 1,
                    "note": req.json()["note"]});
                self.history(card, "disputes", note);
                written(json!({"kind": "noted", "card": card}))
            }
            ("POST", ["claims", card, "result"]) => {
                self.get(card).state = "shipped";
                written(json!({"kind": "submitted", "card": card, "submission": 1}))
            }
            _ => (404, problem("no_path", &path)),
        }
    }
}

fn written(receipt: Value) -> (u16, String) {
    let body = json!({"repeated": false, "receipt": receipt, "opened": []});
    (200, body.to_string())
}

struct Rig {
    dir: tempfile::TempDir,
    work: PathBuf,
    tokens: PathBuf,
    world: Arc<Mutex<World>>,
    api: StandIn,
}

/// The file of the work card `id` of `epoch`.
fn card_file(epoch: &str, id: &str) -> String {
    format!(
        "+++\nname = \"cmrn:{epoch}:card/{id}\"\ntitle = \"x\"\nclasses = [\"change\"]\nrepo = \"o/r\"\nrelies_on = []\n+++\n\nbody\n"
    )
}

/// The API's refusal of a card file whose header has no `name`, or another card's.
fn misnamed(epoch: &str, card: &str, file: &Value) -> Option<(u16, String)> {
    let text = file["text"].as_str().unwrap();
    let header = text.split("+++\n").nth(1).unwrap();
    let header: toml::Table = header.parse().unwrap();
    let wanted = format!("cmrn:{epoch}:card/{card}");
    match header.get("name").and_then(|name| name.as_str()) {
        None => Some((422, problem("header_fields", "the header has no name"))),
        Some(name) if !name.eq_ignore_ascii_case(&wanted) => Some((
            422,
            problem("name_mismatch", &format!("{name} is not {wanted}")),
        )),
        Some(_) => None,
    }
}

/// The commit an answer is said to be in.
const ANSWER: &str = "0123456789abcdef0123456789abcdef01234567";

/// What a registration is told that names neither option, or both.
const CHOOSE: &str = "Add --follows <card> if this is another try at that card's work, so its failed builds count. Otherwise add --new-line.";

impl Rig {
    /// Card files `x`, `x-2`, `x-3`, `x-4`, `y`, `y-2`, `z` and `z-2` in `cards/demo/`, on origin's
    /// main, and read and plan tokens for `demo`. Cards the stand-in creates are registered
    /// at that commit.
    fn new() -> Self {
        Self::with_files(&[])
    }

    /// As `new`, with `more` files on main too.
    fn with_files(more: &[(&str, &str)]) -> Self {
        let mut files: Vec<(String, String)> = ["x", "x-2", "x-3", "x-4", "y", "y-2", "z", "z-2"]
            .iter()
            .map(|id| (format!("cards/demo/{id}.md"), card_file("demo", id)))
            .collect();
        files.extend(more.iter().map(|(p, t)| ((*p).to_owned(), (*t).to_owned())));
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        Self::from_files(&files)
    }

    fn from_files(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), files);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "read", None);
        token(&tokens, "demo", "plan", None);
        token(&tokens, "demo", "run", None);
        let world = Arc::new(Mutex::new(World {
            pin: sh(&work, &["rev-parse", "HEAD"]),
            work: work.clone(),
            ..World::default()
        }));
        let shared = world.clone();
        let api = StandIn::start(move |req, _| shared.lock().unwrap().answer_to(req));
        Self {
            dir,
            work,
            tokens,
            world,
            api,
        }
    }

    fn with<T>(&self, change: impl FnOnce(&mut World) -> T) -> T {
        change(&mut self.world.lock().unwrap())
    }

    fn origin_main(&self) -> String {
        sh(&self.dir.path().join("origin.git"), &["rev-parse", "main"])
    }

    fn origin_holds(&self, path: &str) -> Option<String> {
        let origin = self.dir.path().join("origin.git");
        let out = std::process::Command::new("git")
            .current_dir(origin)
            .args(["show", &format!("main:{path}")])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap())
    }

    /// cm on `demo`, started in `dir`.
    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        cm_command()
            .current_dir(dir)
            .env("CM_API", &self.api.url)
            .env("CM_TOKEN_DIR", &self.tokens)
            .env("CM_PATIENCE_SECONDS", "0")
            .args(["--epoch", "demo"])
            .args(args)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.work, args)
    }

    /// `cm card create` of `path` in the checkout on `lane`, written now if new.
    fn create_file(&self, path: &str, lane: &str, said: &[&str]) -> Output {
        let file = self.work.join(path);
        if !file.exists() {
            let id = file.file_stem().unwrap().to_str().unwrap();
            std::fs::write(&file, card_file("demo", id)).unwrap();
        }
        let args = ["card", "create", "--lane", lane, "--file", path];
        self.run(&[&args[..], said].concat())
    }

    /// `cm card create --follows` of `cards/demo/<id>.md` on `lane-a`.
    fn create(&self, id: &str, follows: &str) -> Output {
        let path = format!("cards/demo/{id}.md");
        self.create_file(&path, "lane-a", &["--follows", follows])
    }

    /// `cm child --claim claim-1` under triage's claim, writing `cards/demo/<id>.md` on `on`.
    fn child(&self, id: &str, on: &str, said: &[&str]) -> Output {
        token(&self.tokens, "demo", "work", Some("triage"));
        let (at, file) = (self.origin_main(), format!("cards/demo/{id}.md"));
        let args = [
            "child", "--lane", "triage", "--claim", "claim-1", "--on", on, "--file", &file, "--at",
            &at, "--front",
        ];
        self.run(&[&args[..], said].concat())
    }

    /// `cm answer <card> ship`, as the operator records the owner's answer to a stop card.
    fn ship(&self, card: &str, words: &str) {
        token(&self.tokens, "demo", "work", Some("disputes"));
        let args = [
            "answer",
            "--card",
            card,
            "ship",
            "--commit",
            ANSWER,
            "--summary",
            words,
        ];
        let out = self.run(&args);
        assert!(out.status.success(), "{:?}", text(&out));
    }

    /// `cm card note --answer`, with the admin token.
    fn answer(&self, card: &str, words: &str) -> Output {
        token(&self.tokens, "demo", "admin", None);
        self.run(&[
            "card", "note", "--card", card, "--answer", ANSWER, "--note", words,
        ])
    }

    /// What `cm card show --line` prints of `card`'s line.
    fn shown(&self, card: &str) -> String {
        let out = self.run(&["card", "show", "--card", card, "--line"]);
        assert!(out.status.success(), "{:?}", text(&out));
        text(&out).0
    }

    fn stop(&self, card: &str) -> Output {
        self.run(&["card", "stop", "--card", card])
    }

    fn check_confirmation(&self, fallback: bool) {
        let requests = self.api.requests();
        let mut confirmation = requests
            .iter()
            .skip_while(|r| !r.path.ends_with("/register"));
        assert_eq!(
            confirmation.next().unwrap().path,
            "/v1/epochs/demo/cards/x-stopped/register"
        );
        let read = confirmation.next().unwrap();
        assert_eq!(read.method, "GET");
        assert_eq!(read.path, "/v1/epochs/demo/cards/x-stopped");
        quota::assert_scope(read, "read");
        if fallback {
            let events = confirmation.next().unwrap();
            assert!(events_read(events));
            quota::assert_scope(events, "read");
        }
        assert!(confirmation.next().is_none());
        assert!(
            self.origin_holds("store/factory/cards/demo/x-stopped.md")
                .is_some()
        );
    }

    /// The cards the stand-in was asked to create, as `<card> on <lane>`, with the card each
    /// follows.
    fn created(&self) -> Vec<String> {
        let puts = self
            .api
            .writes()
            .into_iter()
            .filter(|r| r.method == "PUT" || r.path.ends_with("/register"));
        puts.map(|r| {
            let (body, card) = (
                r.json(),
                r.path
                    .trim_end_matches("/register")
                    .rsplit('/')
                    .next()
                    .unwrap(),
            );
            let lane = body["lane"].as_str().unwrap();
            match body["follows"].as_str() {
                Some(follows) => format!("{card} on {lane} after {follows}"),
                None => format!("{card} on {lane}"),
            }
        })
        .collect()
    }

    /// The text of the stop card the stand-in was asked to create.
    fn stop_text(&self) -> String {
        let path = sh(
            &self.work,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "origin/main",
            ],
        );
        self.origin_holds(&path).unwrap()
    }
}

/// Both `x` and its successor `y` spent their review rounds.
fn twice_refused(rig: &Rig) {
    rig.with(|w| {
        w.create("x", None);
        w.cap("x");
        w.get("x").state = "cancelled";
        w.create("y", Some("x"));
        w.cap("y");
    });
}

/// The line `twice_refused` leaves, as cm prints it.
const TWICE: &str = "v1 x lane-a cancelled; round cap, x~bug~1: still wrong\n\
    v2 y lane-a planned; round cap, y~bug~1: still wrong\n\
    A build counts when it runs out of review rounds. Preflight returns do not count.\n\
    failed builds since the line began: 2";

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn registers(out: &Output) -> String {
    let (stdout, stderr) = text(out);
    assert!(out.status.success(), "{stdout}{stderr}");
    stderr
}

/// The output of a command that failed, its error holding `why`.
fn fails(out: &Output, why: &str) -> String {
    let (stdout, stderr) = text(out);
    assert!(!out.status.success(), "{stdout}{stderr}");
    assert!(stderr.contains(why), "{stderr}");
    stderr
}

fn refused(out: &Output) -> String {
    fails(out, "This line stops at 2 failed builds.")
}

/// The refusal ends with the command that records an answer on the stop card `card`.
fn says_how_to_answer(stderr: &str, card: &str) {
    let how = format!(
        "If the owner has already answered, the operator records it with: cm --epoch demo answer --card {card} ship --commit <commit that holds the answer> --summary \"<the answer>\". Then register this version again."
    );
    assert!(stderr.trim_end().ends_with(&how), "{stderr}");
}

#[test]
fn only_a_child_must_choose_a_line_on_a_work_lane() {
    let rig = Rig::new();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/demo/new.md"), card_file("demo", "new")).unwrap();
    let both = ["--follows", "x", "--new-line"];
    fails(&rig.child("z", "lane-a", &[]), CHOOSE);
    for out in [
        rig.create_file("cards/demo/new.md", "lane-a", &both),
        rig.child("z", "lane-a", &both),
    ] {
        fails(&out, "not both");
    }
    for lane in ["disputes", "mac"] {
        for said in [&["--follows", "x"][..], &["--new-line"], &both] {
            let create = rig.create_file("cards/demo/new.md", lane, said);
            for out in [create, rig.child("z", lane, said)] {
                fails(&out, &format!("A card on {lane} is no version of a line"));
            }
        }
    }
    // Refused before anything was pushed or sent.
    assert!(rig.api.requests().is_empty());
    assert_eq!(rig.origin_main(), before);
    let help = text(&rig.run(&["child", "--help"])).0;
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    for part in [
        "two failed builds",
        "runs out of review rounds",
        "Preflight returns do not count",
    ] {
        assert!(help.contains(part), "{help}");
    }
    let help = text(&rig.run(&["card", "create", "--help"])).0;
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        help.contains("omitting follows starts a new line"),
        "{help}"
    );
    registers(&rig.create_file("cards/demo/new.md", "lane-a", &[]));
    assert_eq!(rig.created(), ["new on lane-a"]);
}

#[test]
fn header_follows_counts_before_a_push_and_must_agree_with_the_flags() {
    let rig = Rig::new();
    twice_refused(&rig);
    let path = "cards/demo/next.md";
    let file =
        card_file("demo", "next").replacen("+++\n", "+++\nlane = 'lane-a'\nfollows = 'y'\n", 1);
    std::fs::write(rig.work.join(path), &file).unwrap();
    let before = rig.origin_main();
    let stderr = fails(
        &rig.create_file(path, "lane-b", &["--follows", "x"]),
        "header lane lane-a",
    );
    assert!(stderr.contains("header follows y"), "{stderr}");
    let stderr = fails(
        &rig.create_file(path, "lane-b", &["--new-line"]),
        "header lane lane-a",
    );
    assert!(
        stderr.contains("header follows y") && stderr.contains("--new-line"),
        "{stderr}"
    );
    assert_eq!(rig.origin_main(), before);
    refused(&rig.create_file(path, "lane-a", &[]));
    assert!(rig.origin_holds(path).is_none());
    rig.ship("x-stopped", "go ahead");
    registers(&rig.create_file(path, "lane-a", &[]));
    assert!(rig.created().contains(&"next on lane-a after y".to_owned()));
}

#[test]
fn follows_is_sent_and_a_new_line_or_a_persons_card_reads_no_line() {
    let rig = Rig::new();
    twice_refused(&rig);
    // A name that ends in a number says nothing of the line, whatever the count of x's.
    registers(&rig.create_file("cards/demo/x-3.md", "lane-a", &["--new-line"]));
    registers(&rig.create_file("cards/demo/x-4.md", "disputes", &[]));
    registers(&rig.child("y-2", "lane-a", &["--new-line"]));
    registers(&rig.child("z-2", "mac", &[]));
    assert!(rig.api.requests().iter().all(|r| r.method == "PUT"));
    // One refusal: the next version registers, by either command.
    rig.with(|w| w.cap("x-3"));
    registers(&rig.create("x-2", "x-3"));
    registers(&rig.child("z", "lane-a", &["--follows", "x-2"]));
    assert_eq!(
        rig.created(),
        [
            "x-3 on lane-a",
            "x-4 on disputes",
            "y-2 on lane-a",
            "z-2 on mac",
            "x-2 on lane-a after x-3",
            "z on lane-a after x-2",
        ]
    );
}

#[test]
fn stop_shows_preflight_reasons_but_counts_only_spent_build_rounds() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("x", None);
        w.refuse("x");
        w.create("y", Some("x"));
        w.cap("y");
    });
    let before = rig.origin_main();
    std::fs::remove_file(rig.tokens.join("demo/@run.jwt")).unwrap();
    let out = rig.stop("y");
    assert_eq!(registers(&out), "");
    let expected = "v1 x lane-a planned; preflight, x~bug~1: fizzle: x cannot work as written\n\
         v2 y lane-a planned; round cap, y~bug~1: still wrong\n\
         A build counts when it runs out of review rounds. Preflight returns do not count.\n\
         failed builds since the line began: 1\n";
    assert_eq!(text(&out).0, expected);
    assert_eq!(rig.shown("x"), expected);
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn stop_counts_only_caps_after_a_ship_or_recorded_answer() {
    for restart in ["x shipped", "the owner's answer on x"] {
        let rig = Rig::new();
        rig.with(|w| {
            w.create("x", None);
            w.cap("x");
        });
        if restart == "x shipped" {
            rig.with(|w| w.ship("x"));
        } else {
            registers(&rig.answer("x", "try again"));
        }
        rig.with(|w| {
            w.create("y", Some("x"));
            w.cap("y");
        });
        let before = rig.origin_main();
        let writes = rig.api.writes().len();
        let out = rig.stop("x");
        registers(&out);
        let shown = text(&out).0;
        assert_eq!(shown.matches("round cap").count(), 2, "{shown}");
        assert!(
            shown.ends_with(&format!("failed builds since {restart}: 1\n")),
            "{shown}"
        );
        assert_eq!(rig.api.writes().len(), writes);
        assert_eq!(rig.origin_main(), before);
    }
}

#[test]
fn stop_from_either_version_files_one_question_without_a_draft() {
    for (first, other) in [("x", "y"), ("y", "x")] {
        let y = card_file("demo", "y").replace("o/r", "current/repo");
        let rig = Rig::from_files(&[
            ("cards/demo/x.md", &card_file("demo", "x")),
            ("cards/demo/x-2.md", &card_file("demo", "x-2")),
            ("cards/demo/y.md", &y),
        ]);
        rig.with(|w| {
            w.create("x", None);
            w.refuse("x");
            w.create("x-2", Some("x"));
            w.cap("x-2");
            w.create("y", Some("x-2"));
            w.fix("y", "review~3", "cap_rounds", "missing test");
        });
        let mixed = "v1 x lane-a planned; preflight, x~bug~1: fizzle: x cannot work as written\n\
             v2 x-2 lane-a planned; round cap, x-2~bug~1: still wrong\n\
             v3 y lane-a planned; round cap, y~bug~1: missing test\n\
             A build counts when it runs out of review rounds. Preflight returns do not count.\n\
             failed builds since the line began: 2";
        std::fs::remove_file(rig.tokens.join("demo/@plan.jwt")).unwrap();
        let local = rig.work.join("cards/demo/y.md");
        std::fs::write(&local, "local edits").unwrap();
        let before = rig.origin_main();
        let versions = rig.with(|w| w.line_view("x"));
        assert_eq!(rig.shown(first), format!("{mixed}\n"));
        assert!(rig.api.writes().is_empty());
        assert_eq!(rig.origin_main(), before);

        let out = rig.stop(first);
        assert_eq!(registers(&out), "");
        rig.check_confirmation(false);
        let shown = text(&out).0;
        assert!(
            shown.starts_with(&format!("{mixed}\nfiled x-stopped on disputes")),
            "{shown}"
        );
        assert!(!shown.contains("register this version"), "{shown}");
        let pushed = rig.origin_main();
        assert_eq!(
            sh(&rig.work, &["diff", "--name-only", &before, &pushed]),
            "store/factory/cards/demo/x-stopped.md"
        );
        assert_eq!(sh(&rig.work, &["rev-parse", "origin/main^"]), before);
        let question = rig.stop_text();
        for part in [
            "title = \"The card line x stopped after 2 failed builds. What next?\"",
            "+++\n\nThe card line x stopped after 2 failed builds and awaits the owner's answer.",
            &mixed.replace(" lane-a planned;", ";"),
        ] {
            assert!(question.contains(part), "{question}");
        }
        assert!(question.contains("repo = \"current/repo\""), "{question}");

        let again = rig.stop(other);
        assert_eq!(registers(&again), "");
        let shown = text(&again).0;
        assert!(
            shown.starts_with(&format!("{mixed}\nx-stopped is already waiting")),
            "{shown}"
        );
        assert!(!shown.contains("register this version"), "{shown}");
        assert_eq!(rig.created(), ["x-stopped on disputes"]);
        assert_eq!(rig.api.writes().len(), 1);
        assert_eq!(rig.with(|w| w.line_view("y")), versions);
        assert_eq!(rig.origin_main(), pushed);
        assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);
        assert_eq!(sh(&rig.work, &["status", "--short"]), "M cards/demo/y.md");
        assert_eq!(std::fs::read_to_string(local).unwrap(), "local edits");
    }
}

#[test]
fn the_question_reports_all_failed_builds_since_the_answer() {
    let rig = Rig::new();
    twice_refused(&rig);
    registers(&rig.answer("y", "go on"));
    rig.with(|w| {
        for (card, follows) in [("z", "y"), ("z-2", "z"), ("x-4", "z-2")] {
            w.create(card, Some(follows));
            w.cap(card);
        }
    });
    registers(&rig.stop("x"));
    let question = rig.stop_text();
    for part in [
        "title = \"The card line x stopped after 3 failed builds. What next?\"",
        "+++\n\nThe card line x stopped after 3 failed builds and awaits the owner's answer.",
        "failed builds since the owner's answer on y: 3",
    ] {
        assert!(question.contains(part), "{question}");
    }
}

#[test]
fn stop_retries_an_unconfirmed_registration_without_another_push() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| w.registration = Registration::Down);
    let out = rig.stop("y");
    let why = fails(&out, "queued x-stopped on main, registration unconfirmed");
    assert!(why.contains("read timed out"), "{why}");
    assert!(!why.contains("register this version"), "{why}");
    assert_eq!(text(&out).0, format!("{TWICE}\n"));
    let queued = rig.origin_main();
    assert!(
        rig.origin_holds("store/factory/cards/demo/x-stopped.md")
            .is_some()
    );

    rig.with(|w| w.registration = Registration::Ready);
    let retry = rig.stop("x");
    registers(&retry);
    assert!(text(&retry).0.contains("filed x-stopped on disputes"));
    assert_eq!(
        rig.created(),
        ["x-stopped on disputes", "x-stopped on disputes"]
    );
    assert_eq!(rig.origin_main(), queued);
}

#[test]
fn stop_checks_a_racing_registration_and_counts_from_the_answered_question() {
    for lane in ["lane-a", "disputes"] {
        let rig = Rig::new();
        twice_refused(&rig);
        rig.with(|w| w.registration = Registration::Taken(lane));
        let out = rig.stop("x");
        rig.check_confirmation(false);
        if lane != "disputes" {
            let why = fails(&out, "registration unconfirmed");
            assert!(why.contains("different file or destination"), "{why}");
            assert_eq!(text(&out).0, format!("{TWICE}\n"));
            continue;
        }
        registers(&out);
        assert!(text(&out).0.contains("filed x-stopped on disputes"));
        let pushed = rig.origin_main();
        rig.with(|w| w.answer("x-stopped", "go on"));
        let after = rig.run(&["--json", "card", "stop", "--card", "y"]);
        registers(&after);
        let report: Value = serde_json::from_slice(&after.stdout).unwrap();
        assert_eq!(
            report,
            json!({
                "line": rig.with(|w| w.line_view("y")),
                "count": 0, "since": "x-stopped was filed", "question": null
            })
        );
        assert_eq!(rig.api.writes().len(), 1);
        assert_eq!(rig.origin_main(), pushed);
    }
}

#[test]
fn stop_keeps_the_question_queued_without_creation_evidence() {
    for (read, cause) in [
        (QuestionRead::NoCreation, "no create event for x-stopped"),
        (QuestionRead::NoReceipt, "no create event for x-stopped"),
        (QuestionRead::OtherReceipt, "no create event for x-stopped"),
        (QuestionRead::Malformed, "get_card"),
        (QuestionRead::Refused(403, "wrong_epoch"), "wrong_epoch"),
        (
            QuestionRead::Refused(503, "github_timeout"),
            "github_timeout",
        ),
    ] {
        let rig = Rig::new();
        twice_refused(&rig);
        rig.with(|w| w.question_read = read);
        let out = rig.stop("x");
        let why = fails(&out, "queued x-stopped on main, registration unconfirmed");
        assert!(why.contains(cause), "{why}");
        assert_eq!(text(&out).0, format!("{TWICE}\n"));
        rig.check_confirmation(false);
    }
}

#[test]
fn stop_checks_events_only_when_the_question_read_lacks_scope() {
    let events = QuestionRead::Refused(403, "wrong_scope");
    for (read, registration, cause) in [
        (events, Registration::Ready, None),
        (
            events,
            Registration::Taken("lane-a"),
            Some("different file or destination"),
        ),
        (
            QuestionRead::NeitherScope,
            Registration::Ready,
            Some("cannot read events"),
        ),
    ] {
        let rig = Rig::new();
        twice_refused(&rig);
        rig.with(|w| {
            w.question_read = read;
            w.registration = registration;
        });
        let out = rig.stop("x");
        rig.check_confirmation(true);
        if let Some(cause) = cause {
            let why = fails(&out, "queued x-stopped on main, registration unconfirmed");
            assert!(why.contains(cause), "{why}");
        } else {
            registers(&out);
            assert!(text(&out).0.contains("filed x-stopped on disputes"));
        }
    }
}

#[test]
fn stop_fails_without_publishing_when_history_or_the_pin_is_unreadable() {
    let rig = Rig::new();
    twice_refused(&rig);
    let before = rig.origin_main();
    rig.with(|w| w.pruned = true);
    fails(&rig.stop("x"), "history_unavailable");
    rig.with(|w| {
        w.pruned = false;
        w.mute = true;
    });
    fails(&rig.stop("y"), "the API failed");
    rig.with(|w| {
        w.mute = false;
        w.get("y").file = World::pin("y", &w.pin, b"elsewhere");
    });
    let out = rig.stop("x");
    let why = fails(&out, "could not file x-stopped");
    assert!(why.contains("no file at"), "{why}");
    assert_eq!(text(&out).0, format!("{TWICE}\n"));
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn a_line_refused_twice_registers_nothing_and_files_one_stop_card_named_after_it() {
    let rig = Rig::new();
    twice_refused(&rig);
    let before = rig.origin_main();
    let stderr = refused(&rig.create("z", "y"));
    assert!(stderr.contains(TWICE), "{stderr}");
    assert!(
        stderr.contains("filed x-stopped on disputes in epoch demo"),
        "{stderr}"
    );
    says_how_to_answer(&stderr, "x-stopped");
    // No create for z; one stop card on disputes, which follows nothing.
    assert_eq!(rig.created(), ["x-stopped on disputes"]);
    let stop = rig.stop_text();
    assert_eq!(
        stop,
        format!(
            "+++\nname = \"cmrn:demo:card/x-stopped\"\ntitle = \"The card line x stopped after 2 failed builds. What next?\"\nclasses = [\"owner-question\"]\nlane = \"disputes\"\nrepo = \"o/r\"\nrelies_on = []\n+++\n\nThe card line x stopped after 2 failed builds and awaits the owner's answer.\n\n```text\n{}\n```\n\n## Outcome\n\nThe owner says what happens to the line: drop it, or what the next version must change.\n\n## Acceptance\n\nAn answer from the owner.\n",
            TWICE
                .replace(" lane-a cancelled;", ";")
                .replace(" lane-a planned;", ";")
        )
    );
    // Origin's main gained the stop card alone, and the checkout stayed where it was.
    let origin = rig.dir.path().join("origin.git");
    let added = sh(&origin, &["diff", "--name-only", &before, "main"]);
    assert_eq!(added, "store/factory/cards/demo/x-stopped.md");
    assert_eq!(
        rig.origin_holds("store/factory/cards/demo/x-stopped.md")
            .unwrap(),
        stop
    );
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);

    // While it waits, neither command files another.
    for out in [
        rig.create("z", "y"),
        rig.child("z", "lane-a", &["--follows", "x"]),
    ] {
        let stderr = refused(&out);
        assert!(stderr.contains(TWICE), "{stderr}");
        assert!(
            stderr.contains("x-stopped is already waiting: nothing filed"),
            "{stderr}"
        );
        says_how_to_answer(&stderr, "x-stopped");
    }
    assert_eq!(rig.created(), ["x-stopped on disputes"]);
}

#[test]
fn a_shipped_stop_card_answers_the_refusals_it_was_filed_for() {
    let rig = Rig::new();
    twice_refused(&rig);
    refused(&rig.create("z", "y"));
    assert_eq!(rig.created(), ["x-stopped on disputes"]);
    rig.ship("x-stopped", "drop the second half");
    rig.with(|w| assert_eq!(w.get("x-stopped").state, "shipped"));
    let stderr = registers(&rig.create("z", "y"));
    assert!(
        stderr.contains(
            "The owner answered x-stopped, the stop card of this line: drop the second half"
        ),
        "{stderr}"
    );
    // z refused is one refusal, though the API, which knows no stop card, counts three.
    rig.with(|w| w.cap("z"));
    let shown = rig.shown("z");
    assert!(
        shown.ends_with("\nfailed builds since x-stopped was filed: 1\n"),
        "{shown}"
    );
    registers(&rig.create("x-4", "z"));
    rig.with(|w| w.cap("x-4"));
    let stderr = refused(&rig.create("z-2", "x-4"));
    assert!(stderr.contains("filed x-stopped-2 on disputes"), "{stderr}");
    assert_eq!(
        rig.created(),
        [
            "x-stopped on disputes",
            "z on lane-a after y",
            "x-4 on lane-a after z",
            "x-stopped-2 on disputes",
        ]
    );
}

#[test]
fn a_refusal_between_a_stop_cards_filing_and_its_shipping_still_counts() {
    let rig = Rig::new();
    twice_refused(&rig);
    refused(&rig.create("z", "y"));
    // Registered some other way while the stop card waits, and refused before it ships.
    rig.with(|w| {
        w.create("z", Some("y"));
        w.cap("z");
    });
    rig.ship("x-stopped", "go on");
    let shown = rig.shown("z");
    assert!(
        shown.ends_with("\nfailed builds since x-stopped was filed: 1\n"),
        "{shown}"
    );
    registers(&rig.create("x-4", "z"));
    rig.with(|w| w.cap("x-4"));
    let stderr = refused(&rig.create("z-2", "x-4"));
    assert!(stderr.contains("filed x-stopped-2 on disputes"), "{stderr}");
}

#[test]
fn an_answer_noted_on_a_version_restarts_the_count_with_no_stop_card() {
    let rig = Rig::new();
    twice_refused(&rig);
    // Without the admin token nothing is written, and --as is not taken with it.
    let note = ["card", "note", "--card", "y", "--note", "go on"];
    let answer = [&note[..], &["--answer", ANSWER]].concat();
    fails(&rig.run(&answer), "admin.jwt");
    let as_plan = [&answer[..], &["--as", "plan"]].concat();
    fails(&rig.run(&as_plan), "cannot be used with");
    assert!(rig.api.writes().is_empty());

    registers(&rig.answer("y", "keep the first half"));
    let sent = rig.api.writes().pop().unwrap();
    assert_eq!(sent.path, "/v1/epochs/demo/cards/y/notes");
    assert_eq!(
        sent.json(),
        json!({"answer": ANSWER, "note": "keep the first half"})
    );
    let admin = std::fs::read_to_string(rig.tokens.join("demo/@admin.jwt")).unwrap();
    let bearer = format!("Bearer {}", admin.trim());
    assert_eq!(sent.header("authorization"), Some(bearer.as_str()));

    let stderr = registers(&rig.create("z", "y"));
    assert!(
        stderr.contains("The owner answered on y (0123456): keep the first half"),
        "{stderr}"
    );
    assert_eq!(rig.created(), ["z on lane-a after y"]);
}

#[test]
fn an_answer_is_not_taken_on_a_card_on_a_persons_lane() {
    let rig = Rig::new();
    twice_refused(&rig);
    refused(&rig.create("z", "y"));
    rig.with(|w| w.create_on("x-3", "mac", None));
    let before = rig.api.writes().len();
    for (card, lane) in [("x-stopped", "disputes"), ("x-3", "mac")] {
        let stderr = fails(&rig.answer(card, "go on"), &format!("{card} is on {lane}"));
        for way in [
            "on the version that failed",
            "cm answer --card <stop card> ship",
        ] {
            assert!(stderr.contains(way), "{stderr}");
        }
    }
    assert_eq!(rig.api.writes().len(), before);
}

/// `x-stopped` waits while the owner's answer is noted on `y`, and then `z` and `x-4` are
/// refused: `x-stopped` was filed before the answer, so it neither waits for nor answers those.
fn answered_beside_the_stop_card() -> Rig {
    let rig = Rig::new();
    twice_refused(&rig);
    refused(&rig.create("z", "y"));
    registers(&rig.answer("y", "go on"));
    for (card, follows) in [("z", "y"), ("x-4", "z")] {
        registers(&rig.create(card, follows));
        rig.with(|w| w.cap(card));
    }
    let stderr = refused(&rig.create("z-2", "x-4"));
    assert!(stderr.contains("filed x-stopped-2 on disputes"), "{stderr}");
    rig
}

#[test]
fn an_old_stop_card_shipped_late_changes_nothing() {
    let rig = answered_beside_the_stop_card();
    rig.ship("x-stopped-2", "once more");
    rig.ship("x-stopped", "an old answer");
    let stderr = registers(&rig.create("z-2", "x-4"));
    assert!(
        stderr.contains("x-stopped-2, the stop card of this line: once more"),
        "{stderr}"
    );

    let rig = answered_beside_the_stop_card();
    let filed = rig.created();
    rig.ship("x-stopped", "an old answer");
    let stderr = refused(&rig.create("z-2", "x-4"));
    assert!(
        stderr.contains("x-stopped-2 is already waiting: nothing filed"),
        "{stderr}"
    );
    assert_eq!(rig.created(), filed);
}

#[test]
fn a_version_that_shipped_starts_the_count_again() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        w.create("z", Some("y"));
        w.ship("z");
    });
    let shown = rig.shown("x");
    assert!(
        shown.contains("\nv3 z lane-a shipped\n")
            && shown.ends_with("failed builds since z shipped: 0\n"),
        "{shown}"
    );
    registers(&rig.create("z-2", "z"));
    assert_eq!(rig.created(), ["z-2 on lane-a after z"]);
}

#[test]
fn show_line_prints_each_version_the_answers_between_them_and_the_count() {
    let rig = Rig::new();
    twice_refused(&rig);
    registers(&rig.answer("y", "keep the\nfirst half"));
    rig.with(|w| {
        w.create("z", Some("y"));
        w.refuse("z");
        // A refusal the API gives no reason for.
        w.get("z").refusals[0]
            .as_object_mut()
            .unwrap()
            .remove("reason");
    });
    let shown = rig.shown("x");
    assert_eq!(
        shown,
        "v1 x lane-a cancelled; round cap, x~bug~1: still wrong\n\
         v2 y lane-a planned; round cap, y~bug~1: still wrong\n\
         owner (0123456): keep the first half\n\
         v3 z lane-a planned; preflight, z~bug~1\n\
         A build counts when it runs out of review rounds. Preflight returns do not count.\n\
         failed builds since the owner's answer on y: 0\n"
    );
    // Any card of the line reads the same, and --json gives the API's read.
    assert_eq!(rig.shown("z"), shown);
    let out = rig.run(&["--json", "card", "show", "--card", "y", "--line"]);
    let read: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(read, rig.with(|w| w.line_view("y")));
}

#[test]
fn show_line_prints_the_versions_and_fails_when_it_cannot_count() {
    let rig = Rig::new();
    twice_refused(&rig);
    let elsewhere = rig.dir.path();
    let show = ["card", "show", "--card", "y", "--line"];
    let (versions, _) = TWICE.split_once("\nA build counts").unwrap();
    let uncounted = |out: &Output, why: &str| {
        fails(out, &format!("failed builds can't be counted here: {why}"));
        assert_eq!(text(out).0, format!("{versions}\n"));
    };
    // In the right checkout, a failed read of the events is no success.
    rig.with(|w| w.mute = true);
    uncounted(&rig.run(&show), "the API failed: ");
    rig.with(|w| w.mute = false);
    // With no answered stop card to know by its file, the count needs no checkout.
    refused(&rig.create("z", "y"));
    let out = rig.run_in(elsewhere, &show);
    registers(&out);
    assert_eq!(text(&out).0, format!("{TWICE}\n"));
    rig.ship("x-stopped", "go on");
    uncounted(
        &rig.run_in(elsewhere, &show),
        "can't tell whether x-stopped in epoch demo is this line's stop card: ",
    );
}

#[test]
fn a_pruned_epochs_line_shows_as_unavailable_and_stops_the_registration() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| w.pruned = true);
    assert_eq!(
        rig.shown("y"),
        "the line of y is unavailable: the epoch's events were pruned\n"
    );
    let out = rig.run(&["--json", "card", "show", "--card", "y", "--line"]);
    fails(&out, "history_unavailable");
    let out = rig.create("z", "y");
    fails(
        &out,
        "the line of y in epoch demo can't be read, so its failed builds can't be counted: refused history_unavailable",
    );
    assert!(rig.api.writes().is_empty());
}

#[test]
fn a_card_that_follows_none_the_epoch_has_registers_nothing() {
    let rig = Rig::new();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/demo/new.md"), card_file("demo", "new")).unwrap();
    fails(&rig.create("new", "typo"), "refused no_such_card");
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn replace_counts_its_subjects_line_and_files_nothing() {
    let rig = Rig::new();
    twice_refused(&rig);
    let at = rig.origin_main();
    std::fs::write(rig.work.join("why.toml"), "move = 'drop'").unwrap();
    let replace = |yielded: &str, lane: &str| {
        rig.run(&[
            "decide",
            "--card",
            yielded,
            "replace",
            "--file",
            "cards/demo/z.md",
            "--at",
            &at,
            "--on",
            lane,
            "--why-file",
            "why.toml",
            "--packet-sha256",
            "stale",
        ])
    };
    // Even with the plan token available, replace leaves both the API and main alone.
    let stopped = refused(&replace("y~bug~1", "lane-a"));
    assert!(stopped.contains(TWICE), "{stopped}");
    assert!(stopped.contains("cm escalate"), "{stopped}");
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), at);
    // On a person's lane it is no version, so nothing is counted and the why is read next.
    let next = "but the command takes replace";
    fails(&replace("y~bug~1", "disputes"), next);

    refused(&rig.create("z", "y"));
    rig.ship("x-stopped", "try again");
    let stderr = fails(&replace("y~bug~1", "lane-a"), next);
    assert!(
        stderr.contains("The owner answered x-stopped, the stop card of this line: try again"),
        "{stderr}"
    );
    // A yield on another bug card has no line: the API's refusal is the answer.
    rig.with(|w| {
        w.create("x-2", None);
        w.refuse("x-2");
        w.get("x-2~bug~1").subject = Some("y~bug~1".to_owned());
    });
    fails(&replace("x-2~bug~1", "lane-a"), "refused not_work");
    // One on a lane has no card to follow, and the move is the API's to refuse.
    rig.with(|w| w.get("x-2~bug~1").subject = None);
    fails(&replace("x-2~bug~1", "lane-a"), next);
}

#[test]
fn a_worker_and_a_planner_without_the_loop_grant_only_queue_the_question() {
    let rig = Rig::new();
    twice_refused(&rig);
    let output = rig.child("z", "lane-a", &["--follows", "y"]);
    assert!(refused(&output).contains("queued x-stopped on main"));
    let pushed = rig.origin_main();
    for file in ["@plan.jwt", "@run.jwt"] {
        std::fs::remove_file(rig.tokens.join("demo").join(file)).unwrap();
    }
    let stderr = refused(&rig.create("z", "y"));
    assert!(stderr.contains("queued x-stopped on main"), "{stderr}");
    std::fs::write(rig.tokens.join("demo/@run.jwt"), "invalid").unwrap();
    let stderr = refused(&rig.create("z", "y"));
    assert!(
        stderr.contains("queued x-stopped on main") && stderr.contains("not a compact JWT"),
        "{stderr}"
    );
    assert!(!stderr.contains("file by hand"), "{stderr}");
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), pushed);
    assert!(
        !sh(&rig.work, &["log", "-1", "--format=%B", "origin/main"])
            .contains("Cm-Registration: explicit")
    );
    assert!(rig.stop_text().contains("lane = \"disputes\""));
}

#[test]
fn a_stop_header_at_another_path_than_the_registered_file_answers_nothing() {
    // One commit: the unrelated card's file, and a stop header where a stop card would be.
    let rig = Rig::with_files(&[
        ("cards/x-stopped.md", &card_file("demo", "x-stopped")),
        ("cards/demo/x-stopped.md", &own_title("x-stopped")),
    ]);
    twice_refused(&rig);
    rig.with(|w| {
        w.create_from("x-stopped", "disputes", None, "cards/x-stopped.md");
        w.answer("x-stopped", "unrelated");
    });
    let stderr = refused(&rig.create("z", "y"));
    assert!(!stderr.contains("unrelated"), "{stderr}");
    assert!(stderr.contains("filed x-stopped-2 on disputes"), "{stderr}");
}

#[test]
fn a_stop_card_whose_file_matches_no_registered_hash_cannot_be_told_and_stops_the_registration() {
    let held = card_file("demo", "x-stopped");
    for (files, why) in [
        (&[][..], "holds no file x-stopped.md"),
        (&[("cards/demo/x-stopped.md", held.as_str())], "no file at"),
    ] {
        let rig = Rig::with_files(files);
        twice_refused(&rig);
        rig.with(|w| {
            // Registered from bytes the commit does not hold.
            let file = World::pin("x-stopped", &w.pin, b"elsewhere");
            w.create_pinned("x-stopped", "disputes", None, file);
        });
        let stderr = fails(
            &rig.create("z", "y"),
            "can't tell whether x-stopped in epoch demo is this line's stop card: ",
        );
        assert!(stderr.contains(why), "{stderr}");
        assert!(rig.api.writes().is_empty());
    }
}

#[test]
fn a_stop_uses_the_newest_pinned_repo_and_the_scanned_folder() {
    let rig = Rig::new();
    twice_refused(&rig);
    let current = card_file("demo", "y").replace("o/r", "current/repo");
    let pin = commit(&rig.work, &[("cards/flat/y.md", &current)], "y again");
    rig.with(|w| w.get("y").file = w.pin_of("y", &pin, "cards/flat/y.md"));
    // The checkout's own copy says otherwise, and it is not on main: neither matters.
    std::fs::write(
        rig.work.join("cards/flat/y.md"),
        current.replace("current", "elsewhere"),
    )
    .unwrap();
    sh(&rig.work, &["checkout", "-q", "--detach"]);
    refused(&rig.create("z", "y"));
    let stop = rig.stop_text();
    assert!(stop.contains("\nrepo = \"current/repo\"\n"), "{stop}");
    // The scan can find it even when the version was pinned elsewhere.
    assert_eq!(
        rig.origin_holds("store/factory/cards/demo/x-stopped.md")
            .unwrap(),
        stop
    );
    let stderr = refused(&rig.create("z", "y"));
    assert!(stderr.contains("x-stopped is already waiting"), "{stderr}");
}

/// The line check pushes a stop card's file, so what a child's file lacks is refused before it.
#[test]
fn a_child_file_that_is_not_the_cards_own_files_no_stop_card_for_a_line_refused_twice() {
    let rig = Rig::new();
    twice_refused(&rig);
    let before = rig.origin_main();
    let child = |path: &str, text: &str| {
        let file = rig.work.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        let mut args = vec!["child", "--lane", "triage"];
        args.extend(["--claim", "claim-1", "--on", "lane-a", "--card", "x-9"]);
        args.extend(["--follows", "y", "--file", file.to_str().unwrap()]);
        rig.run(&args)
    };
    token(&rig.tokens, "demo", "work", Some("triage"));
    let own = card_file("demo", "x-9");
    for (path, file) in [
        (".claude/settings.json", "{}\n".to_owned()),
        ("drafts/demo/x-9.md", own.clone()),
        ("cards/demo/x-8.md", own.clone()),
        (
            "cards/demo/x-9.md",
            own.replace("name = \"cmrn:demo:card/x-9\"\n", ""),
        ),
    ] {
        let out = child(path, &file);
        let (_, stderr) = text(&out);
        assert!(!out.status.success(), "{path}");
        assert!(
            stderr.contains("nothing was pushed or registered"),
            "{path}: {stderr}"
        );
        assert_eq!(rig.origin_main(), before, "{path}");
        assert!(rig.api.writes().is_empty(), "{path}");
    }
    // The card's own file reaches the line check: the stop card is pushed and the child is not.
    assert!(refused(&child("cards/demo/x-9.md", &own)).contains("queued x-stopped"));
    assert!(rig.created().is_empty());
    assert!(
        rig.origin_holds("store/factory/cards/demo/x-stopped.md")
            .is_some()
    );
    assert_eq!(rig.origin_holds("cards/demo/x-9.md"), None);
}

#[test]
fn a_working_bug_card_whose_claim_id_is_not_given_refuses_a_bare_replace() {
    let rig = Rig::new();
    twice_refused(&rig);
    token(&rig.tokens, "demo", "work", Some("triage"));
    rig.with(|w| w.get("y~bug~1").state = "working");
    let out = rig.run(&[
        "bug-result",
        "--lane",
        "triage",
        "--claim",
        "claim-1",
        "replace",
        "--reason",
        "split",
    ]);
    fails(
        &out,
        "gives no claim id for the working bug card y~bug~1 on triage",
    );
    assert!(rig.api.writes().is_empty());
}

#[test]
fn an_owner_card_named_like_the_stop_card_that_is_not_one_neither_stops_nor_answers() {
    let other = card_file("demo", "x-stopped");
    let rig = Rig::with_files(&[("cards/demo/x-stopped.md", &other)]);
    twice_refused(&rig);
    rig.with(|w| w.create_on("x-stopped", "disputes", None));
    let stderr = refused(&rig.create("z", "y"));
    assert!(stderr.contains("filed x-stopped-2 on disputes"), "{stderr}");
    // Shipping the other card answers nothing: x-stopped-2 still waits.
    rig.with(|w| w.answer("x-stopped", "unrelated"));
    let stderr = refused(&rig.create("z", "y"));
    assert!(
        stderr.contains("x-stopped-2 is already waiting"),
        "{stderr}"
    );
    assert!(!stderr.contains("unrelated"), "{stderr}");
}

/// The file of a stop card its writer titled their own way.
fn own_title(id: &str) -> String {
    card_file("demo", id)
        .replace("title = \"x\"", "title = \"Is x worth another try?\"")
        .replace("\"change\"", "\"owner-question\"")
}

#[test]
fn a_stop_card_filed_by_hand_with_a_title_of_its_own_waits_and_answers() {
    for id in ["x-stopped", "x-stopped-7"] {
        let path = format!("cards/demo/{id}.md");
        let rig = Rig::with_files(&[(&path, &own_title(id))]);
        twice_refused(&rig);
        rig.with(|w| w.create_on(id, "disputes", None));
        let before = rig.origin_main();
        let stderr = refused(&rig.create("z", "y"));
        assert!(
            stderr.contains(&format!("{id} is already waiting: nothing filed")),
            "{stderr}"
        );
        says_how_to_answer(&stderr, id);
        assert!(rig.api.writes().is_empty());
        assert_eq!(rig.origin_main(), before);
        // Answered, it lets the next version register.
        rig.with(|w| w.answer(id, "try once more"));
        registers(&rig.create("z", "y"));
        assert_eq!(rig.created(), ["z on lane-a after y"]);
    }
}

#[test]
fn cards_registered_from_files_of_another_name_are_found_by_the_name_in_their_header() {
    let rig = Rig::with_files(&[
        ("drafts/third.md", &card_file("demo", "next")),
        // Another card's file mentions this one.
        ("cards/demo/w.md", "It follows cmrn:demo:card/next.\n"),
    ]);
    twice_refused(&rig);
    // The newest version: its stop card goes in the scanner's folder.
    rig.with(|w| {
        w.create_from("next", "lane-a", Some("y"), "drafts/third.md");
    });
    let stderr = refused(&rig.create("z", "next"));
    assert!(stderr.contains("filed x-stopped on disputes"), "{stderr}");
    assert!(
        rig.origin_holds("store/factory/cards/demo/x-stopped.md")
            .is_some()
    );

    // A stop card filed by hand waits.
    let rig = Rig::with_files(&[("drafts/question.md", &own_title("x-stopped"))]);
    twice_refused(&rig);
    rig.with(|w| w.create_from("x-stopped", "disputes", None, "drafts/question.md"));
    let stderr = refused(&rig.create("z", "y"));
    assert!(
        stderr.contains("x-stopped is already waiting: nothing filed"),
        "{stderr}"
    );
}

#[test]
fn a_card_named_like_the_stop_card_on_another_lane_is_not_one() {
    for lane in ["lane-a", "mac", "owner"] {
        let rig = Rig::with_files(&[("cards/demo/x-stopped.md", &own_title("x-stopped"))]);
        twice_refused(&rig);
        rig.with(|w| w.create_on("x-stopped", lane, None));
        let stderr = refused(&rig.create("z", "y"));
        assert!(stderr.contains("filed x-stopped-2 on disputes"), "{stderr}");
    }
}

/// `z` refused while the API takes no card: `id`'s file is on main, unregistered. The same
/// command again registers that file and pushes nothing.
fn finishes_the_filing_of(rig: &Rig, id: &str) {
    rig.with(|w| w.registration = Registration::Down);
    let stderr = refused(&rig.create("z", "y"));
    assert!(
        stderr.contains(&format!("queued {id} on main, registration unconfirmed: ")),
        "{stderr}"
    );
    let pushed = rig.origin_main();
    let held = rig
        .origin_holds(&format!("store/factory/cards/demo/{id}.md"))
        .unwrap();
    let name = format!("+++\nname = \"cmrn:demo:card/{id}\"\n");
    assert!(held.starts_with(&name), "{held}");
    assert!(!stderr.contains("to file by hand"), "{stderr}");

    rig.with(|w| w.registration = Registration::Ready);
    let stderr = refused(&rig.create("z", "y"));
    assert!(
        stderr.contains(&format!("filed {id} on disputes in epoch demo")),
        "{stderr}"
    );
    assert_eq!(rig.origin_main(), pushed);
    let writes = rig.api.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[1].json(), json!({"lane":"disputes"}));
    assert_eq!(writes[0].json(), writes[1].json());
}

#[test]
fn a_stop_card_pushed_but_not_registered_is_registered_by_the_next_run() {
    let rig = Rig::new();
    twice_refused(&rig);
    std::fs::remove_file(rig.tokens.join("demo/@plan.jwt")).unwrap();
    finishes_the_filing_of(&rig, "x-stopped");
}

#[test]
fn a_stop_card_pushed_under_a_later_id_is_registered_by_the_next_run() {
    // Another card's file is at x-stopped: the filing is x-stopped-2's, both times.
    let rig = Rig::with_files(&[(
        "store/factory/cards/demo/x-stopped.md",
        &card_file("demo", "x-stopped"),
    )]);
    twice_refused(&rig);
    finishes_the_filing_of(&rig, "x-stopped-2");
}

#[test]
fn a_card_or_child_whose_file_does_not_name_it_is_refused() {
    let rig = Rig::new();
    // `cm card create` refuses another card's name itself, before the API is asked.
    for (file, child, create) in [
        (
            card_file("demo", "z"),
            "name_mismatch",
            "its header names cmrn:demo:card/z",
        ),
        (
            card_file("demo", "y").replace("name = \"cmrn:demo:card/y\"\n", ""),
            "header_fields",
            "header_fields",
        ),
    ] {
        commit(&rig.work, &[("cards/demo/y.md", &file)], "y again");
        for (out, why) in [
            (rig.child("y", "disputes", &[]), child),
            (
                rig.create_file("cards/demo/y.md", "lane-a", &["--new-line"]),
                create,
            ),
        ] {
            let (_, stderr) = text(&out);
            assert!(!out.status.success());
            assert!(stderr.contains(why), "{stderr}");
        }
    }
}
