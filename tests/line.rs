//! A card line refused twice stops: `cm card create` and `cm child` count the refusals of the
//! line a new card belongs to, across epochs, and at two register nothing and file one stop
//! card on `owner`. Runs against a stand-in that keeps each epoch's events and cards, with
//! real card files in a scratch repository.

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
}

#[derive(Default)]
struct Epoch {
    events: Vec<Value>,
    cards: BTreeMap<String, Card>,
}

#[derive(Default)]
struct World {
    epochs: BTreeMap<String, Epoch>,
    clock: u64,
    /// Holds the clock: the next events share one second.
    held: bool,
    /// The commit the files of cards created here are registered at.
    pin: String,
    /// The checkout the card files are read from, for their hashes.
    work: PathBuf,
    /// Epochs whose reads the API refuses as closed.
    closed: Vec<String>,
    /// Whether the API takes no `cm card create` for now.
    down: bool,
}

impl World {
    fn epoch(&mut self, name: &str) -> &mut Epoch {
        self.epochs.entry(name.to_owned()).or_default()
    }

    fn tick(&mut self) -> u64 {
        if !self.held {
            self.clock += 60;
        }
        self.clock
    }

    /// Logs `event` on `card` and keeps it in the card's history, with the same sequence.
    fn history(&mut self, epoch: &str, card: &str, actor: &str, event: Value) {
        self.log(epoch, actor, event, Value::Null, &[]);
        let row = self.epoch(epoch).events.last().unwrap().clone();
        self.epoch(epoch)
            .cards
            .get_mut(&card.to_ascii_lowercase())
            .unwrap()
            .history
            .push(row);
    }

    fn log(&mut self, epoch: &str, actor: &str, event: Value, receipt: Value, opened: &[&str]) {
        let at = self.tick();
        let epoch = self.epoch(epoch);
        let seq = epoch.events.len() + 1;
        let mut row = json!({"seq": seq, "at": at, "actor": actor, "verb": event["verb"],
            "event": event, "opened": opened});
        if !receipt.is_null() {
            row["receipt"] = receipt;
        }
        epoch.events.push(row);
    }

    fn card(&mut self, epoch: &str, card: Card) {
        self.epoch(epoch)
            .cards
            .insert(card.id.to_ascii_lowercase(), card);
    }

    /// A work card created on `lane`, written under `parent` if given.
    fn create(&mut self, epoch: &str, id: &str, lane: &str, parent: Option<&str>) {
        let pin = self.pin.clone();
        self.create_at(epoch, id, lane, parent, &pin);
    }

    /// As `create`, its file registered at `pin`.
    fn create_at(&mut self, epoch: &str, id: &str, lane: &str, parent: Option<&str>, pin: &str) {
        let file = self.pin_of(epoch, id, pin, &format!("cards/{epoch}/{id}.md"));
        self.create_pinned(epoch, id, lane, parent, file);
    }

    /// As `create`, its file registered from `path` at the current commit.
    fn create_from(&mut self, epoch: &str, id: &str, lane: &str, path: &str) {
        let pin = self.pin.clone();
        let file = self.pin_of(epoch, id, &pin, path);
        self.create_pinned(epoch, id, lane, None, file);
    }

    /// A card's pin: `path` at `commit`, with the sha256 of the bytes there. A fixture that
    /// pins a file the commit lacks is a mistake, and fails the test.
    fn pin_of(&self, epoch: &str, id: &str, commit: &str, path: &str) -> Value {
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
        Self::pin(epoch, id, commit, &shown.stdout)
    }

    /// A pin of `bytes` at `commit`.
    fn pin(epoch: &str, id: &str, commit: &str, bytes: &[u8]) -> Value {
        json!({"reference": format!("cmrn:{epoch}:card/{id}@{commit}"), "hash": sha256(bytes)})
    }

    /// Re-pins `card` to `path` at `commit`.
    fn repin(&mut self, epoch: &str, card: &str, commit: &str, path: &str) {
        let file = self.pin_of(epoch, card, commit, path);
        self.epoch(epoch)
            .cards
            .get_mut(&card.to_ascii_lowercase())
            .unwrap()
            .file = file;
    }

    fn create_pinned(
        &mut self,
        epoch: &str,
        id: &str,
        lane: &str,
        parent: Option<&str>,
        file: Value,
    ) {
        let mut event = json!({"verb": "create", "lane": lane, "file": file});
        if let Some(parent) = parent {
            event["parent"] = json!({"card": parent, "generation": 1, "front": true});
        }
        self.log(
            epoch,
            "planner",
            event,
            json!({"kind": "created", "card": id}),
            &[],
        );
        self.card(
            epoch,
            Card {
                id: id.to_owned(),
                lane: lane.to_owned(),
                state: "planned",
                why: None,
                subject: None,
                claim: None,
                history: Vec::new(),
                file,
            },
        );
    }

