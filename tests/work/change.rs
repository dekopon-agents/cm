//! What reviewers and returning builders read after the packet.

use super::*;

const PACKET: &str = "Do the work.\n";
const JUDGED: &str = r#"cat > "$SEEN"
echo '{"type":"item.completed","item":{"id":"one","type":"command_execution","exit_code":0}}'
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json"#;

struct Pull {
    dir: tempfile::TempDir,
    work: PathBuf,
    tokens: PathBuf,
    main: String,
    head: String,
}

impl Pull {
    /// A branch that writes `files`, cut before main's newest commit.
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "review", FILES);
        let head = branch(&work, &base, files);
        let main = commit(&work, &[("later.txt", "main moved\n")], "later");
        Self {
            dir,
            work,
            tokens,
            main,
            head,
        }
    }

    fn claim(&self, kind: &str) -> Value {
        judging(reply(kind, "claim-1", &self.main, FAR), &self.head)
    }

    fn returning(&self) -> Value {
        let mut claim = reply("work", "claim-2", &self.main, FAR);
        claim["generation"] = json!(2);
        claim["hash"] = json!(sha256(PACKET));
        claim
    }

    fn build(&self, claim: Value, forge_script: &str) -> (String, String) {
        token(&self.tokens, "demo", "work", Some("build"));
        let bin = forge(self.dir.path(), forge_script);
        let api = api(claim, |_, _| None);
        let out = run(
            (&api.url, &self.tokens),
            &self.work,
            "build",
            &[],
            r#"cat > .cm/seen; printf '{"ask":"decision"}' > .cm/result.json"#,
            &[],
            Some(&bin),
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let read = |file| std::fs::read_to_string(self.work.join(file)).unwrap();
        let seen = read(".cm/seen");
        assert_eq!(read(".cm/packet.md"), PACKET);
        let added = seen.strip_prefix(PACKET).unwrap();
        let rows = self.attempts();
        let row = rows.last().unwrap();
        assert_eq!(row["packet_sha256"], sha256(PACKET));
        assert_eq!(row["added_bytes"], added.len());
        (seen, text(&out).1)
    }

    /// Runs `script` as the claim's worker. What it wrote to `$SEEN`, and cm's output.
    fn run(&self, claim: Value, script: &str) -> (String, Output) {
        let judging = !claim["judges"].is_null();
        let api = api(claim, |req, _| {
            req.path
                .ends_with("/result")
                .then(|| (200, receipt("judged")))
        });
        let seen = self.dir.path().join("seen");
        let env = [("SEEN", seen.to_str().unwrap())];
        let to = (api.url.as_str(), self.tokens.as_path());
        let out = run(to, &self.work, "review", &[], script, &env, None);
        if judging && out.status.success() {
            let writes = api.writes();
            let results: Vec<_> = writes
                .iter()
                .filter(|req| req.path.ends_with("/result"))
                .map(|req| req.json()["verdict"].clone())
                .collect();
            assert_eq!(results, ["accept"], "{:?}", text(&out));
            let run = writes
                .iter()
                .find(|r| r.path.ends_with("/runs"))
                .unwrap()
                .json();
            assert_eq!(run["shape"], records(&self.tokens).last().unwrap()["shape"]);
        }
        (std::fs::read_to_string(seen).unwrap(), out)
    }

    fn attempts(&self) -> Vec<Value> {
        attempts(&self.tokens.join("state"))
    }

    fn check_shape(&self, bytes: usize, write: Option<&str>) {
        let rows = records(&self.tokens);
        let row = rows.last().unwrap();
        assert_eq!(row["delivery"]["packet_hash"], sha256(PACKET));
        let shape = &row["shape"];
        assert_eq!(shape["packet_bytes"], PACKET.len());
        assert_eq!(shape["added_bytes"], bytes);
        assert_eq!(shape.get("added_write"), write.map(Value::from).as_ref());
    }
}

