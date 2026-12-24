//! Clones that borrow from a repository on this machine, and the second try after a claim.

use super::repositories::{card_view, clone_path, reply, target};
use super::*;

/// Keeps every clone's arguments in `$HOME/clones`, then lets `$HOME/on-clone` interfere.
const CLONES: &str = r#"
case " $* " in
    *" clone "*)
        echo "$*" >> "$HOME/clones"
        for dir; do :; done
        if [ -f "$HOME/on-clone" ]; then . "$HOME/on-clone"; fi ;;
esac
"#;

fn clones(rig: &Rig) -> Vec<String> {
    let text = fs::read_to_string(rig.path("home/clones")).unwrap();
    text.lines().map(str::to_owned).collect()
}

fn borrowed(path: &Path) -> String {
    format!("--reference-if-able {} --dissociate", path.display())
}

fn settings(rig: &Rig, repositories: &str, references: &str) {
    repositories::settings(rig, &format!("{repositories}\n[references]\n{references}"));
}

/// The checkout is at its origin's main and whole, with nothing kept elsewhere.
fn stands_alone(clone: &Path, origin: &Path) {
    assert_eq!(
        sh(clone, &["rev-parse", "HEAD"]),
        sh(origin, &["rev-parse", "main"])
    );
    assert!(!clone.join(".git/objects/info/alternates").exists());
    sh(clone, &["fsck", "--full"]);
}