    /// A gate's verdict on `gate`, opening `opened` bug cards on `subject` with `why`.
    fn verdict(
        &mut self,
        epoch: &str,
        gate: &str,
        verdict: &str,
        text: &str,
        opened: Option<(&str, &'static str)>,
    ) {
        let event = json!({"verb": "verdict", "card": gate, "generation": 1, "verdict": verdict,
            "findings": [{"row": "new", "text": text}]});
        let receipt = json!({"kind": "judged", "card": gate, "verdict": verdict});
        let bugs: Vec<&str> = opened.iter().map(|(bug, _)| *bug).collect();
        self.log(epoch, "gate", event, receipt, &bugs);
        if let Some((bug, why)) = opened {
            let subject = bug.rsplit_once("~bug~").unwrap().0.to_owned();
            self.card(
                epoch,
                Card {
                    id: bug.to_owned(),
                    lane: "triage".to_owned(),
                    state: "planned",
                    why: Some(why),
                    subject: Some(subject),
                    claim: None,
                    history: Vec::new(),
                    file: Value::Null,
                },
            );
        }
    }

    /// A preflight's `fix` on `card`, with a `fizzle:` line.
    fn refuse(&mut self, epoch: &str, card: &str, n: u32) {
        let gate = format!("{card}~pre~{n}");
        let text = format!("who: someone\nfizzle: {card} cannot work as written");
        let bug = format!("{card}~bug~{n}");
        self.verdict(epoch, &gate, "fix", &text, Some((&bug, "refusal")));
    }

    fn state(&mut self, epoch: &str, card: &str, state: &'static str) {
        let event =
            json!({"verb": "force", "card": card, "reason": "set", "form": {"kind": "ship"}});
        self.history(epoch, card, "t", event);
        self.epoch(epoch)
            .cards
            .get_mut(&card.to_ascii_lowercase())
            .unwrap()
            .state = state;
    }

    fn cancel(&mut self, epoch: &str, card: &str, reason: &str) {
        self.log(
            epoch,
            "planner",
            json!({"verb": "cancel", "card": card, "dependents": "keep", "reason": reason}),
            json!({"kind": "cancelled", "cards": [card]}),
            &[],
        );
        self.epoch(epoch)
            .cards
            .get_mut(&card.to_ascii_lowercase())
            .unwrap()
            .state = "cancelled";
    }

    /// The owner ships the stop card with a summary, as `cm answer ship` keeps it: a note.
    fn answer(&mut self, epoch: &str, card: &str, note: &str) {
        let event = json!({"verb": "note", "card": card, "generation": 1, "note": note});
        self.history(epoch, card, "owner", event);
        self.epoch(epoch)
            .cards
            .get_mut(&card.to_ascii_lowercase())
            .unwrap()
            .state = "shipped";
    }

    fn card_note(&mut self, epoch: &str, card: &str) {
        self.history(
            epoch,
            card,
            "planner",
            json!({"verb": "card_note", "card": card, "note": "follow up"}),
        );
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

    fn answer_to(&mut self, req: &Request) -> (u16, String) {
        let path = req.path.split('?').next().unwrap().to_owned();
        let parts: Vec<&str> = path.trim_start_matches("/v1/epochs/").split('/').collect();
        let unknown = || (404, problem("no_such_epoch", "no such epoch"));
        let name = parts[0].to_ascii_lowercase();
        if self.closed.contains(&name) {
            return (409, problem("epoch_closed", "the epoch is closed"));
        }
        if !self.epochs.contains_key(&name) {
            return unknown();
        }
        match (req.method.as_str(), &parts[1..]) {
            ("GET", ["events"]) => {
                let entries = self.epochs[&name].events.clone();
                (
                    200,
                    json!({"lineage": "l-1", "page": "all", "entries": entries}).to_string(),
                )
            }
            ("GET", ["board"]) => {
                let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
                board["cards"] = self.epochs[&name]
                    .cards
                    .values()
                    .filter(|c| !matches!(c.state, "shipped" | "cancelled"))
                    .map(Self::line)
                    .collect();
                (200, board.to_string())
            }
            ("GET", ["cards", card]) => {
                match self.epochs[&name].cards.get(&card.to_ascii_lowercase()) {
                    Some(card) => (200, Self::view(card).to_string()),
                    None => (404, problem("unknown_card", "no such card")),
                }
            }
            ("PUT", ["cards", card]) => {
                let lane = req.json()["lane"].as_str().unwrap().to_owned();
                let body = &req.json()["file"];
                if let Some(refused) = misnamed(&name, card, body) {
                    return refused;
                }
                if self.down {
                    return (503, json!({"error": "unavailable"}).to_string());
                }
                let pin = body["commit"].as_str().unwrap();
                let file = json!({"reference": format!("cmrn:{name}:card/{card}@{pin}"),
                    "hash": body["hash"]});
                self.create_pinned(&name, card, &lane, None, file);
                let created = json!({"repeated": false, "receipt": {"kind": "created", "card": card}, "opened": []});
                (200, created.to_string())
            }
            ("PUT", ["claims", _, "children", card]) => {
                let lane = req.json()["lane"].as_str().unwrap().to_owned();
                let body = &req.json()["file"];
                if let Some(refused) = misnamed(&name, card, body) {
                    return refused;
                }
                let pin = body["commit"].as_str().unwrap();
                let file = json!({"reference": format!("cmrn:{name}:card/{card}@{pin}"),
                    "hash": body["hash"]});
                self.create_pinned(&name, card, &lane, Some("x-2~bug~1"), file);
                let created = json!({"repeated": false, "receipt": {"kind": "created", "card": card}, "opened": []});
                (200, created.to_string())
            }
            _ => (404, problem("unknown_route", &path)),
        }
    }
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

impl Rig {
    /// Card files `x`, `x-2`, `x-3`, `x-4`, `y`, `y-2`, `z` and `z-2` in `cards/demo/`, on origin's
    /// main, and read and plan tokens for `demo`. Cards the stand-in creates are registered
    /// at that commit.
    fn new() -> Self {
        Self::with_files(&[])
    }

    /// As `new`, with `more` files on main too.
    fn with_files(more: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut files: Vec<(String, String)> = ["x", "x-2", "x-3", "x-4", "y", "y-2", "z", "z-2"]
            .iter()
            .map(|id| (format!("cards/demo/{id}.md"), card_file("demo", id)))
            .collect();
        files.extend(more.iter().map(|(p, t)| ((*p).to_owned(), (*t).to_owned())));
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let work = repository(dir.path(), &files);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "read", None);
        token(&tokens, "demo", "plan", None);
        let world = Arc::new(Mutex::new(World {
            pin: sh(&work, &["rev-parse", "HEAD"]),
            work: work.clone(),
            ..World::default()
        }));
        world.lock().unwrap().epoch("demo");
        let shared = world.clone();
        let api = StandIn::start(move |req, _| shared.lock().unwrap().answer_to(req));
        std::fs::create_dir_all(dir.path().join("state/cm")).unwrap();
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

    fn run(&self, tokens: &Path, args: &[&str]) -> Output {
        cm_command()
            .env("CM_API", &self.api.url)
            .env("CM_TOKEN_DIR", tokens)
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .args(args)
            .output()
            .unwrap()
    }

    /// `cm card create` of `cards/<epoch>/<id>.md` on `lane-a`, written now if new.
    fn create_in(&self, epoch: &str, id: &str, tokens: &Path) -> Output {
        self.create_file(epoch, &format!("cards/{epoch}/{id}.md"), tokens)
    }

    /// `cm card create` of `path` in the checkout on `lane-a`, written now if new.
    fn create_file(&self, epoch: &str, path: &str, tokens: &Path) -> Output {
        let file = self.work.join(path);
        if !file.exists() {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let id = file.file_stem().unwrap().to_str().unwrap();
            std::fs::write(&file, card_file(epoch, id)).unwrap();
        }
        let args = [
            "--epoch",
            epoch,
            "card",
            "create",
            "--lane",
            "lane-a",
            "--file",
            file.to_str().unwrap(),
        ];
        self.run(tokens, &args)
    }

    fn create(&self, id: &str) -> Output {
        self.create_in("demo", id, &self.tokens)
    }

    /// The cards the stand-in was asked to create, as `<epoch>/<card> on <lane>`.
    fn created(&self) -> Vec<String> {
        self.api
            .writes()
            .iter()
            .map(|r| {
                let parts: Vec<&str> = r.path.split('/').collect();
                format!(
                    "{}/{} on {}",
                    parts[3],
                    parts.last().unwrap(),
                    r.json()["lane"].as_str().unwrap()
                )
            })
            .collect()
    }

    /// The text of the stop card the stand-in was asked to create.
    fn stop_text(&self) -> String {
        let write = self.api.writes();
        let stop = write.iter().find(|r| r.path.contains("-stopped")).unwrap();
        stop.json()["file"]["text"].as_str().unwrap().to_owned()
    }

    /// A priced run of `card` in this machine's records.
    fn spent(&self, card: &str, cost: f64) {
        let record = json!({"epoch": "demo", "card": card, "lane": "build", "launch": "l-1",
            "ended_at": 1, "cost_usd": cost,
            "usage": {"input_tokens": 5, "cached_input_tokens": 1, "output_tokens": 100}});
        std::fs::write(
            self.dir.path().join("state/cm/spend.jsonl"),
            format!("{record}\n"),
        )
        .unwrap();
    }
}

/// `X` refused by preflight, and `X-2` too.
fn twice_refused(rig: &Rig) {
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.cancel("demo", "x", "rewritten as x-2");
        w.create("demo", "x-2", "lane-a", None);
        w.refuse("demo", "x-2", 1);
    });
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn refused(out: &Output) -> String {
    let (stdout, stderr) = text(out);
    assert!(!out.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("This line has been refused twice."),
        "{stderr}"
    );
    stderr
}

/// The refusal ends with the command that records an answer on the stop card `card` of `epoch`.
fn says_how_to_answer(stderr: &str, epoch: &str, card: &str) {
    let how = format!(
        "If the owner has already answered, the operator records it with: cm --epoch {epoch} answer --card {card} ship --commit <commit that holds the answer> --summary \"<the answer>\". Then register this version again."
    );
    assert!(stderr.trim_end().ends_with(&how), "{stderr}");
}

#[test]
fn a_line_refused_once_registers_its_next_version() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
    });
    let out = rig.create("x-2");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/x-2 on lane-a"]);
}