/// Pushes a commit of `files` on `base` to a branch, and goes back to main.
pub(super) fn branch(work: &Path, base: &str, files: &[(&str, &str)]) -> String {
    sh(work, &["checkout", "-q", "--detach", base]);
    for (path, text) in files {
        std::fs::write(work.join(path), text).unwrap();
    }
    sh(work, &["add", "--all"]);
    sh(work, &["commit", "-qm", "change"]);
    sh(
        work,
        &["push", "-q", "origin", "HEAD:refs/heads/card/demo/card-1"],
    );
    let head = sh(work, &["rev-parse", "HEAD"]);
    sh(work, &["checkout", "-q", "main"]);
    head
}

/// `claim` as one that judges a pull request at `head`, its packet's hash given.
pub(super) fn judging(mut claim: Value, head: &str) -> Value {
    claim["judges"] = json!({"kind": "pull", "patch": "0".repeat(40), "head": head,
        "pull": "https://forge.example.invalid/o/r/pull/1"});
    claim["hash"] = json!(sha256(PACKET));
    claim
}

/// The complete addition for the two-file change, apart from the role's instructions.
fn two_files(pull: &Pull, intro: &str) -> String {
    let spec = format!("{}...{}", pull.main, pull.head);
    let patch = sh(&pull.work, &["diff", &spec]);
    format!(
        "\n\n{intro}\n\n\
             ## Trunk\n\nRaw source at `{}`. The round's diff, then whole files touched by `{spec}`, line-numbered at the head.\n\n\
             ### Diff: `git diff {spec}` ({} B)\n\n````diff\n{patch}\n````\n\n\
             ### `new.txt` at the head (4 B, 1 lines)\n\n````\n     1\tnew\n````\n\n\
             ### `src.txt` at the head (4 B, 2 lines)\n\n````\n     1\ta\n     2\tb\n````\n\n",
        pull.head,
        patch.len() + 1
    )
}

#[test]
fn a_pull_requests_reviewer_reads_its_change_after_the_packet() {
    let pull = Pull::new(&[("src.txt", "a\nb\n"), ("new.txt", "new\n")]);
    let (seen, out) = pull.run(pull.claim("review"), JUDGED);
    assert!(out.status.success(), "{:?}", text(&out));
    let added = seen.strip_prefix(PACKET).unwrap();
    let intro = "This is the change's diff and every touched file that fit, whole and line-numbered at the head. Read it first, cite it directly, and don't fetch the diff again. For anything else, read in batches: several files or ranges in one tool call. The files that didn't fit are listed at the end.";
    assert_eq!(added, two_files(&pull, intro));
    let packet = std::fs::read_to_string(pull.work.join(".cm/packet.md")).unwrap();
    assert_eq!(packet, PACKET);
    let rows = pull.attempts();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["packet_sha256"], sha256(PACKET));
    assert_eq!(rows[0]["added_bytes"], added.len());
    pull.check_shape(added.len(), Some("complete"));
}

#[test]
fn a_review_taken_up_again_sends_the_same_text_after_main_moves() {
    let pull = Pull::new(&[("src.txt", "b\n")]);
    let stopped = r#"cat > "$SEEN"; kill -KILL "$PPID"; sleep 10"#;
    let (first, out) = pull.run(pull.claim("review"), stopped);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(first.contains("diff --git a/src.txt"), "{first}");
    let tree = format!("{}^{{tree}}", pull.main);
    let moved = ["commit-tree", &tree, "-p", &pull.main, "-m", "moved"];
    let moved = sh(&pull.work, &moved);
    let to_main = format!("{moved}:refs/heads/main");
    sh(&pull.work, &["push", "-q", "origin", &to_main]);
    let mut again = pull.claim("review");
    again["repeated"] = json!(true);
    let (second, out) = pull.run(again, JUDGED);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(first, second);
    let rows = pull.attempts();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["added_bytes"], rows[1]["added_bytes"]);
}