#[test]
fn a_clone_borrows_from_a_stale_local_copy_and_outlives_it() {
    let rig = Rig::new();
    repository(&rig.path("x"), &[("source", "in x\n")]);
    let mapped = rig.path("x/origin.git");
    let fallback = rig.path("origin.git");
    let mut locals = Vec::new();
    for (work, local) in [("x/work", "local-x"), ("work", "local-lane")] {
        let local = rig.path(local);
        sh(
            rig.dir.path(),
            &[
                "clone",
                "-q",
                "--no-local",
                rig.path(work).join("../origin.git").to_str().unwrap(),
                local.to_str().unwrap(),
            ],
        );
        // The copy is now one commit behind the origin.
        commit(&rig.path(work), &[("source", "newer\n")], "advance");
        locals.push(local);
    }
    settings(
        &rig,
        &format!("'a/X' = {mapped:?}\n'a/lane' = {fallback:?}"),
        &format!("'A/x' = {:?}\n'a/lane' = {:?}", locals[0], locals[1]),
    );
    let state = rig.basic(vec![lane("build", &["named", "unnamed"], 2, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            let target = (card == "named").then(|| target(card, "a/x"));
            return (200, reply(card, "bug", target, None).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run_with(rig.git_wrapper(&api, CLONES), "60");
    calls(&api, "/asks", 2);
    runner.stop();
    assert!(requests(&api, "/release").is_empty());
    let clones = clones(&rig);
    assert_eq!(clones.len(), 2, "{clones:?}");
    for (claim, (local, origin)) in
        requests(&api, "/claims")
            .iter()
            .map(Request::json)
            .map(|claim| match claim["card"].as_str().unwrap() {
                "named" => (claim, (&locals[0], &mapped)),
                _ => (claim, (&locals[1], &fallback)),
            })
    {
        let clone = clone_path(&rig.path("trees/build"), &claim);
        assert!(
            clones
                .iter()
                .any(|args| args.contains(&borrowed(local))
                    && args.ends_with(clone.to_str().unwrap())),
            "{clones:?}"
        );
        fs::remove_dir_all(local).unwrap();
        stands_alone(&clone, origin);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    /// The settings name a path with nothing there.
    Absent,
    /// The local copy's one blob is not a Git object.
    Damaged,
    /// The first try leaves files behind and exits.
    Exits,
    /// The first try leaves files behind and runs into its limit.
    HitsLimit,
    /// Both tries leave files behind and exit.
    BothExit,
}

#[test]
fn a_failed_clone_after_the_claim_is_tried_once_more_without_the_local_copy() {
    thread::scope(|scope| {
        for first in [
            First::Absent,
            First::Damaged,
            First::Exits,
            First::HitsLimit,
            First::BothExit,
        ] {
            scope.spawn(move || clone_twice(first));
        }
    });
}

fn clone_twice(first: First) {
    let rig = Rig::new();
    let local = repository(&rig.path("x"), &[("source", "in x\n")]);
    let origin = rig.path("x/origin.git");
    let reference = if first == First::Absent {
        rig.path("nothing-here")
    } else {
        local.clone()
    };
    if first == First::Damaged {
        let blob = sh(&local, &["rev-parse", "HEAD:source"]);
        let object = local.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        fs::rename(&object, object.with_extension("old")).unwrap();
        fs::write(&object, "damaged").unwrap();
    }
    settings(
        &rig,
        &format!("'a/x' = {origin:?}"),
        &format!("'a/x' = {reference:?}"),
    );
    let leave = r#"mkdir -p "$dir/.git"; echo left > "$dir/.git/left"; echo left > "$dir/left""#;
    let interfere = match first {
        First::Absent | First::Damaged => String::new(),
        First::Exits => {
            format!("case \"$*\" in *--reference*) {leave}; echo 'first try' >&2; exit 128 ;; esac")
        }
        First::HitsLimit => format!("case \"$*\" in *--reference*) {leave}; sleep 60 ;; esac"),
        First::BothExit => format!("{leave}; echo 'no clone today' >&2; exit 128"),
    };
    fs::write(rig.path("home/on-clone"), interfere).unwrap();
    let state = rig.basic(vec![lane("build", &["work"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let target = Some(target("work", "a/x"));
            return (200, reply("work", "bug", target, None).to_string());
        }
        state.answer(req)
    });
    let mut command = rig.git_wrapper(&api, CLONES);
    if first == First::HitsLimit {
        command
            .env("CM_TEST_CLONE_LIMIT_MS", "5000")
            .env("CM_TEST_GRACE_MS", "500");
    }
    let runner = rig.run_with(command, "60");
    let end = match first {
        First::BothExit => "/release",
        _ => "/asks",
    };
    calls(&api, end, 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 1, "{first:?}");
    let clone = clone_path(&rig.path("trees/build"), &claims[0].json());
    let clones = clones(&rig);
    let tries = if first == First::Absent { 1 } else { 2 };
    assert_eq!(clones.len(), tries, "{first:?}: {clones:?}");
    assert!(clones[0].contains(&borrowed(&reference)), "{clones:?}");
    assert!(
        clones[1..]
            .iter()
            .all(|args| !args.contains("--reference") && args.ends_with(clone.to_str().unwrap())),
        "{clones:?}"
    );
    let launch = claims[0].json()["launch"].as_str().unwrap().to_owned();
    let log = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
    assert!(!log.contains("Operation not permitted"), "{log}");
    assert_eq!(
        log.contains("timed out"),
        first == First::HitsLimit,
        "{log}"
    );
    let releases = requests(&api, "/release");
    if first == First::BothExit {
        assert_eq!(releases.len(), 1);
        let body = releases[0].json();
        assert_eq!(body["setup"], true);
        let reason = body["reason"].as_str().unwrap();
        assert!(reason.contains("no clone today"), "{reason}");
        // What a last failure leaves is kept.
        assert!(clone.join("left").exists());
        return;
    }
    assert!(releases.is_empty(), "{first:?}: {log}");
    assert!(!clone.join("left").exists() && !clone.join(".git/left").exists());
    stands_alone(&clone, &origin);
}

#[test]
fn a_preflight_borrows_for_the_ledger_and_for_its_clone_before_the_claim() {
    use sha2::{Digest, Sha256};

    const CARD: &str = "+++\nrepo = 'a/tools'\n+++\n";
    let rig = Rig::new();
    let ledger = repository(&rig.path("ledger"), &[("cards/demo/y.md", CARD)]);
    let pin = sh(&ledger, &["rev-parse", "HEAD"]);
    let tools = repository(&rig.path("tools"), &[("source", "tools\n")]);
    // A plain path is read in place, not cloned.
    let ledger_url = format!("file://{}", rig.path("ledger/origin.git").display());
    let tools_origin = rig.path("tools/origin.git");
    rig.configure(&[("preflight", "codex-exec", "model-a", "high")]);
    rig.settings(&format!(
        "ledger = 'a/ledger'\n{}{}\n[repositories]\n'a/ledger' = {ledger_url:?}\n'a/tools' = {tools_origin:?}\n[references]\n'a/ledger' = {ledger:?}\n'a/tools' = {tools:?}",
        default_harnesses(),
        rig.lane_settings("preflight", "")
    ));
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat > packet-seen
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
    );
    let state = rig.basic(vec![lane("preflight", &["y~pre~1"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            let view = if card == "y" {
                let hash: String = Sha256::digest(CARD.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let role = json!({
                    "kind":"work","pin":1,"moves":0,"commits":[pin],"relies_on":[],
                    "file":{"reference":format!("cmrn:demo:card/y@{pin}"),"hash":hash}
                });
                card_view(card, "build", "work", role)
            } else {
                let role = json!({"kind":"preflight","pin":1});
                let mut view = card_view(card, "preflight", "preflight", role);
                view["line"]["subject"] = json!("y");
                view
            };
            return (200, view.to_string());
        }
        if req.path.ends_with("/claims") {
            let mut target = target("y~pre~1", "a/tools");
            target["base"] = json!({"from":"client","commit":req.json()["base"]});
            let claim = reply("y~pre~1", "preflight", Some(target), None);
            return (200, claim.to_string());
        }
        if req.path.ends_with("/result") {
            let receipt = json!({"kind":"judged","card":"y~pre~1","verdict":"accept"});
            let body = json!({"repeated":false,"receipt":receipt,"opened":[]});
            return (200, body.to_string());
        }
        state.answer(req)
    });
    let runner = rig.run_with(rig.git_wrapper(&api, CLONES), "60");
    calls(&api, "/result", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 1);
    let claim = claims[0].json();
    assert_eq!(claim["base"], sh(&tools_origin, &["rev-parse", "main"]));
    let clones = clones(&rig);
    assert_eq!(clones.len(), 2, "{clones:?}");
    for (args, local, origin) in [
        (&clones[0], &ledger, ledger_url.as_str()),
        (&clones[1], &tools, tools_origin.to_str().unwrap()),
    ] {
        assert!(args.contains(&borrowed(local)), "{args}");
        assert!(args.contains(&format!("-- {origin} ")), "{args}");
    }
    stands_alone(
        &clone_path(&rig.path("trees/preflight"), &claim),
        &tools_origin,
    );
}