#[test]
fn a_line_refused_twice_registers_nothing_and_files_one_owner_card() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.spent("x~pre~1", 0.5);
    let before = rig.origin_main();
    let out = rig.create("x-3");
    let stderr = refused(&out);
    assert!(
        stderr.contains("nobody writes another version until the owner answers x-stopped"),
        "{stderr}"
    );
    says_how_to_answer(&stderr, "demo", "x-stopped");
    // No create for x-3; one stop card on owner.
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
    let stop = rig.stop_text();
    assert!(stop.starts_with("+++\nname = \"cmrn:demo:card/x-stopped\"\ntitle = \"The card line x stopped after 2 refusals: what next?\"\nclasses = [\"owner-question\"]\nrepo = \"o/r\"\nrelies_on = []\n+++\n"), "{stop}");
    let rows: Vec<&str> = stop.lines().filter(|l| l.starts_with("- ")).collect();
    assert_eq!(rows.len(), 2, "{stop}");
    assert!(
        rows[0].starts_with("- x (epoch demo): registered 1970-01-01 00:01 UTC by planner"),
        "{stop}"
    );
    assert!(
        rows[0].contains("preflight x~pre~1 refused it: fizzle: x cannot work as written"),
        "{stop}"
    );
    assert!(rows[0].contains("cancelled: rewritten as x-2"), "{stop}");
    assert!(rows[0].ends_with("$0.50 over 1 run"), "{stop}");
    assert!(
        rows[1].contains("preflight x-2~pre~1 refused it: fizzle: x-2 cannot work as written"),
        "{stop}"
    );
    assert!(rows[1].ends_with("planned; unpriced"), "{stop}");
    assert!(
        stop.contains("Its newest version's bug card x-2~bug~1 is open.\n"),
        "{stop}"
    );
    assert!(stop.contains("## Outcome\n\nThe owner says what happens to the line: drop it, or what the next version must change."), "{stop}");
    assert!(
        stop.contains("## Acceptance\n\nAn answer from the owner."),
        "{stop}"
    );
    // Origin's main gained the stop card alone: x-3 was never pushed.
    let origin = rig.dir.path().join("origin.git");
    let added = sh(&origin, &["diff", "--name-only", &before, "main"]);
    assert_eq!(added, "cards/demo/x-stopped.md");
    assert_eq!(rig.origin_holds("cards/demo/x-stopped.md").unwrap(), stop);
    // The checkout stayed where it was.
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);

    // A second try while the stop card is planned: refused, nothing filed, its id printed.
    let out = rig.create("x-3");
    let stderr = refused(&out);
    assert!(
        stderr.contains("x-stopped is already waiting: nothing filed"),
        "{stderr}"
    );
    says_how_to_answer(&stderr, "demo", "x-stopped");
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);

    // Once the owner answers it, the next version registers and his answer is printed.
    rig.with(|w| {
        w.answer(
            "demo",
            "x-stopped",
            "drop the second half and try once more",
        );
        w.card_note("demo", "x-stopped");
    });
    let out = rig.create("x-3");
    let (_, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("The owner answered x-stopped, the stop card of this line: drop the second half and try once more"), "{stderr}");
    assert_eq!(
        rig.created(),
        ["demo/x-stopped on owner", "demo/x-3 on lane-a"]
    );
}

#[test]
fn replace_leaves_filing_to_writers_and_prints_the_answer_that_restarts_the_count() {
    let rig = Rig::new();
    twice_refused(&rig);
    let at = rig.origin_main();
    let file = rig.work.join("cards/demo/y.md");
    let why = rig.dir.path().join("why.toml");
    std::fs::write(&why, "move = 'drop'").unwrap();
    let replace = || {
        rig.run(
            &rig.tokens,
            &[
                "--epoch",
                "demo",
                "decide",
                "--card",
                "x-2~bug~1",
                "replace",
                "--file",
                file.to_str().unwrap(),
                "--at",
                &at,
                "--on",
                "lane-a",
                "--why-file",
                why.to_str().unwrap(),
                "--packet-sha256",
                "stale",
            ],
        )
    };
    // Even with the plan token available, replace leaves both the API and main alone.
    let stopped = refused(&replace());
    assert!(stopped.contains("cm escalate"), "{stopped}");
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), at);

    refused(&rig.create("x-3"));
    rig.with(|w| w.answer("demo", "x-stopped", "try again"));
    let (_, err) = text(&replace());
    assert!(
        err.contains("The owner answered x-stopped, the stop card of this line: try again"),
        "{err}"
    );
    assert!(err.contains("but the command takes replace"), "{err}");
}