#[test]
fn a_change_that_cannot_be_built_leaves_the_review_its_packet() {
    let large = "x\n".repeat(60_000);
    let pull = Pull::new(&[("large.txt", &large)]);
    // Git refuses the diff of a head that shares no history with main.
    let tree = format!("{}^{{tree}}", pull.head);
    let orphan = sh(&pull.work, &["commit-tree", &tree, "-m", "orphan"]);
    let branch = format!("{orphan}:refs/heads/orphan");
    sh(&pull.work, &["push", "-q", "origin", &branch]);
    let unrelated = judging(pull.claim("review"), &orphan);
    for (claim, why) in [
        (pull.claim("review"), "exceed the 120000 B trunk cap"),
        (unrelated, "no merge base"),
    ] {
        std::fs::remove_dir_all(pull.work.join(".cm")).ok();
        let (seen, out) = pull.run(claim, JUDGED);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(seen, PACKET);
        pull.check_shape(0, None);
        let (_, stderr) = text(&out);
        let said: Vec<_> = stderr
            .lines()
            .filter(|l| l.contains("the change's diff"))
            .collect();
        assert_eq!(said.len(), 1, "{stderr}");
        assert!(said[0].starts_with("cm work: card-1~review~1: the reader gets the packet"));
        assert!(said[0].ends_with(why), "{stderr}");
    }
    assert!(pull.attempts().iter().all(|row| row["added_bytes"] == 0));
}

#[test]
fn a_reviewer_that_stops_reading_is_named_on_stderr() {
    // More than a pipe holds, so the write is still waiting when the reader goes.
    let pull = Pull::new(&[("large.txt", &"x\n".repeat(25_000))]);
    let script = format!(
        r#"dd bs=1 count=13 of="$SEEN" 2>/dev/null; exec 0<&-; sleep 1
{ACCEPT}"#
    );
    let (seen, out) = pull.run(pull.claim("review"), &script);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(seen, PACKET);
    let added = pull.attempts()[0]["added_bytes"].as_u64().unwrap() as usize;
    assert!(added > 0);
    let line = format!("closed its standard input before all {added} added bytes: ");
    assert!(text(&out).1.contains(&line), "{:?}", text(&out));
    pull.check_shape(added, Some("failed"));
}

#[test]
fn a_pending_write_does_not_hold_up_the_review() {
    let pull = Pull::new(&[("large.txt", &"x\n".repeat(25_000))]);
    // Keep the read end open in a queued datagram until cm exits. No process drains it.
    let held = std::os::unix::net::UnixDatagram::bind(pull.dir.path().join("seen.sock")).unwrap();
    let script = format!(
        r#"dd bs=1 count=13 of="$SEEN" 2>/dev/null
python3 -c '
import array, os, socket
sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
sock.sendmsg([b"x"], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [0]))], 0, os.environ["SEEN"] + ".sock")
' || exit 1
{ACCEPT}"#
    );
    let (seen, out) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| pull.run(pull.claim("review"), &script));
        let finished = wait_for(15, || worker.is_finished());
        drop(held);
        assert!(finished, "cm waited for the stdin writer");
        worker.join().unwrap()
    });
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(seen, PACKET);
    let added = pull.attempts()[0]["added_bytes"].as_u64().unwrap() as usize;
    assert!(added > 0);
    pull.check_shape(added, Some("unknown"));
}

#[test]
fn other_claims_send_the_packet_alone() {
    let pull = Pull::new(&[("src.txt", "b\n")]);
    let mut commit = pull.claim("review");
    commit["judges"] = json!({"kind": "commit", "commit": pull.head});
    let mut work = pull.claim("work");
    work["judges"] = Value::Null;
    let mut bug = pull.claim("bug");
    bug["judges"] = Value::Null;
    let ask = r#"cat > "$SEEN"; printf '{"ask":"decision"}' > .cm/result.json"#;
    for (case, claim, script) in [
        ("commit", commit, JUDGED),
        ("ship", pull.claim("ship"), JUDGED),
        ("preflight", pull.claim("preflight"), JUDGED),
        ("bug", bug, ask),
        ("work", work, ask),
    ] {
        std::fs::remove_dir_all(pull.work.join(".cm")).ok();
        let (seen, out) = pull.run(claim, script);
        assert!(out.status.success(), "{case}: {:?}", text(&out));
        assert_eq!(seen, PACKET, "{case}");
        assert!(!text(&out).1.contains("diff"), "{case}: {:?}", text(&out));
    }
    let rows = pull.attempts();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row["added_bytes"] == 0), "{rows:?}");
}

const OPEN: &str = r#"[ "$call" = list ] || exit 1
echo '['; pull 1 "$(git rev-parse HEAD)" OPEN; echo ']'"#;