#[test]
fn a_card_note_on_an_answered_stop_does_not_restart_the_count() {
    let rig = Rig::with_files(&[("cards/demo/x-5.md", &card_file("demo", "x-5"))]);
    twice_refused(&rig);
    refused(&rig.create("x-3"));
    rig.with(|w| {
        w.answer("demo", "x-stopped", "try again");
        for card in ["x-3", "x-4"] {
            w.create("demo", card, "lane-a", None);
            w.refuse("demo", card, 1);
        }
        w.card_note("demo", "x-stopped");
    });
    let stderr = refused(&rig.create("x-5"));
    assert!(stderr.contains("filed x-stopped-2 on owner"), "{stderr}");
    assert_eq!(
        rig.created(),
        ["demo/x-stopped on owner", "demo/x-stopped-2 on owner"]
    );
}

#[test]
fn a_card_note_on_a_shipped_version_does_not_restart_the_count() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        // No ship event in the epoch, so the guard dates shipment from the card's history.
        w.history(
            "demo",
            "x",
            "worker",
            json!({"verb": "submit", "card": "x", "generation": 1, "adopts": [],
                "revision": {"kind": "commit", "commit": "0123"}}),
        );
        w.epoch("demo").cards.get_mut("x").unwrap().state = "shipped";
        for card in ["x-2", "x-3"] {
            w.create("demo", card, "lane-a", None);
            w.refuse("demo", card, 1);
        }
        w.card_note("demo", "x");
    });
    refused(&rig.create("x-4"));
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
}

#[test]
fn a_round_cap_is_a_refusal_named_with_its_verdict_and_bug_cards() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        // Triage hands x on: its bug card's result is replace.
        w.log(
            "demo",
            "triage",
            json!({"verb": "submit", "card": "x~bug~1", "generation": 1, "result": "replace",
                "adopts": [], "revision": {"kind": "commit", "commit": "0123"}}),
            json!({"kind": "submitted", "card": "x~bug~1", "submission": 1}),
            &[],
        );
        // Its result shipped, and x was cancelled with it.
        w.epoch("demo").cards.get_mut("x").unwrap().state = "cancelled";
        w.create("demo", "x-2", "lane-a", None);
        w.verdict(
            "demo",
            "x-2~review~3",
            "fix",
            "fizzle: still wrong",
            Some(("x-2~bug~1", "cap_rounds")),
        );
    });
    let out = rig.create("x-3");
    refused(&out);
    let stop = rig.stop_text();
    let row = stop.lines().find(|l| l.starts_with("- x-2 ")).unwrap();
    assert!(
        row.contains("round cap: verdict x-2~review~3, bug card x-2~bug~1"),
        "{row}"
    );
    assert!(!row.contains("preflight"), "{row}");
    let row = stop.lines().find(|l| l.starts_with("- x ")).unwrap();
    assert!(row.contains("; replaced; "), "{row}");
}

#[test]
fn the_merge_lanes_cap_and_other_caps_are_not_refusals() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.create("demo", "x-2", "lane-a", None);
        w.verdict(
            "demo",
            "x-2~ship~1",
            "fix",
            "conflict",
            Some(("x-2~bug~1", "cap_merge_fixes")),
        );
        w.verdict(
            "demo",
            "x-2~review~1",
            "fix",
            "asks",
            Some(("x-2~bug~2", "cap_asks")),
        );
    });
    let out = rig.create("x-3");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/x-3 on lane-a"]);
}

#[test]
fn asks_stalls_faults_and_releases_are_not_refusals() {
    let rig = Rig::new();
    rig.with(|w| {
        for card in ["x", "x-2"] {
            w.create("demo", card, "lane-a", None);
            let bug = format!("{card}~bug~1");
            w.log("demo", "worker",
                json!({"verb": "ask", "card": card, "generation": 1, "reason": "which way?"}),
                json!({"kind": "asked", "card": card, "bug": bug}), &[&bug]);
            let stall = format!("{card}~bug~2");
            w.log("demo", "runner",
                json!({"verb": "file", "filing": {"kind": "stall", "card": card}, "reason": "sat"}),
                json!({"kind": "filed", "bug": stall}), &[&stall]);
            w.log("demo", "runner",
                json!({"verb": "file", "filing": {"kind": "fault", "lane": "lane-a"}, "reason": "down"}),
                json!({"kind": "filed", "bug": "lane-a~bug~1"}), &["lane-a~bug~1"]);
            w.log("demo", "worker",
                json!({"verb": "release", "card": card, "generation": 1, "reason": "setup"}),
                json!({"kind": "released", "card": card}), &[]);
        }
    });
    let out = rig.create("x-3");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/x-3 on lane-a"]);
}

#[test]
fn a_version_that_shipped_after_the_refusals_starts_the_count_again() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        w.create("demo", "x-3", "lane-a", None);
        w.state("demo", "x-3", "shipped");
    });
    let out = rig.create("x-4");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/x-4 on lane-a"]);
}

#[test]
fn a_card_on_a_persons_lane_is_not_a_version_and_is_not_checked() {
    let rig = Rig::new();
    twice_refused(&rig);
    let file = rig.work.join("cards/demo/x-3.md");
    std::fs::write(&file, card_file("demo", "x-3")).unwrap();
    let args = [
        "--epoch",
        "demo",
        "card",
        "create",
        "--lane",
        "owner",
        "--file",
        file.to_str().unwrap(),
    ];
    let out = rig.run(&rig.tokens, &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/x-3 on owner"]);
}

#[test]
fn a_child_under_a_bug_card_joins_its_subjects_line() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        let bug = w.epoch("demo").cards.get_mut("x-2~bug~1").unwrap();
        bug.state = "working";
        bug.claim = Some("claim-1".to_owned());
    });
    token(&rig.tokens, "demo", "work", Some("triage"));
    let at = rig.origin_main();
    let file = rig.work.join("cards/demo/y.md");
    let args = [
        "--epoch",
        "demo",
        "child",
        "--lane",
        "triage",
        "--claim",
        "claim-1",
        "--on",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
        "--at",
        &at,
        "--front",
    ];
    let out = rig.run(&rig.tokens, &args);
    let stderr = refused(&out);
    assert!(stderr.contains("x-stopped"), "{stderr}");
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
}

/// A child joins its subject's line both ways: once `y` was written under `x~bug~1`, a
/// version `y-2` counts `x`'s refusals and finds the same stop card.
#[test]
fn a_version_of_a_child_counts_the_refusals_of_its_subjects_line() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.create("demo", "y", "lane-a", Some("x~bug~1"));
        w.refuse("demo", "y", 1);
    });
    let out = rig.create("y-2");
    let stderr = refused(&out);
    assert!(
        stderr.contains("until the owner answers x-stopped"),
        "{stderr}"
    );
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
}

#[test]
fn refusals_in_two_epochs_stop_the_line_in_either() {
    let rig = Rig::with_files(&[
        ("cards/one/x.md", &card_file("one", "x")),
        ("cards/two/x-2.md", &card_file("two", "x-2")),
    ]);
    rig.with(|w| {
        w.create("one", "x", "lane-a", None);
        w.refuse("one", "x", 1);
        w.create("two", "x-2", "lane-a", None);
        w.refuse("two", "x-2", 1);
    });
    // Tokens for `one` alone: `two` is read for its folder beside `one`'s.
    let one = rig.dir.path().join("tokens-one");
    token(&one, "one", "read", None);
    token(&one, "one", "plan", None);
    let out = rig.create_in("one", "x-3", &one);
    says_how_to_answer(&refused(&out), "two", "x-stopped");
    // The stop card is filed in the epoch of the newest version.
    assert_eq!(rig.created(), ["two/x-stopped on owner"]);
    let stop = rig.origin_holds("cards/two/x-stopped.md").unwrap();
    assert!(
        stop.starts_with("+++\nname = \"cmrn:two:card/x-stopped\"\n"),
        "{stop}"
    );
    // Waiting, it is answered in its own epoch, not the command's.
    let stderr = refused(&rig.create_in("one", "x-3", &one));
    assert!(stderr.contains("x-stopped is already waiting"), "{stderr}");
    says_how_to_answer(&stderr, "two", "x-stopped");
    // Tokens for `two`, and a read token in `one`'s folder: `one` is read for its token
    // alone, since no folder of it is left beside `two`'s.
    std::fs::remove_dir_all(rig.work.join("cards/one")).unwrap();
    let two = rig.dir.path().join("tokens-two");
    token(&two, "two", "read", None);
    std::fs::create_dir_all(two.join("one")).unwrap();
    std::fs::copy(two.join("two/read.jwt"), two.join("one/read.jwt")).unwrap();
    let out = rig.create_in("two", "x-3", &two);
    let stderr = refused(&out);
    assert!(stderr.contains("x-stopped is already waiting"), "{stderr}");
    assert_eq!(rig.created(), ["two/x-stopped on owner"]);
}

#[test]
fn without_a_plan_token_the_version_is_refused_and_the_stop_cards_text_printed() {
    let rig = Rig::new();
    twice_refused(&rig);
    std::fs::remove_file(rig.tokens.join("demo/plan.jwt")).unwrap();
    let before = rig.origin_main();
    let out = rig.create("x-3");
    let stderr = refused(&out);
    assert!(stderr.contains("could not file x-stopped: "), "{stderr}");
    assert!(stderr.contains("plan.jwt"), "{stderr}");
    assert!(
        stderr.contains("+++\nname = \"cmrn:demo:card/x-stopped\"\ntitle = \"The card line x stopped after 2 refusals: what next?\""),
        "{stderr}"
    );
    assert!(stderr.contains("- x-2 (epoch demo)"), "{stderr}");
    assert!(rig.api.writes().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn an_epoch_that_cannot_be_read_stops_the_registration_and_is_named() {
    let rig = Rig::new();
    // A folder beside the epoch's that the API knows no epoch by is not one.
    std::fs::create_dir_all(rig.work.join("cards/ghost")).unwrap();
    let out = rig.create("z-2");
    assert!(out.status.success(), "{:?}", text(&out));
    // An epoch with a read token that the API refuses to read stops it.
    rig.with(|w| w.closed.push("shut".to_owned()));
    std::fs::create_dir_all(rig.tokens.join("shut")).unwrap();
    std::fs::copy(
        rig.tokens.join("demo/read.jwt"),
        rig.tokens.join("shut/read.jwt"),
    )
    .unwrap();
    let out = rig.create("y-2");
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("epoch shut can't be read"), "{stderr}");
    assert_eq!(rig.created(), ["demo/z-2 on lane-a"]);
}

#[test]
fn an_epoch_whose_events_were_pruned_stops_the_registration_and_is_named() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        let at = w.tick();
        let events = &mut w.epoch("demo").events;
        let seq = events.len() + 1;
        events.insert(
            0,
            json!({"seq": seq, "at": at, "actor": "admin", "verb": "prune"}),
        );
    });
    let out = rig.create("x-3");
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(
        stderr.contains(
            "epoch demo can't be read, so this card line's refusals can't be counted: its events were pruned"
        ),
        "{stderr}"
    );
    assert!(rig.api.writes().is_empty());
}