#[test]
fn a_returning_builder_reads_the_open_pull_requests_change() {
    let pull = Pull::new(&[("src.txt", "a\nb\n"), ("new.txt", "new\n")]);
    let (seen, log) = pull.build(pull.returning(), OPEN);
    let added = seen.strip_prefix(PACKET).unwrap();
    let intro = format!(
        "This is the change as it stands at pull request head `{}`. Start from the findings. Read other files several at a time in one tool call.",
        pull.head
    );
    assert_eq!(added, two_files(&pull, &intro), "{log}");
    pull.check_shape(added.len(), Some("complete"));
}

#[test]
fn a_restarted_builder_reads_the_adopted_head_even_when_ahead_of_it() {
    let pull = Pull::new(&[("src.txt", "on the pull request\n")]);
    sh(
        &pull.work,
        &["checkout", "-qb", "card/demo/card-1", &pull.head],
    );
    std::fs::write(pull.work.join("src.txt"), "local work\n").unwrap();
    let mut claim = pull.returning();
    claim["target"]["pull"] = json!(7);
    claim["repeated"] = json!(true);
    let (seen, log) = pull.build(
        claim,
        &format!(
            r#"[ "$call $number" = "read 7" ] || exit 1
pull 7 {} OPEN"#,
            pull.head
        ),
    );
    assert_eq!(sh(&pull.work, &["show", "HEAD:src.txt"]), "local work");
    assert!(
        seen.starts_with(&format!(
            "{PACKET}\n\nThis is the change as it stands at pull request head `{}`.",
            pull.head
        )),
        "{log} {seen}"
    );
    assert!(seen.contains("     1\ton the pull request\n"));
    assert!(!seen.contains("local work"));
}

#[test]
fn a_first_builder_gets_only_the_packet_even_when_adopting_a_pull_request() {
    let pull = Pull::new(&[("src.txt", "adopted\n")]);
    let mut claim = reply("work", "claim-1", &pull.main, FAR);
    claim["target"]["pull"] = json!(7);
    let (seen, _) = pull.build(claim, "exit 1");
    assert_eq!(seen, PACKET);
    assert!(!pull.dir.path().join("gh.log").exists());
}

#[test]
fn a_returning_builder_gets_a_list_of_files_that_did_not_fit() {
    let pull = Pull::new(&[("large.txt", &"x\n".repeat(25_000)), ("small", "ok\n")]);
    let (seen, log) = pull.build(pull.returning(), OPEN);
    let trunk = seen.strip_prefix(PACKET).unwrap().trim_start();
    assert!(trunk.len() <= 120_000);
    assert!(trunk.contains("diff --git a/large.txt"), "{log}");
    assert!(trunk.contains("     1\tok\n"));
    assert!(trunk.ends_with("### Not carried\n\n- `large.txt`: 50000 B, did not fit\n"));
    assert!(!trunk.contains("\tx\n"));
}

#[test]
fn a_returning_builder_still_runs_when_the_change_is_unavailable() {
    let missing = "a".repeat(40);
    for (script, why) in [
        (OPEN.to_owned(), "exceed the 120000 B trunk cap"),
        (
            format!("echo '['; pull 1 {missing} OPEN; echo ']'"),
            missing.as_str(),
        ),
        ("echo 'forge offline' >&2; exit 1".into(), "forge offline"),
    ] {
        let pull = Pull::new(&[("large.txt", &"x\n".repeat(60_000))]);
        let (seen, log) = pull.build(pull.returning(), &script);
        assert_eq!(seen, PACKET);
        let lines: Vec<_> = log
            .lines()
            .filter(|l| l.contains("without the change's diff"))
            .collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert!(
            lines[0].contains("the builder gets the packet") && lines[0].contains(why),
            "{log}"
        );
    }
}

#[test]
fn a_returning_builder_without_an_open_pull_request_gets_only_the_packet() {
    let pull = Pull::new(&[("src.txt", "closed\n")]);
    let (seen, log) = pull.build(pull.returning(), &OPEN.replace("OPEN", "CLOSED"));
    assert_eq!(seen, PACKET);
    assert!(!log.contains("without the change's diff"), "{log}");
}