#[test]
fn a_card_file_in_a_folder_that_names_no_epoch_registers_reading_the_folders_beside_it() {
    let rig = Rig::new();
    let file = rig.work.join("cards/topic.md");
    std::fs::write(&file, card_file("demo", "topic")).unwrap();
    std::fs::create_dir_all(rig.work.join("notes")).unwrap();
    let args = [
        "--epoch",
        "demo",
        "card",
        "create",
        "--lane",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
    ];
    let out = rig.run(&rig.tokens, &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/topic on lane-a"]);
    // `cards` names no epoch, and the folders beside it were asked about all the same.
    let mut read: Vec<String> = rig
        .api
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/events"))
        .map(|r| r.path.clone())
        .collect();
    read.sort();
    assert_eq!(
        read,
        [
            "/v1/epochs/cards/events",
            "/v1/epochs/demo/events",
            "/v1/epochs/notes/events"
        ]
    );
}

/// `x` and `x-2` refused in epoch `old`, their files in `cards/old/`, and a new card file
/// `cards/drafts/<id>.md`, a folder that names no epoch.
fn refused_in_old(id: &str) -> (Rig, PathBuf) {
    let rig = Rig::with_files(&[
        ("cards/old/x.md", &card_file("old", "x")),
        ("cards/old/x-2.md", &card_file("old", "x-2")),
    ]);
    rig.with(|w| {
        w.create("old", "x", "lane-a", None);
        w.refuse("old", "x", 1);
        w.create("old", "x-2", "lane-a", None);
        w.refuse("old", "x-2", 1);
    });
    let file = rig.work.join(format!("cards/drafts/{id}.md"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, card_file("demo", id)).unwrap();
    (rig, file)
}

#[test]
fn a_card_file_in_a_folder_that_names_no_epoch_counts_the_refusals_in_the_folders_beside_it() {
    let (rig, file) = refused_in_old("x-3");
    let args = [
        "--epoch",
        "demo",
        "card",
        "create",
        "--lane",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
    ];
    refused(&rig.run(&rig.tokens, &args));
    assert_eq!(rig.created(), ["old/x-stopped on owner"]);
}

#[test]
fn a_child_in_a_folder_that_names_no_epoch_counts_the_refusals_in_the_folders_beside_it() {
    let (rig, file) = refused_in_old("x-3");
    token(&rig.tokens, "demo", "work", Some("triage"));
    let at = rig.origin_main();
    let args = [
        "--epoch",
        "demo",
        "child",
        "--lane",
        "triage",
        "--claim",
        "claim-1",
        "--on",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
        "--at",
        &at,
    ];
    refused(&rig.run(&rig.tokens, &args));
    assert_eq!(rig.created(), ["old/x-stopped on owner"]);
}

#[test]
fn a_stop_header_at_another_path_than_the_registered_file_answers_nothing() {
    let stop = "+++\nname = \"cmrn:demo:card/x-stopped\"\ntitle = \"The card line x stopped after 2 refusals: what next?\"\nclasses = [\"owner-question\"]\nrepo = \"o/r\"\nrelies_on = []\n+++\n\nbody\n";
    let other = card_file("demo", "x-stopped").replace("title = \"x\"", "title = \"x stopped\"");
    // One commit: the unrelated card's file, and a stop header where a stop card would be.
    let rig = Rig::with_files(&[
        ("cards/x-stopped.md", &other),
        ("cards/demo/x-stopped.md", stop),
    ]);
    twice_refused(&rig);
    rig.with(|w| {
        w.create_from("demo", "x-stopped", "owner", "cards/x-stopped.md");
        w.answer("demo", "x-stopped", "unrelated");
    });
    let out = rig.create("x-3");
    let stderr = refused(&out);
    assert!(!stderr.contains("unrelated"), "{stderr}");
    assert!(
        stderr.contains("until the owner answers x-stopped-2"),
        "{stderr}"
    );
    assert_eq!(rig.created(), ["demo/x-stopped-2 on owner"]);
}

#[test]
fn a_stop_card_whose_file_matches_no_registered_hash_cannot_be_told_and_stops_the_registration() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        // Registered from a file the commit does not hold at any path cm reads.
        let pin = w.pin.clone();
        let file = World::pin("demo", "x-stopped", &pin, b"elsewhere");
        w.create_pinned("demo", "x-stopped", "owner", None, file);
    });
    let out = rig.create("x-3");
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(
        stderr.contains(
            "can't tell whether x-stopped in epoch demo is this line's stop card: no file at"
        ),
        "{stderr}"
    );
    assert!(rig.api.writes().is_empty());
}

/// `x` submitted, `x-2` refused, `x` shipped by `ship`, then `x-3` refused: one refusal
/// since the shipment.
fn shipped_by(ship: impl FnOnce(&mut World)) {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.history(
            "demo",
            "x",
            "worker",
            json!({"verb": "submit", "card": "x", "generation": 1, "adopts": [],
                "revision": {"kind": "commit", "commit": "0123"}}),
        );
        w.create("demo", "x-2", "lane-a", None);
        w.refuse("demo", "x-2", 1);
        ship(w);
        w.epoch("demo").cards.get_mut("x").unwrap().state = "shipped";
        w.create("demo", "x-3", "lane-a", None);
        w.refuse("demo", "x-3", 1);
    });
    let out = rig.create("x-4");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/x-4 on lane-a"]);
}

#[test]
fn a_version_is_dated_shipped_by_its_ship_gates_accept() {
    shipped_by(|w| w.verdict("demo", "x~ship~1", "accept", "merged", None));
}

#[test]
fn a_version_is_dated_shipped_by_a_forced_ship_of_its_ship_gate() {
    shipped_by(|w| {
        w.log(
            "demo",
            "admin",
            json!({"verb": "force", "card": "x~ship~1", "reason": "merged by hand",
                "form": {"kind": "ship"}}),
            Value::Null,
            &[],
        )
    });
}

#[test]
fn the_stop_cards_repo_is_read_from_a_newest_version_registered_from_a_flat_folder() {
    let flat = card_file("demo", "x-2").replace("o/r", "flat/repo");
    let rig = Rig::with_files(&[("cards/x-2.md", &flat)]);
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.create_from("demo", "x-2", "lane-a", "cards/x-2.md");
        w.refuse("demo", "x-2", 1);
    });
    let file = rig.work.join("cards/x-3.md");
    std::fs::write(&file, card_file("demo", "x-3")).unwrap();
    let args = [
        "--epoch",
        "demo",
        "card",
        "create",
        "--lane",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
    ];
    refused(&rig.run(&rig.tokens, &args));
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
    let stop = rig.stop_text();
    assert!(stop.contains("\nrepo = \"flat/repo\"\n"), "{stop}");
    // The stop card's file is beside the newest version's, where a version from the
    // epoch's folder finds it too.
    assert_eq!(rig.origin_holds("cards/x-stopped.md").unwrap(), stop);
    let stderr = refused(&rig.create("x-3"));
    assert!(stderr.contains("x-stopped is already waiting"), "{stderr}");
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
}

#[test]
fn a_flat_card_file_finds_the_line_and_its_stop_card_in_the_epochs_folder_under_it() {
    let rig = Rig::new();
    twice_refused(&rig);
    let flat = || rig.create_file("demo", "cards/x-3.md", &rig.tokens);
    // x-2 is read at cards/demo/x-2.md, and the stop card is filed beside it.
    refused(&flat());
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
    let stop = rig.stop_text();
    assert!(stop.contains("\nrepo = \"o/r\"\n"), "{stop}");
    assert_eq!(rig.origin_holds("cards/demo/x-stopped.md").unwrap(), stop);
    // Waiting, it is found from either layout.
    let stderr = refused(&flat());
    assert!(stderr.contains("x-stopped is already waiting"), "{stderr}");
    let stderr = refused(&rig.create("x-3"));
    assert!(stderr.contains("x-stopped is already waiting"), "{stderr}");
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
    // Answered, the flat file registers and the answer is printed.
    rig.with(|w| w.answer("demo", "x-stopped", "try once more"));
    let out = flat();
    let (_, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("The owner answered x-stopped, the stop card of this line: try once more"),
        "{stderr}"
    );
    assert_eq!(
        rig.created(),
        ["demo/x-stopped on owner", "demo/x-3 on lane-a"]
    );
}

#[test]
fn a_flat_child_finds_the_line_in_the_epochs_folder_under_it() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        let bug = w.epoch("demo").cards.get_mut("x-2~bug~1").unwrap();
        bug.state = "working";
        bug.claim = Some("claim-1".to_owned());
    });
    token(&rig.tokens, "demo", "work", Some("triage"));
    let file = rig.work.join("cards/y.md");
    std::fs::write(&file, card_file("demo", "y")).unwrap();
    let at = rig.origin_main();
    let args = [
        "--epoch",
        "demo",
        "child",
        "--lane",
        "triage",
        "--claim",
        "claim-1",
        "--on",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
        "--at",
        &at,
        "--front",
    ];
    refused(&rig.run(&rig.tokens, &args));
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
    let stop = rig.stop_text();
    assert!(stop.contains("\nrepo = \"o/r\"\n"), "{stop}");
    assert_eq!(rig.origin_holds("cards/demo/x-stopped.md").unwrap(), stop);
}

#[test]
fn the_stop_cards_repo_is_the_newest_versions_at_its_current_pin() {
    let rig = Rig::with_files(&[(
        "cards/demo/x-2.md",
        &card_file("demo", "x-2").replace("o/r", "start/repo"),
    )]);
    twice_refused(&rig);
    let current = commit(
        &rig.work,
        &[(
            "cards/demo/x-2.md",
            &card_file("demo", "x-2").replace("o/r", "current/repo"),
        )],
        "x-2 again",
    );
    rig.with(|w| w.repin("demo", "x-2", &current, "cards/demo/x-2.md"));
    refused(&rig.create("x-3"));
    let stop = rig.stop_text();
    assert!(stop.contains("\nrepo = \"current/repo\"\n"), "{stop}");
}

/// `cm child --claim claim-1` under triage's claim, writing `y` on `on`.
fn bare_child(rig: &Rig, tokens: &Path, on: &str) -> Output {
    let at = rig.origin_main();
    let file = rig.work.join("cards/demo/y.md");
    let args = [
        "--epoch",
        "demo",
        "child",
        "--lane",
        "triage",
        "--claim",
        "claim-1",
        "--on",
        on,
        "--file",
        file.to_str().unwrap(),
        "--at",
        &at,
    ];
    rig.run(tokens, &args)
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
        let mut args = vec!["--epoch", "demo", "child", "--lane", "triage"];
        args.extend(["--claim", "claim-1", "--on", "lane-a", "--card", "x-9"]);
        args.extend(["--file", file.to_str().unwrap()]);
        rig.run(&rig.tokens, &args)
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
    refused(&child("cards/demo/x-9.md", &own));
    assert_eq!(rig.created(), ["demo/x-stopped on owner"]);
    assert!(rig.origin_holds("cards/demo/x-stopped.md").is_some());
    assert_eq!(rig.origin_holds("cards/demo/x-9.md"), None);
}

#[test]
fn a_working_bug_card_whose_claim_id_is_not_given_refuses_a_bare_child() {
    let rig = Rig::new();
    twice_refused(&rig);
    rig.with(|w| {
        let bug = w.epoch("demo").cards.get_mut("x-2~bug~1").unwrap();
        bug.state = "working";
        bug.claim = None;
    });
    token(&rig.tokens, "demo", "work", Some("triage"));
    let out = bare_child(&rig, &rig.tokens, "lane-a");
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(
        stderr.contains("gives no claim id for the working bug card x-2~bug~1 on triage"),
        "{stderr}"
    );
    assert!(rig.api.writes().is_empty());
}

#[test]
fn a_bare_child_on_a_persons_lane_reads_nothing_for_its_line() {
    let rig = Rig::new();
    twice_refused(&rig);
    // A work token alone: no read token to find the claim's card with.
    let tokens = rig.dir.path().join("tokens-work");
    token(&tokens, "demo", "work", Some("triage"));
    let out = bare_child(&rig, &tokens, "owner");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/y on owner"]);
}

#[test]
fn an_owner_card_named_like_the_stop_card_that_is_not_one_neither_stops_nor_answers() {
    let other = card_file("demo", "x-stopped").replace("title = \"x\"", "title = \"x stopped\"");
    let rig = Rig::with_files(&[("cards/demo/x-stopped.md", &other)]);
    twice_refused(&rig);
    rig.with(|w| w.create("demo", "x-stopped", "owner", None));
    let out = rig.create("x-3");
    let stderr = refused(&out);
    assert!(
        stderr.contains("until the owner answers x-stopped-2"),
        "{stderr}"
    );
    assert_eq!(rig.created(), ["demo/x-stopped-2 on owner"]);
    let stop = rig.stop_text();
    assert!(
        stop.starts_with("+++\nname = \"cmrn:demo:card/x-stopped-2\"\n"),
        "{stop}"
    );
    // Shipping the other card answers nothing: x-stopped-2 still waits.
    rig.with(|w| w.answer("demo", "x-stopped", "unrelated"));
    let out = rig.create("x-3");
    let stderr = refused(&out);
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
        rig.with(|w| w.create("demo", id, "owner", None));
        let before = rig.origin_main();
        let stderr = refused(&rig.create("x-3"));
        assert!(
            stderr.contains(&format!("{id} is already waiting: nothing filed")),
            "{stderr}"
        );
        says_how_to_answer(&stderr, "demo", id);
        assert!(rig.api.writes().is_empty());
        assert_eq!(rig.origin_main(), before);
        // Answered, it lets the next version register.
        rig.with(|w| w.answer("demo", id, "try once more"));
        let out = rig.create("x-3");
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(rig.created(), ["demo/x-3 on lane-a"]);
    }
}

#[test]
fn a_card_named_like_the_stop_card_on_another_lane_is_not_one() {
    for lane in ["lane-a", "mac"] {
        let rig = Rig::with_files(&[("cards/demo/x-stopped.md", &own_title("x-stopped"))]);
        twice_refused(&rig);
        rig.with(|w| w.create("demo", "x-stopped", lane, None));
        let stderr = refused(&rig.create("x-3"));
        assert!(stderr.contains("filed x-stopped-2 on owner"), "{stderr}");
        says_how_to_answer(&stderr, "demo", "x-stopped-2");
        assert_eq!(rig.created(), ["demo/x-stopped-2 on owner"]);
    }
}

/// `x-3` refused while the API takes no card: `id`'s file is on main, unregistered. The same
/// command again registers that file and pushes nothing.
fn finishes_the_filing_of(rig: &Rig, id: &str) {
    rig.with(|w| w.down = true);
    let stderr = refused(&rig.create("x-3"));
    assert!(
        stderr.contains(&format!("could not file {id}: ")),
        "{stderr}"
    );
    let pushed = rig.origin_main();
    let held = rig.origin_holds(&format!("cards/demo/{id}.md")).unwrap();
    let name = format!("+++\nname = \"cmrn:demo:card/{id}\"\n");
    assert!(held.starts_with(&name), "{held}");
    assert!(stderr.contains(&held), "{stderr}");

    rig.with(|w| w.down = false);
    let stderr = refused(&rig.create("x-3"));
    assert!(
        stderr.contains(&format!("filed {id} on owner in epoch demo")),
        "{stderr}"
    );
    assert_eq!(rig.origin_main(), pushed);
    let writes = rig.api.writes();
    assert_eq!(writes.len(), 2);
    let file = &writes[1].json()["file"];
    assert_eq!(file["text"], held.as_str());
    assert_eq!(file["commit"], pushed.as_str());
}

#[test]
fn a_stop_card_pushed_but_not_registered_is_registered_by_the_next_run() {
    let rig = Rig::new();
    twice_refused(&rig);
    finishes_the_filing_of(&rig, "x-stopped");
}

#[test]
fn a_stop_card_pushed_under_a_later_id_is_registered_by_the_next_run() {
    // Another card's file is at x-stopped: the filing is x-stopped-2's, both times.
    let rig = Rig::with_files(&[("cards/demo/x-stopped.md", &card_file("demo", "x-stopped"))]);
    twice_refused(&rig);
    finishes_the_filing_of(&rig, "x-stopped-2");
}

#[test]
fn a_card_or_child_whose_file_does_not_name_it_is_refused() {
    let rig = Rig::new();
    token(&rig.tokens, "demo", "work", Some("triage"));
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
            (bare_child(&rig, &rig.tokens, "owner"), child),
            (rig.create("y"), create),
        ] {
            let (_, stderr) = text(&out);
            assert!(!out.status.success());
            assert!(stderr.contains(why), "{stderr}");
        }
    }
}

#[test]
fn events_in_one_second_count_in_their_epochs_order() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.create("demo", "x-2", "lane-a", None);
        // x-2 ships, and in the same second x-3's preflight refuses x-3.
        w.held = true;
        w.state("demo", "x-2", "shipped");
        w.create("demo", "x-3", "lane-a", None);
        w.refuse("demo", "x-3", 1);
        w.held = false;
        w.create("demo", "x-4", "lane-a", None);
        w.refuse("demo", "x-4", 1);
    });
    refused(&rig.create("x-5"));
    let stop = rig.stop_text();
    assert!(stop.contains("preflight x-3~pre~1 refused it"), "{stop}");
}

#[test]
fn a_forced_ship_of_a_preflight_with_a_fix_verdict_is_a_refusal() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.create("demo", "x-2", "lane-a", None);
        w.log(
            "demo",
            "admin",
            json!({"verb": "force", "card": "x-2~pre~1", "reason": "fizzle: the gate hung",
                "form": {"kind": "ship", "verdict": "fix"}}),
            Value::Null,
            &[],
        );
    });
    refused(&rig.create("x-3"));
    let stop = rig.stop_text();
    assert!(
        stop.contains("preflight x-2~pre~1 refused it: forced: fizzle: the gate hung"),
        "{stop}"
    );
}

#[test]
fn the_stop_cards_repo_is_the_newest_versions_as_registered() {
    let rig = Rig::new();
    twice_refused(&rig);
    // The checkout's own copy of x-2 says otherwise, and x's is gone: neither is read.
    let other = card_file("demo", "x-2").replace("o/r", "elsewhere/repo");
    std::fs::write(rig.work.join("cards/demo/x-2.md"), &other).unwrap();
    std::fs::remove_file(rig.work.join("cards/demo/x.md")).unwrap();
    std::fs::write(rig.work.join("cards/demo/x-3.md"), &other).unwrap();
    sh(&rig.work, &["checkout", "-q", "--detach"]);
    refused(&rig.create("x-3"));
    let stop = rig.stop_text();
    assert!(stop.contains("\nrepo = \"o/r\"\n"), "{stop}");
}

#[test]
fn a_version_moved_off_a_persons_lane_counts() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
        w.create("demo", "x-2", "owner", None);
        w.epoch("demo").cards.get_mut("x-2").unwrap().lane = "lane-a".to_owned();
        w.refuse("demo", "x-2", 1);
    });
    refused(&rig.create("x-3"));
}

#[test]
fn children_of_a_lanes_fault_bug_are_not_one_line() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "y", "lane-a", Some("lane-a~bug~1"));
        w.refuse("demo", "y", 1);
        w.create("demo", "z", "lane-a", Some("lane-a~bug~1"));
        w.refuse("demo", "z", 1);
    });
    let out = rig.create("z-2");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created(), ["demo/z-2 on lane-a"]);
}

#[test]
fn unreadable_run_records_block_no_registration_and_leave_the_stop_card_unpriced() {
    let rig = Rig::new();
    rig.with(|w| {
        w.create("demo", "x", "lane-a", None);
        w.refuse("demo", "x", 1);
    });
    std::fs::write(
        rig.dir.path().join("state/cm/spend.jsonl"),
        "{\"epoch\": \"demo\"\n",
    )
    .unwrap();
    let out = rig.create("x-2");
    assert!(out.status.success(), "{:?}", text(&out));
    rig.with(|w| w.refuse("demo", "x-2", 1));
    refused(&rig.create("x-3"));
    let stop = rig.stop_text();
    let row = stop.lines().find(|l| l.starts_with("- x-2 ")).unwrap();
    assert!(row.contains("; unpriced ("), "{row}");
}
