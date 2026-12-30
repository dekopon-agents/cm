//! The loop's release, against a `gh` that answers from files: each file is the forge's
//! answer to one read, and a write (a dispatch or a re-run) moves the files staged in
//! `after/` into place, as the forge would show the write on the next read. A write while
//! `write-error` exists fails with its text instead, and shows nothing. A run's
//! `semver-floor`
//! is `floor-<run>.json`, and without one the run has none; with `floor-<run>.error` its
//! download fails with that text. A read whose answer file has a `.slow` file beside it, naming
//! seconds, is answered that much later. A REST read with a `.error` file fails with its text.
//! While `silent` exists no read is answered, as when `gh` cannot connect. Main's history down
//! to the tag at `<sha>` is the page `-at-<sha>` when there is one.

use super::*;

const REPO: &str = "example-org/example-app";

const GH: &str = r#"
printf '%s\n' "$*" >> "$HOME/gh-calls"
d="$HOME/gh"
hold() {
    if [ -f "$1.hold" ]; then
        touch "$1.held"
        while [ -f "$1.hold" ]; do sleep 0.05; done
    fi
}
case "$*" in
"api graphql -f query=query ReleaseTips "*)
    hold "$d/tips"
    if [ -f "$d/tips.error" ]; then cat "$d/tips.error" >&2; exit 1; fi
    if [ -f "$d/tips.json" ]; then cat "$d/tips.json"; else echo '{"data":{}}'; fi
    exit 0 ;;
esac
if [ ! -f "$HOME/gh-order" ]; then
    if ls "$HOME"/../logs/build/*.log >/dev/null 2>&1; then
        echo after-start > "$HOME/gh-order"
    else
        echo before-start > "$HOME/gh-order"
    fi
fi
case "$1 $2" in
"workflow run"|"run rerun")
    if [ -f "$d/write-error" ]; then
        cat "$d/write-error" >&2
        exit 1
    fi
    for field in "$@"; do
        case "$field" in branch=*) printf '%s' "${field#branch=}" > "$d/branch" ;; esac
    done
    if [ -d "$d/after" ]; then
        mv "$d/after" "$d/.next" && cp -R "$d/.next/." "$d/" && rm -r "$d/.next"
    fi
    exit 0 ;;
"run download")
    run="$3"
    while [ $# -gt 0 ]; do
        case "$1" in
        -D) to="$2" ;;
        -n) name="$2" ;;
        esac
        shift
    done
    if [ "$name" = ci-floor ]; then
        cp "$d/ci-floor-$run.json" "$to/ci-floor.json"
        exit $?
    fi
    if [ "$name" = semver-floor ]; then
        if [ -f "$d/floor-$run.error" ]; then
            cat "$d/floor-$run.error" >&2
            exit 1
        fi
        if [ ! -f "$d/floor-$run.json" ]; then
            echo "no artifact matches any of the names or patterns provided" >&2
            exit 1
        fi
        cp "$d/floor-$run.json" "$to/semver-floor.json"
        exit 0
    fi
    echo "unexpected download of $name" >&2
    exit 1 ;;
"api graphql")
    page=""
    for a in "$@"; do
        case "$a" in
        cursor=*) page="-${a#cursor=}" ;;
        owner=*) owner="${a#owner=}" ;;
        name=*) name="${a#name=}" ;;
        tag=*) at="-at-${a#tag=}" ;;
        esac
    done
    [ -f "$d/graphql-$owner-$name$at$page.json" ] || at=""
    hold "$d/graphql-$owner-$name$at$page"
    cat "$d/graphql-$owner-$name$at$page.json"
    exit 0 ;;
"api "*)
    if [ -f "$d/silent" ]; then
        echo "error connecting to api.example.net" >&2
        echo "check your internet connection or https://status.example.net" >&2
        exit 1
    fi
    f="$d/$(printf '%s' "$2" | tr -c 'A-Za-z0-9.-' '_').json"
    hold "${f%.json}"
    if [ -f "${f%.json}.slow" ]; then
        sleep "$(cat "${f%.json}.slow")"
    fi
    if [ -f "${f%.json}.error" ]; then
        cat "${f%.json}.error" >&2
        exit 1
    fi
    if [ -f "$f" ]; then
        case "$2" in
            */workflows/deploy.yml/runs*) sed "s/SHIP_BRANCH/$(cat "$d/branch" 2>/dev/null)/g" "$f" ;;
            *) cat "$f" ;;
        esac
        exit 0
    fi
    echo "gh: Not Found (HTTP 404)" >&2
    exit 1 ;;
esac
echo "unexpected gh $*" >&2
exit 1
"#;

fn sha(n: u32) -> String {
    format!("{n:040x}")
}

fn run(id: u64, title: &str, conclusion: Option<&str>, attempt: u32) -> Value {
    let status = if conclusion.is_some() {
        "completed"
    } else {
        "in_progress"
    };
    json!({"id": id, "display_title": title, "status": status, "conclusion": conclusion,
        "run_attempt": attempt})
}

fn publish_run(id: u64, source: &str, conclusion: Option<&str>) -> Value {
    run(
        id,
        &format!("Release v0.123.0 publish {source}"),
        conclusion,
        1,
    )
}

/// Main's first-parent line from its head down: each commit merged one pull request from the
/// branch beside it, and its parent is the next, the last's `below`.
fn line(commits: &[(String, &str)], below: &str) -> Vec<Value> {
    commits
        .iter()
        .enumerate()
        .map(|(i, (oid, branch))| {
            let parent = commits.get(i + 1).map_or(below, |(p, _)| p.as_str());
            let number = u64::from_str_radix(&oid[32..], 16).unwrap();
            json!({"oid": oid, "message": format!("Merge {branch}"),
                "parents": {"nodes": [{"oid": parent}]},
                "associatedPullRequests": {"nodes": [{"number": number, "headRefName": branch,
                    "baseRefName": "main", "mergeCommit": {"oid": oid}}]}})
        })
        .collect()
}

/// `n` commits from `from` up, each merging the branch `branch(i)`.
fn merges(from: u32, branches: &[&'static str]) -> Vec<(String, &'static str)> {
    branches
        .iter()
        .enumerate()
        .map(|(i, branch)| (sha(from + branches.len() as u32 - i as u32), *branch))
        .collect()
}

struct Forge(PathBuf);

impl Forge {
    fn new(rig: &Rig) -> Self {
        tool(&rig.path("bin"), "gh", GH);
        let dir = rig.path("home/gh");
        create(&dir);
        Self(dir)
    }

    /// What the forge shows once the next write is made.
    fn after(&self) -> Self {
        let dir = self.0.join("after");
        create(&dir);
        Self(dir)
    }

    /// The file the read of `path` answers from, with `extension`.
    fn file(&self, path: &str, extension: &str) -> PathBuf {
        let name: String = path
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.0.join(format!("{name}.{extension}"))
    }

    fn answer(&self, path: &str, body: Value) {
        fs::write(self.file(path, "json"), body.to_string()).unwrap();
    }

    /// The read of `path` answers `seconds` late.
    /// The next read of `path` waits until the hold is let go.
    fn hold(&self, path: &str) -> Hold {
        Hold::new(self.file(path, "hold"))
    }

    fn slow(&self, path: &str, seconds: u64) {
        fs::write(self.file(path, "slow"), seconds.to_string()).unwrap();
    }

    fn tags(&self, prefix: &str, tags: &[(&str, &str)]) {
        let refs: Vec<Value> = tags
            .iter()
            .map(|(name, sha)| {
                json!({"ref": format!("refs/tags/{name}"), "object": {"sha": sha, "type": "commit"}})
            })
            .collect();
        self.answer(
            &format!("repos/{REPO}/git/matching-refs/tags/{prefix}"),
            json!([refs]),
        );
    }

    fn runs(&self, runs: &[Value]) {
        self.answer(
            &runs_path(REPO),
            json!({"total_count": runs.len(), "workflow_runs": runs}),
        );
    }

    /// The runs of any workflow on `sha`.
    fn ci(&self, sha: &str, runs: &[Value]) {
        self.answer(
            &format!("repos/{REPO}/actions/runs?head_sha={sha}&per_page=100"),
            json!({"total_count": runs.len(), "workflow_runs": runs}),
        );
    }

    /// Run `run` uploaded a `semver-floor` saying `bump`.
    fn floor(&self, run: u64, bump: &str) {
        let body = json!({ "bump": bump });
        fs::write(self.0.join(format!("floor-{run}.json")), body.to_string()).unwrap();
    }

    /// The runs for `tag`, each also answering a read of its own.
    fn tag_runs(&self, tag: &str, runs: &[Value]) {
        for run in runs {
            self.answer(
                &format!("repos/{REPO}/actions/runs/{}", run["id"]),
                run.clone(),
            );
        }
        self.answer(
            &format!("repos/{REPO}/actions/runs?branch={tag}&per_page=100"),
            json!({"total_count": runs.len(), "workflow_runs": runs}),
        );
    }

    fn jobs(&self, run: u64, jobs: &[(&str, Option<&str>)]) {
        let jobs: Vec<Value> = jobs
            .iter()
            .enumerate()
            .map(|(i, (name, conclusion))| {
                let status = if conclusion.is_some() {
                    "completed"
                } else {
                    "in_progress"
                };
                json!({"id": i, "name": name, "status": status, "conclusion": conclusion})
            })
            .collect();
        self.answer(
            &format!("repos/{REPO}/actions/runs/{run}/jobs?per_page=100"),
            json!([{"total_count": jobs.len(), "jobs": jobs}]),
        );
    }

    /// A page of main's history, with the first parent of the newest release's commit.
    fn history(&self, page: &str, tag_parent: &str, nodes: Vec<Value>, next: Option<&str>) {
        self.history_for(REPO, page, tag_parent, nodes, next);
    }

    fn history_for(
        &self,
        repo: &str,
        page: &str,
        tag_parent: &str,
        nodes: Vec<Value>,
        next: Option<&str>,
    ) {
        let body = json!({"data": {"repository": {
            "tag": {"parents": {"nodes": [{"oid": tag_parent}]}},
            "main": {"target": {"history": {
                "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
                "nodes": nodes}}}}}});
        self.answer(&format!("{}{page}", history_path(repo)), body);
    }

    /// The newest release, v0.122.0 and chart-1.4.0, tagged on `main` at `commit`.
    fn released(&self, commit: &str) {
        self.tags("v", &[("v0.121.0", &sha(1)), ("v0.122.0", commit)]);
        self.tags(
            "chart-",
            &[("chart-1.3.9", &sha(1)), ("chart-1.4.0", commit)],
        );
    }
}

fn configure(rig: &Rig, every: u32) {
    configure_with(rig, every, "webhook_file = \"hook-url\"");
}

fn configure_with(rig: &Rig, every: u32, webhook: &str) {
    let mut text = default_harnesses();
    text.push_str(&rig.lane_settings("build", ""));
    text.push_str(&format!(
        r#"
[release.dekopon]
repository = "{REPO}"
every = {every}
workflow = "release.yml"
tag_prefix = "v"
chart_tag_prefix = "chart-"
jobs = ["attest", "publish-image"]
card_prefix = "card/"
{webhook}
"#
    ));
    rig.settings(&text);
}

fn serve(rig: &Rig, lanes: Vec<Value>) -> StandIn {
    serve_hook(rig, lanes, 0)
}

/// The webhook answers 503 to its first `refusals` posts.
fn serve_hook(rig: &Rig, lanes: Vec<Value>, refusals: usize) -> StandIn {
    let state = rig.basic(lanes);
    let posts = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == "/hook" {
            posts.set(posts.get() + 1);
            if posts.get() <= refusals {
                return (503, "busy".to_owned());
            }
            return (200, "ok".to_owned());
        }
        state.answer(req)
    });
    fs::write(rig.path("hook-url"), format!("{}/hook\n", api.url)).unwrap();
    api
}

/// A loop whose passes start 50 ms apart, or one after another when each takes longer.
fn start(rig: &Rig, api: &StandIn) -> Runner {
    start_by(rig, rig.cmd(api))
}

fn start_by(rig: &Rig, mut command: Command) -> Runner {
    command.env("CM_TEST_EVERY_MS", "50");
    rig.run_with(command, "1")
}

/// At least `n` whole passes of a loop, then its log. A pass that finds the turn `api` answers
/// still open is not one of the `n`: the answer comes when it comes, not at the next pass.
fn passes(rig: &Rig, api: &StandIn, n: usize) -> String {
    passes_by(rig, api, n, rig.cmd(api))
}

fn passes_by(rig: &Rig, api: &StandIn, n: usize, command: Command) -> String {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let answers = settings.contains(&format!("{}/webhooks/check", api.url));
    let mut seen = requests(api, DEMAND).len();
    let mut enough = seen + n + 1;
    let runner = start_by(rig, command);
    until(|| {
        let now = requests(api, DEMAND).len();
        if answers && turn_open(rig) {
            enough += now - seen;
        }
        seen = now;
        (seen >= enough).then_some(())
    });
    text(&runner.stop()).1
}

/// As `passes`, with a real second from one pass to the next on the test clock.
fn whole_second_passes(rig: &Rig, api: &StandIn, n: usize) -> String {
    let before = requests(api, DEMAND).len();
    let runner = rig.run(api, "1");
    calls(api, DEMAND, before + n + 1);
    text(&runner.stop()).1
}

/// Whether `deploy.json` keeps a turn that was sent and whose answer no pass has read.
fn turn_open(rig: &Rig) -> bool {
    let Ok(kept) = fs::read(rig.path("state/cm/demo/deploy.json")) else {
        return false;
    };
    let kept: Value = serde_json::from_slice(&kept).unwrap();
    kept["releases"].as_object().is_some_and(|releases| {
        releases.values().any(|release| {
            ["live", "earlier"].iter().any(|stage| {
                let asked = &release["flight"]["stage"][*stage]["asked"];
                asked["once"].is_object() || asked["again"].is_object()
            })
        })
    })
}

fn release_lines(log: &str) -> Vec<&str> {
    messages(log)
        .filter(|line| line.starts_with("cm run: release: "))
        .collect()
}

fn has_line<'a>(log: &'a str, text: &str) -> &'a str {
    release_lines(log)
        .into_iter()
        .find(|line| line.contains(text))
        .unwrap_or_else(|| panic!("no release line with {text:?} in:\n{log}"))
}

/// The writes `gh` was asked for, in order.
fn writes(rig: &Rig) -> Vec<String> {
    fs::read_to_string(rig.path("home/gh-calls"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("workflow ") || line.starts_with("run rerun"))
        .map(str::to_owned)
        .collect()
}

fn told(api: &StandIn) -> Vec<String> {
    requests(api, "/hook")
        .iter()
        .map(|req| req.json()["text"].as_str().unwrap().to_owned())
        .collect()
}

fn publish_dispatch(head: &str) -> String {
    dispatch_of(head, "0.123.0")
}

fn dispatch_of(head: &str, version: &str) -> String {
    format!(
        "workflow run release.yml -R {REPO} --ref main -f sha={head} -f version={version} \
         -f chart_version=1.4.1 -f publish_commit=now"
    )
}

/// A rig whose newest release is tagged on main at `sha(10)`, with `branches` merged above it
/// (newest first) and two older card merges below it.
fn counted(every: u32, branches: &[&'static str]) -> (Rig, Forge, String) {
    let rig = Rig::new();
    configure(&rig, every);
    let forge = Forge::new(&rig);
    let tag = sha(10);
    forge.released(&tag);
    forge.runs(&[]);
    let above = merges(100, branches);
    let mut nodes = line(&above, &tag);
    nodes.extend(line(
        &[
            (tag.clone(), "card/demo/released"),
            (sha(9), "card/demo/older"),
        ],
        &sha(8),
    ));
    forge.history("", &sha(9), nodes, None);
    let head = above.first().map_or(tag, |(oid, _)| oid.clone());
    // No CI run on the head: the version is the next minor.
    forge.ci(&head, &[]);
    (rig, forge, head)
}

const SIX: [&str; 6] = [
    "card/demo/f",
    "card/demo/e",
    "card/demo/d",
    "card/demo/c",
    "card/demo/b",
    "card/demo/a",
];

#[test]
fn a_tag_on_main_counts_from_its_own_commit_across_pages() {
    let rig = Rig::new();
    configure(&rig, 6);
    let forge = Forge::new(&rig);
    let tag = sha(10);
    forge.released(&tag);
    forge.runs(&[]);
    // Five cards above the tag; the tag's own commit merged a card too, which counts toward the
    // release before it, not this one.
    let above = merges(100, &SIX[..5]);
    let nodes = line(&above, &tag);
    let (first, second) = nodes.split_at(3);
    forge.history("", &sha(9), first.to_vec(), Some("c2"));
    let mut rest = second.to_vec();
    rest.extend(line(&[(tag.clone(), "card/demo/released")], &sha(9)));
    forge.history("-c2", &sha(9), rest, None);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(
        &log,
        &format!("cm run: release: {REPO}: 5 of 6 card merges since v0.122.0 (source {tag})"),
    );
    assert_eq!(writes(&rig), Vec::<String>::new());
}

#[test]
fn a_release_only_child_counts_from_its_parent() {
    let rig = Rig::new();
    configure(&rig, 6);
    let forge = Forge::new(&rig);
    // v0.122.0 tags a commit only the release has, whose parent is on main.
    let (tag, parent) = (sha(11), sha(10));
    forge.released(&tag);
    forge.runs(&[]);
    let above = merges(100, &SIX[..5]);
    let mut nodes = line(&above, &parent);
    nodes.extend(line(&[(parent.clone(), "card/demo/released")], &sha(9)));
    forge.history("", &parent, nodes, None);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 1);
    has_line(
        &log,
        &format!("5 of 6 card merges since v0.122.0 (source {parent})"),
    );
    assert_eq!(writes(&rig), Vec::<String>::new());
}

#[test]
fn six_card_merges_start_one_publish() {
    let (rig, _forge, head) = counted(6, &SIX);
    let api = serve(&rig, vec![]);
    // The forge never lists the run: the loop waits rather than dispatching again.
    let log = passes(&rig, &api, 3);
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
    has_line(
        &log,
        &format!("dispatched the publish of 0.123.0 (chart 1.4.1) from {head}"),
    );
    has_line(&log, "and the forge does not show it yet");
    assert_eq!(told(&api), Vec::<String>::new());
}

#[test]
fn hand_pulls_and_dependency_bumps_between_five_cards_do_not_count() {
    let (rig, _forge, _) = counted(
        6,
        &[
            "card/demo/e",
            "fix-the-readme",
            "card/demo/d",
            "card/demo/c",
            "dependabot/cargo/serde-1.0.300",
            "card/demo/b",
            "card/demo/a",
        ],
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(&log, "5 of 6 card merges since v0.122.0");
    assert_eq!(writes(&rig), Vec::<String>::new());
}

fn tagged(forge: &Forge, source: &str, conclusion: &str) {
    forge.runs(&[publish_run(802, source, Some(conclusion))]);
    forge.tags("v", &[("v0.123.0", &sha(30))]);
    forge.tags("chart-", &[("chart-1.4.1", &sha(30))]);
    forge.tag_runs("v0.123.0", &[run(900, "Build", Some("success"), 1)]);
    forge.tag_runs("chart-1.4.1", &[]);
    forge.jobs(
        900,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    forge.history(
        "",
        source,
        line(&[(source.to_owned(), "card/demo/a")], &sha(10)),
        None,
    );
}

#[test]
fn one_merge_dispatches_once_and_a_restart_follows_the_publish_title_to_ready_tags() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    let api = serve(&rig, vec![]);
    one_pass(&rig, &api);
    assert_eq!(writes(&rig), [publish_dispatch(&head)]);

    let other = publish_run(803, &sha(200), None);
    forge.runs(&[publish_run(802, &head, None), other.clone()]);
    has_line(&passes(&rig, &api, 2), "waiting for the publish run 802");
    forge.runs(&[other]);
    has_line(
        &passes(&rig, &api, 1),
        "the runs do not list the publish of 0.123.0",
    );
    tagged(&forge, &head, "success");
    passes(&rig, &api, 2);
    assert_eq!(
        told(&api),
        [format!(
            "{REPO}: released v0.123.0 and chart-1.4.1 from {head}"
        )]
    );
    assert_eq!(
        kept(&rig)["ended"][0]["tags"],
        json!(["v0.123.0", "chart-1.4.1"])
    );
    assert_eq!(writes(&rig), [publish_dispatch(&head)]);
    assert!(
        !fs::read_to_string(rig.path("home/gh-calls"))
            .unwrap()
            .contains("run download")
    );
}

#[test]
fn stale_tags_after_release_with_chart() {
    stale_tags_after_release(true);
}

#[test]
fn stale_tags_after_release_without_chart() {
    stale_tags_after_release(false);
}

fn one_publish(chart: bool) -> (Rig, Forge, String, StandIn) {
    publish_batch(chart, 1)
}

fn publish_batch(chart: bool, every: u32) -> (Rig, Forge, String, StandIn) {
    let (rig, forge, head) = counted(every, &SIX[..every as usize]);
    if !chart {
        let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
        rig.settings(&text.replace("chart_tag_prefix = \"chart-\"", ""));
    }
    let api = serve(&rig, vec![]);
    one_pass(&rig, &api);
    assert_eq!(writes(&rig).len(), 1);
    (rig, forge, head, api)
}

#[test]
fn a_merge_during_publish_waits_for_a_missing_tag_with_chart() {
    merge_during_publish(true);
}

#[test]
fn a_merge_during_publish_waits_for_a_missing_tag_without_chart() {
    merge_during_publish(false);
}

fn merge_during_publish(chart: bool) {
    for checking_jobs in [false, true] {
        let (rig, forge, source, api) = publish_batch(chart, 2);
        if checking_jobs {
            tagged(&forge, &source, "success");
            forge.jobs(900, &[("attest", None), ("publish-image", Some("success"))]);
            has_line(&one_pass(&rig, &api), "waiting for attest");
        } else {
            forge.runs(&[publish_run(802, &source, None)]);
            has_line(&one_pass(&rig, &api), "waiting for the publish run 802");
        }

        // 103 landed during the publish of 102. Only the old tags are listed.
        forge.runs(&[publish_run(802, &source, Some("success"))]);
        forge.released(&sha(10));
        forge.history("", &sha(9), line(&merges(100, &SIX[..3]), &sha(10)), None);
        forge.ci(&sha(103), &[]);
        let log = one_pass(&rig, &api);
        assert_eq!(writes(&rig).len(), 1, "{log}");
        if checking_jobs {
            // Once the tags were seen, even a longer omission cannot undo that.
            passes(&rig, &api, 2);
            assert_eq!(kept(&rig)["flight"]["source"], source);
        }
        tagged(&forge, &source, "success");
        forge.history("", &source, line(&merges(100, &SIX[..3]), &sha(10)), None);
        let log = passes(&rig, &api, 2);
        has_line(&log, "1 of 2 card merges since v0.123.0");
        assert_eq!(writes(&rig).len(), 1);
        assert_eq!(told(&api).len(), 1);
        assert!(told(&api)[0].ends_with(&format!(
            "released v0.123.0{} from {source}",
            if chart { " and chart-1.4.1" } else { "" }
        )));
        let row = kept(&rig);
        assert!(row["pending"].is_null() && row["flight"].is_null());
    }
}

#[test]
fn a_new_cut_waits_for_the_recorded_chart() {
    let (rig, forge, source, api) = one_publish(true);
    tagged(&forge, &source, "success");
    one_pass(&rig, &api);
    assert_eq!(
        kept(&rig)["ended"][0]["tags"],
        json!(["v0.123.0", "chart-1.4.1"])
    );

    forge.history("", &source, line(&merges(100, &SIX[..2]), &sha(10)), None);
    forge.ci(&sha(102), &[]);
    forge.tags("chart-", &[("chart-1.4.0", &sha(10))]);
    one_pass(&rig, &api);
    forge.tags("chart-", &[]);
    one_pass(&rig, &api);
    assert_eq!(writes(&rig), [publish_dispatch(&source)]);
    forge.tags("chart-", &[("chart-1.4.1", &sha(30))]);
    one_pass(&rig, &api);
    assert_eq!(
        writes(&rig),
        [
            publish_dispatch(&source),
            dispatch_of(&sha(102), "0.124.0").replace("1.4.1", "1.4.2")
        ]
    );
    assert_eq!(told(&api).len(), 1);
}

fn stale_tags_after_release(chart: bool) {
    let (rig, forge, head, api) = one_publish(chart);
    tagged(&forge, &head, "success");
    passes(&rig, &api, 2);
    let ready = kept(&rig)["ended"].clone();
    assert_eq!(ready[0]["ending"], "released");

    // The run is still listed, but the tag listing is a release behind.
    forge.released(&sha(10));
    forge.history("", &sha(9), line(&merges(100, &SIX[..1]), &sha(10)), None);
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig).len(), 1);
    // An empty listing must not make this look like a first release either.
    forge.tags("v", &[]);
    let mut root = line(&merges(100, &SIX[..1]), &sha(10));
    root[0]["parents"]["nodes"] = json!([]);
    forge.history("", &sha(9), root, None);
    let log = passes(&rig, &api, 1);
    has_line(&log, "waiting for the tags to show release 0.123.0");
    assert_eq!(
        word::said(&api).last().unwrap()["releases"][0]["newest"],
        "0.123.0"
    );
    tagged(&forge, &head, "success");
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig).len(), 1, "{log}");
    has_line(&log, "0 of 1 card merges since v0.123.0");
    assert_eq!(told(&api).len(), 1);
    let row = kept(&rig);
    assert_eq!(row["ended"], ready);
    assert!(row["pending"].is_null() && row["flight"].is_null());
}

#[test]
fn manual_retry_after_failure_with_chart() {
    manual_retry_after_failure(true);
}

#[test]
fn manual_retry_after_failure_without_chart() {
    manual_retry_after_failure(false);
}

fn manual_retry_after_failure(chart: bool) {
    let (rig, forge, head, api) = one_publish(chart);
    forge.runs(&[publish_run(801, &head, Some("failure"))]);
    passes(&rig, &api, 2);
    let failed = format!(
        "{REPO}: the release of 0.123.0 from {head} failed: the publish run 801 ended failure"
    );
    assert_eq!(told(&api), std::slice::from_ref(&failed));

    tagged(&forge, &head, "success");
    if chart {
        // A different chart on the right commit and the requested chart on a
        // different commit are both insufficient, even with all jobs green.
        forge.tags("chart-", &[("chart-1.4.2", &sha(30))]);
        forge.tag_runs("chart-1.4.2", &[]);
        passes(&rig, &api, 1);
        forge.tags("chart-", &[("chart-1.4.1", &sha(31))]);
        passes(&rig, &api, 1);
        forge.tags("chart-", &[("chart-1.4.1", &sha(30))]);
    }
    forge.jobs(900, &[("attest", None), ("publish-image", Some("success"))]);
    let waiting = passes(&rig, &api, 1);
    assert_eq!(told(&api), std::slice::from_ref(&failed));
    assert_eq!(kept(&rig)["ended"].as_array().unwrap().len(), 1);
    tagged(&forge, &head, "success");
    let log = passes(&rig, &api, 3);
    let tags = if chart {
        vec!["v0.123.0", "chart-1.4.1"]
    } else {
        vec!["v0.123.0"]
    };
    let released = format!("{REPO}: released {} from {head}", tags.join(" and "));
    assert_eq!(told(&api), [failed, released], "{log}");
    has_line(&waiting, "waiting for attest");
    let row = kept(&rig);
    assert_eq!(row["ended"][1]["ending"], "released");
    assert_eq!(row["ended"][1]["tags"], json!(tags));
    assert!(row["pending"].is_null() && row["flight"].is_null());
    assert!(stuck::told_stuck(&rig).is_empty());
    assert_eq!(writes(&rig).len(), 1);
}

#[test]
fn a_manual_retry_does_not_repeat_an_unconfirmed_job_rerun() {
    let (rig, forge, head, api) = one_publish(false);
    forge.runs(&[publish_run(801, &head, Some("failure"))]);
    passes(&rig, &api, 1);
    tagged(&forge, &head, "success");
    forge.tag_runs("v0.123.0", &[run(900, "Build", Some("failure"), 1)]);
    forge.jobs(
        900,
        &[
            ("attest", Some("failure")),
            ("publish-image", Some("success")),
        ],
    );
    passes(&rig, &api, 1);
    let made = writes(&rig);
    assert_eq!(made.len(), 2);
    assert_eq!(made[1], format!("run rerun 900 -R {REPO} --failed"));
    backdate(&rig, 31 * 60);
    let log = passes(&rig, &api, 2);
    has_line(&log, "the forge did not show it in 31 minutes");
    assert_eq!(writes(&rig), made);
    assert!(kept(&rig)["pending"].is_null());
}

#[test]
fn a_green_run_without_a_tag_keeps_counting_until_the_next_merge() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    forge
        .after()
        .runs(&[publish_run(802, &head, Some("success"))]);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 3);
    has_line(&log, "publish run 802 found nothing to release");
    has_line(&log, "1 of 1 card merges since v0.122.0");
    forge.runs(&[]);
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [publish_dispatch(&head)]);
    assert!(told(&api).is_empty());
    assert_eq!(kept(&rig)["ended"], json!([]));
    assert_eq!(
        word::said(&api).last().unwrap()["releases"][0]["needs_somebody"],
        false
    );

    // Both merges must still count to reach the new threshold.
    configure(&rig, 2);
    let next = sha(102);
    forge.history("", &sha(9), line(&merges(100, &SIX[..2]), &sha(10)), None);
    forge.ci(&next, &[]);
    tagged(&forge.after(), &next, "success");
    forge
        .after()
        .runs(&[publish_run(803, &next, Some("success"))]);
    passes(&rig, &api, 3);
    // An older listing must not attribute the new tag to the empty run.
    forge.runs(&[publish_run(802, &head, Some("success"))]);
    passes(&rig, &api, 1);
    assert_eq!(
        writes(&rig),
        [publish_dispatch(&head), publish_dispatch(&next)]
    );
    assert_eq!(
        told(&api),
        [format!(
            "{REPO}: released v0.123.0 and chart-1.4.1 from {next}"
        )]
    );
}

#[test]
fn an_older_listing_cannot_repeat_the_latest_empty_publish_after_restart() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    let older = publish_run(801, &head, Some("success"));
    forge.after().runs(std::slice::from_ref(&older));
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 2);

    let next = sha(102);
    forge.history("", &sha(9), line(&merges(100, &SIX[..2]), &sha(10)), None);
    forge.ci(&next, &[]);
    forge
        .after()
        .runs(&[publish_run(802, &next, Some("success"))]);
    passes(&rig, &api, 2);

    forge.runs(&[older]);
    let log = passes(&rig, &api, 2);
    assert_eq!(
        writes(&rig),
        [publish_dispatch(&head), publish_dispatch(&next)],
        "{log}"
    );
    has_line(&log, "2 of 1 card merges since v0.122.0");
    assert!(told(&api).is_empty());
}

#[test]
fn a_red_publish_with_tags_waits_for_the_listed_jobs_then_releases() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    tagged(&forge.after(), &head, "failure");
    forge
        .after()
        .jobs(900, &[("attest", None), ("publish-image", Some("success"))]);
    let api = serve(&rig, vec![]);
    has_line(&passes(&rig, &api, 2), "waiting for attest");
    assert!(told(&api).is_empty());
    assert_eq!(kept(&rig)["ended"], json!([]));
    tagged(&forge, &head, "failure");
    passes(&rig, &api, 2);
    assert_eq!(kept(&rig)["ended"][0]["ending"], "released");
    assert_eq!(
        told(&api),
        [format!(
            "{REPO}: released v0.123.0 and chart-1.4.1 from {head}"
        )]
    );
    assert_eq!(writes(&rig), [publish_dispatch(&head)]);
}

#[test]
fn late_tags_resume_a_failed_publish_and_wait_for_its_jobs_after_restart() {
    for conclusion in ["failure", "success"] {
        let (rig, forge, head) = counted(1, &SIX[..1]);
        let after = forge.after();
        after.runs(&[publish_run(802, &head, Some(conclusion))]);
        if conclusion == "success" {
            // Only the core tag is visible.
            after.tags("v", &[("v0.123.0", &sha(30))]);
            after.history(
                "",
                &head,
                line(&[(head.clone(), "card/demo/a")], &sha(10)),
                None,
            );
        }
        let api = serve(&rig, vec![]);
        passes(&rig, &api, 3);
        assert_eq!(told(&api).len(), 1);
        assert!(told(&api)[0].contains("failed"));

        tagged(&forge, &head, conclusion);
        forge.tags("chart-", &[("chart-1.4.2", &sha(30))]);
        passes(&rig, &api, 1);
        assert_eq!(told(&api).len(), 1);
        forge.tags("chart-", &[("chart-1.4.1", &sha(30))]);
        forge.jobs(900, &[("attest", None), ("publish-image", Some("success"))]);
        has_line(&passes(&rig, &api, 1), "waiting for attest");
        tagged(&forge, &head, conclusion);
        let log = passes(&rig, &api, 2);
        has_line(&log, "0 of 1 card merges since v0.123.0");
        let row = kept(&rig);
        let latest = row["ended"].as_array().unwrap().last().unwrap();
        assert_eq!(latest["tags"], json!(["v0.123.0", "chart-1.4.1"]));
        assert!(stuck::told_stuck(&rig).is_empty());
        assert_eq!(told(&api).len(), 2);
        assert_eq!(writes(&rig), [publish_dispatch(&head)]);
    }
}

#[test]
fn a_listed_publish_releases_only_the_chart_version_the_loop_asked_for() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    tagged(&forge.after(), &head, "success");
    forge.after().tags("chart-", &[("chart-1.4.2", &sha(30))]);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(&log, "the release has no chart tag chart-1.4.1");
    assert_eq!(kept(&rig)["ended"][0]["ending"], "failed");
    assert_eq!(writes(&rig), [publish_dispatch(&head)]);
}

#[test]
fn the_first_release_counts_to_the_root_and_starts_at_0_1_0_even_for_patch() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    configure_with(&rig, 1, "bump = \"patch\"");
    forge.tags("v", &[]);
    forge.tags("chart-", &[]);
    let mut root = line(&[(head.clone(), "card/demo/first")], &sha(10));
    root[0]["parents"]["nodes"] = json!([]);
    forge.history("", &sha(9), root, None);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    assert_eq!(
        writes(&rig),
        [format!(
            "workflow run release.yml -R {REPO} --ref main -f sha={head} -f version=0.1.0 -f chart_version=0.1.0 -f publish_commit=now"
        )],
        "{log}"
    );
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(
        !calls.contains("$tag") && !calls.contains(" -f tag="),
        "{calls}"
    );
}

fn first_release_during_count(change: impl FnOnce(&Forge, &str)) -> String {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    forge.tags("v", &[]);
    forge.tags("chart-", &[]);
    let mut root = line(&[(head.clone(), "card/demo/first")], &sha(10));
    root[0]["parents"]["nodes"] = json!([]);
    forge.history("", &sha(9), root, None);
    let history = forge.hold(&history_path(REPO));
    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    history.entered();
    change(&forge, &head);
    history.release();
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    assert!(writes(&rig).is_empty(), "{log}");
    log
}

#[test]
fn a_manual_first_tag_during_the_count_precedes_dispatch() {
    let log = first_release_during_count(|forge, head| {
        forge.tags("v", &[("v0.1.0", head)]);
        forge.tags("chart-", &[("chart-0.1.0", head)]);
    });
    has_line(&log, "0 of 1 card merges since v0.1.0");
}

#[test]
fn a_first_publish_started_during_the_count_is_followed() {
    let log = first_release_during_count(|forge, head| {
        forge.runs(&[run(801, &format!("Release 0.1.0 publish {head}"), None, 1)]);
    });
    has_line(&log, "waiting for the publish run 801");
}

#[test]
fn an_empty_first_publish_during_the_count_is_not_sent_again() {
    let log = first_release_during_count(|forge, head| {
        forge.runs(&[run(
            801,
            &format!("Release 0.1.0 publish {head}"),
            Some("success"),
            1,
        )]);
    });
    has_line(&log, "1 of 1 card merges");
}

#[test]
fn upgrading_replaces_only_an_untagged_preview_and_keeps_a_sent_publish() {
    for stage in ["pending", "preview", "tagged", "sent"] {
        let (rig, forge, head) = counted(1, &SIX[..1]);
        let dir = rig.path("state/cm/demo");
        create(&dir);
        let mut row = json!({"repository":REPO,"ended":[],"flight":{
            "version":"0.123.0","source":head,"chart":"1.4.1","sent":null
        }});
        forge.runs(&[run(
            801,
            &format!("0.123.0 preview {head}"),
            Some("success"),
            1,
        )]);
        match stage {
            "pending" => {
                row["pending"] =
                    json!({"write":{"dispatch":"preview"},"version":"0.123.0","source":head,"at":1})
            }
            "tagged" => {
                forge.tags("v", &[("v0.123.0", &head)]);
                forge.tags("chart-", &[("chart-1.4.1", &head)]);
            }
            "sent" => {
                row["flight"]["sent"] = json!({"commit":sha(30),"preview":801});
                forge.runs(&[]);
            }
            _ => {}
        }
        fs::write(
            dir.join("release.json"),
            json!({"releases":{"dekopon":row}}).to_string(),
        )
        .unwrap();
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 2);
        if matches!(stage, "pending" | "preview") {
            assert_eq!(writes(&rig), [publish_dispatch(&head)], "{stage}: {log}");
        } else {
            assert!(writes(&rig).is_empty(), "{stage}: {log}");
            if stage == "sent" {
                has_line(&log, "the runs do not list the publish");
                tagged(&forge, &head, "success");
                passes(&rig, &api, 2);
                assert_eq!(kept(&rig)["ended"][0]["ending"], "released");
                assert!(writes(&rig).is_empty());
            }
        }
        assert!(told(&api).iter().all(|line| !line.contains("failed")));
    }
}

#[test]
fn a_tagged_retry_keeps_the_chart_from_an_empty_publish_or_legacy_preview() {
    for preview in [false, true] {
        let (rig, forge, head) = counted(1, &SIX[..1]);
        let api = serve(&rig, vec![]);
        if preview {
            let dir = rig.path("state/cm/demo");
            create(&dir);
            fs::write(
                dir.join("release.json"),
                json!({"releases":{"dekopon":{
                    "repository":REPO,"ended":[],"flight":{
                        "version":"0.123.0","source":head,"chart":"1.4.1","sent":null
                    }
                }}})
                .to_string(),
            )
            .unwrap();
        } else {
            one_pass(&rig, &api);
            forge.runs(&[publish_run(801, &head, Some("success"))]);
            one_pass(&rig, &api);
        }
        tagged(&forge, &head, "success");
        forge.tags("chart-", &[("chart-1.4.2", &sha(30))]);
        forge.tag_runs("chart-1.4.2", &[]);
        let log = one_pass(&rig, &api);
        has_line(&log, "the release has no chart tag chart-1.4.1");
        tagged(&forge, &head, "success");
        passes(&rig, &api, 2);
        assert_eq!(
            kept(&rig)["ended"][1]["tags"],
            json!(["v0.123.0", "chart-1.4.1"])
        );
        assert_eq!(writes(&rig).len(), usize::from(!preview));
    }
}

#[test]
fn tags_at_a_newer_previews_commit_fail_a_publish_the_loop_sent() {
    let (rig, forge, head) = counted(1, &SIX[..1]);
    let dir = rig.path("state/cm/demo");
    create(&dir);
    fs::write(
        dir.join("release.json"),
        json!({"releases":{"dekopon":{
            "repository":REPO,"ended":[],"flight":{
                "version":"0.123.0","source":head,"chart":"1.4.1",
                "sent":{"commit":sha(31),"preview":801}
            }
        }}})
        .to_string(),
    )
    .unwrap();
    tagged(&forge, &head, "success");
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 2);
    assert_eq!(
        told(&api),
        [format!(
            "{REPO}: the release of 0.123.0 from {head} failed: v0.123.0 is at {}, not the commit the publish dispatch sent {}",
            sha(30),
            sha(31)
        )]
    );
    assert!(writes(&rig).is_empty());
}

#[test]
fn upgrading_keeps_a_pending_or_observed_job_retry_without_a_sent_publish() {
    for pending in [true, false] {
        let rig = Rig::new();
        let (forge, source) = published(
            &rig,
            1,
            &[
                ("attest", Some("failure")),
                ("publish-image", Some("success")),
            ],
        );
        let mut row = json!({"repository":REPO,"ended":[],"flight":{
            "version":"0.123.0","source":source,"chart":null,"sent":null
        }});
        if pending {
            row["pending"] = json!({
                "write":{"rerun":{"run":900,"attempt":1}},
                "version":"0.123.0","source":source,"at":rig.now
            });
        } else {
            row["flight"]["attempts"] = json!({"900":2});
        }
        let dir = rig.path("state/cm/demo");
        create(&dir);
        fs::write(
            dir.join("release.json"),
            json!({"releases":{"dekopon":row}}).to_string(),
        )
        .unwrap();
        let api = serve(&rig, vec![]);
        if pending {
            has_line(
                &passes(&rig, &api, 1),
                "made the re-run of run 900 after attempt 1",
            );
            forge.answer(
                &format!("repos/{REPO}/actions/runs/900"),
                run(900, "Build", None, 2),
            );
        }
        // The first listing after upgrade is missing one of the tags.
        omit_tag(&rig, &api, &forge, pending);
        for _ in 0..2 {
            has_line(
                &passes(&rig, &api, 1),
                "list run 900 at attempt 1, and its own read showed attempt 2",
            );
        }
        assert!(told(&api).is_empty());
        forge.tag_runs("v0.123.0", &[run(900, "Build", Some("success"), 2)]);
        forge.jobs(
            900,
            &[
                ("attest", Some("success")),
                ("publish-image", Some("success")),
            ],
        );
        passes(&rig, &api, 2);
        assert_eq!(
            told(&api),
            [format!(
                "{REPO}: released v0.123.0 and chart-1.4.1 from {source}"
            )]
        );
        assert!(writes(&rig).is_empty());
        let row = kept(&rig);
        assert!(row["pending"].is_null() && row["flight"].is_null());
    }
}

#[test]
fn a_slow_tip_query_does_not_delay_starts_and_full_reads_wait_for_them() {
    let (rig, forge, _) = counted(1, &["card/demo/a"]);
    let tips = forge.hold("tips");
    let api = serve(&rig, vec![lane("build", &["card-1"], 1, 0)]);
    let runner = rig.run(&api, "60");
    tips.entered();
    calls(&api, "/starts", 1);
    assert!(!rig.path("home/gh-order").exists());
    tips.release();
    calls(&api, LOOP, 1);
    runner.stop();
    assert_eq!(
        fs::read_to_string(rig.path("home/gh-order")).unwrap(),
        "after-start\n"
    );
}

#[test]
fn no_release_table_reads_nothing_from_the_forge() {
    let rig = Rig::new();
    Forge::new(&rig);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 1);
    assert!(!rig.path("home/gh-calls").exists());
    assert_eq!(release_lines(&log), Vec::<&str>::new());
}

/// Six merges since v0.122.0, up to sha(20).
fn eligible(rig: &Rig) -> (Forge, String) {
    configure(rig, 6);
    let forge = Forge::new(rig);
    let source = sha(20);
    forge.released(&sha(10));
    forge.runs(&[]);
    forge.ci(&source, &[]);
    let mut nodes = line(&[(source.clone(), "card/demo/z")], &sha(19));
    nodes.extend(line(&merges(14, &SIX[..5]), &sha(10)));
    forge.history("", &sha(9), nodes, None);
    (forge, source)
}

/// A read of the forge held open.
struct Hold(PathBuf);

impl Hold {
    fn new(file: PathBuf) -> Self {
        fs::write(&file, "").unwrap();
        Self(file)
    }

    fn entered(&self) {
        let held = self.0.with_extension("held");
        until(|| held.exists().then_some(()));
    }

    fn release(self) {
        fs::remove_file(self.0).unwrap();
    }

    /// SIGTERM while the read is open, which then ends.
    fn terminate(self, runner: &Runner) {
        self.entered();
        runner.signal("TERM");
        self.release();
    }
}

fn runs_path(repo: &str) -> String {
    format!("repos/{repo}/actions/workflows/release.yml/runs?event=workflow_dispatch&per_page=50")
}

fn history_path(repo: &str) -> String {
    format!("graphql-{}", repo.replace('/', "-"))
}

fn tips(heads: &[u32]) -> Value {
    let mut tips = json!({"data": {}});
    for (index, head) in heads.iter().enumerate() {
        tips["data"][format!("r{index}")] = json!({"main":{"target":{"oid":sha(*head)}}});
    }
    tips
}

fn idle_rows(rig: &Rig, count: usize) -> (Forge, Vec<String>) {
    let forge = Forge::new(rig);
    let mut settings = default_harnesses() + &rig.lane_settings("build", "");
    let mut repos = Vec::new();
    for i in 0..count {
        let repo = format!("example-org/tool-{i:02}");
        settings.push_str(&format!(
            r#"
[release.tool-{i:02}]
repository = "{repo}"
workflow = "release.yml"
tag_prefix = "v"
every = 1
card_prefix = "card/"
jobs = ["build"]
"#
        ));
        let tag = sha(10);
        forge.answer(&runs_path(&repo), json!({"workflow_runs":[]}));
        forge.answer(
            &format!("repos/{repo}/git/matching-refs/tags/v"),
            json!([[{"ref":format!("refs/tags/v1.0.{i}"),"object":{"sha":tag,"type":"commit"}}]]),
        );
        forge.history_for(
            &repo,
            "",
            &sha(9),
            line(&[(tag, "released")], &sha(9)),
            None,
        );
        repos.push(repo);
    }
    rig.settings(&settings);
    forge.answer("tips", tips(&vec![10; count]));
    (forge, repos)
}

/// Stop after the loop reports this pass and before it begins another.
fn one_pass(rig: &Rig, api: &StandIn) -> String {
    let before = requests(api, LOOP).len();
    let runner = rig.run(api, "60");
    calls(api, LOOP, before + 1);
    text(&runner.stop()).1
}

/// Scale a minute down and hold each end-of-pass report until the test has
/// inspected the reads and set up what the next pass will find.
fn minute_passes(rig: &Rig, n: usize, after: impl FnMut(usize, Value, &str)) -> String {
    minute_passes_as(rig, n, env!("CARGO_PKG_VERSION"), after)
}

fn minute_passes_as(
    rig: &Rig,
    n: usize,
    version: &str,
    mut after: impl FnMut(usize, Value, &str),
) -> String {
    let state = rig.basic(vec![]);
    let (send, reports) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == LOOP {
            let (resume, wait) = mpsc::channel();
            send.send((req.json(), resume)).unwrap();
            wait.recv_timeout(WAIT).unwrap();
        }
        state.answer(req)
    });
    let mut command = rig.cmd(&api);
    command
        .env("CM_TEST_EVERY_MS", "50")
        .env("CM_TEST_AGAIN_SECONDS", "0")
        .env("CM_RUN_VERSION", version);
    let runner = rig.run_with(command, "60");
    let mut offset = 0;
    for pass in 1..=n {
        let (report, resume) = reports.recv_timeout(WAIT).unwrap();
        let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
        after(pass, report, &calls[offset..]);
        offset = calls.len();
        if pass == n {
            runner.interrupt();
        }
        resume.send(()).unwrap();
    }
    text(&runner.finish()).1
}

#[test]
fn twelve_settled_rows_share_one_tip_query_per_pass() {
    let rig = Rig::new();
    let (_, repos) = idle_rows(&rig, 12);
    let mut counts = Vec::new();
    let mut first = None;
    let log = minute_passes(&rig, 7, |_, report, calls| {
        assert_eq!(report["releases"].as_array().unwrap().len(), repos.len());
        assert_eq!(report["releases"][0]["newest"], "1.0.0");
        assert_eq!(first.get_or_insert_with(|| report.clone()), &report);
        let query = calls.lines().next().unwrap();
        assert_eq!(query.matches("repository(").count(), repos.len(), "{query}");
        for (i, repo) in repos.iter().enumerate() {
            let (owner, name) = repo.split_once('/').unwrap();
            let field = format!(r#"r{i}: repository(owner: "{owner}", name: "{name}")"#);
            let main = r#"main: ref(qualifiedName: "refs/heads/main") { target { oid } }"#;
            assert!(query.contains(&format!("{field} {{ {main} }}")), "{query}");
        }
        let graphql = calls.matches("api graphql").count();
        counts.push((calls.lines().count() - graphql, graphql));
    });
    assert_eq!(counts[1..], [(0, 1); 6]);
    assert_eq!(counts[0], (24, 13));
    assert_eq!(log.matches("0 of 1 card merges").count(), repos.len());
}

#[test]
fn a_hand_merge_is_counted_on_the_next_pass() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 12);
    let repo = &repos[5];
    let log = minute_passes(&rig, 3, |pass, _, calls| {
        if pass == 1 {
            let mut heads = [10; 12];
            heads[5] = 11;
            forge.answer("tips", tips(&heads));
            forge.history_for(
                repo,
                "",
                &sha(9),
                line(&merges(10, &["card/one"]), &sha(10)),
                None,
            );
            forge.answer(
                &format!(
                    "repos/{repo}/actions/runs?head_sha={}&per_page=100",
                    sha(11)
                ),
                json!({"workflow_runs":[]}),
            );
        } else {
            assert_eq!(calls.matches("/actions/workflows/").count(), 1, "{calls}");
            assert!(calls.contains(&runs_path(repo)), "{calls}");
            assert_eq!(
                writes(&rig),
                [format!(
                    "workflow run release.yml -R {repo} --ref main -f sha={} -f version=1.1.0 -f publish_commit=now",
                    sha(11)
                )]
            );
        }
    });
    has_line(&log, "the forge does not show it yet");
}

#[test]
fn a_missing_tip_reads_only_that_row_and_a_refusal_reads_all_twelve() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 12);
    let error = forge.file("tips", "error");
    let log = minute_passes(&rig, 4, |pass, _, calls| {
        assert_eq!(calls.matches("query ReleaseTips").count(), 1, "{calls}");
        let reads = match pass {
            1 | 3 => 12,
            2 => 1,
            _ => 0,
        };
        assert_eq!(calls.matches("api repos/").count(), reads * 2, "{calls}");
        assert_eq!(
            calls.matches("query ReleaseMerges").count(),
            reads,
            "{calls}"
        );
        match pass {
            1 => forge.answer("tips", tips(&[10; 11])),
            2 => {
                assert!(calls.contains(&runs_path(&repos[11])));
                fs::write(&error, "HTTP 403: refused tips").unwrap();
            }
            3 => {
                fs::remove_file(&error).unwrap();
                forge.answer("tips", tips(&[10; 12]));
            }
            _ => {}
        }
    });
    assert!(log.contains("HTTP 403: refused tips"), "{log}");
}

#[test]
fn a_manual_publish_on_unchanged_main_is_seen_at_the_next_full_read_and_stays_in_flight() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 2);
    let repo = &repos[1];
    minute_passes(&rig, 5, |pass, report, calls| match pass {
        1 => {
            let manual = run(801, &format!("1.1.0 publish {}", sha(10)), None, 1);
            forge.answer(&runs_path(repo), json!({"workflow_runs":[manual]}));
        }
        2 => {
            assert_eq!(calls.lines().count(), 1);
            forge.answer("tips", tips(&[10]));
        }
        _ => {
            assert_eq!(
                report["releases"][1]["stands"],
                "waiting for the publish run 801 of 1.1.0"
            );
            let mut reads = calls.lines();
            assert!(reads.next().unwrap().contains("query ReleaseTips"));
            assert_eq!(
                reads.collect::<Vec<_>>(),
                [
                    format!("api {}", runs_path(repo)),
                    format!("api repos/{repo}/git/matching-refs/tags/v --paginate --slurp"),
                ]
            );
            forge.answer("tips", tips(&[10; 2]));
        }
    });
}

#[test]
fn an_agent_exit_five_seconds_into_a_minute_wait_starts_its_successor_at_ten() {
    for refresh in [false, true] {
        let rig = Rig::new();
        drain::hold_workers(&rig);
        idle_rows(&rig, 1);
        let api = serve(&rig, vec![lane("build", &["first", "next"], 1, 0)]);
        tool(&rig.path("bin"), "brew", "exit 1");
        let extra: &[&str] = if refresh {
            &["--refresh-from-brew"]
        } else {
            &[]
        };
        let began = Instant::now();
        let runner = rig.run_with_args(rig.cmd(&api), "60", extra);
        drain::held(&rig, &api);
        calls(&api, LOOP, 1);
        thread::sleep(Duration::from_secs(5));
        assert_eq!(requests(&api, DEMAND).len(), 1);
        let released = Instant::now();
        drain::let_go(&rig);
        calls(&api, "/starts", 2);
        let elapsed = began.elapsed();
        assert!(elapsed >= Duration::from_secs(10), "{elapsed:?}");
        assert!(released.elapsed() < Duration::from_secs(10), "{elapsed:?}");
        assert_eq!(calls(&api, "/claims", 2)[1].json()["card"], "next");
        calls(&api, "/asks", 2);
        runner.stop();
    }
}

#[test]
fn two_agent_exits_before_ten_seconds_share_a_pass_and_a_tip_query() {
    let rig = Rig::new();
    drain::hold_workers(&rig);
    tool(
        &rig.path("bin"),
        "harness",
        &HARNESS.replace("$HOME/let-worker-finish", "let-worker-finish"),
    );
    let (forge, _) = idle_rows(&rig, 1);
    let cards = ["one", "two", "three", "four"];
    let api = serve(&rig, vec![lane("build", &cards, 2, 0)]);
    let counts = || {
        let gh = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
        (
            requests(&api, DEMAND).len(),
            gh.matches("query ReleaseTips").count(),
        )
    };
    let held = |index: usize| {
        let claim = calls(&api, "/claims", index + 1)[index].json();
        assert_eq!(claim["card"], cards[index]);
        let launch = claim["launch"].as_str().unwrap();
        let tree = rig.path(&format!("trees.noindex/build/{launch}"));
        until(|| tree.join("worker-ready").exists().then_some(()));
        (tree, rig.path(&format!("logs/build/{launch}.log")))
    };
    let finish = |(tree, log): (PathBuf, PathBuf)| {
        fs::write(tree.join("let-worker-finish"), "").unwrap();
        let log = fs::File::open(log).unwrap();
        until(|| match log.try_lock() {
            Ok(()) => Some(()),
            Err(fs::TryLockError::WouldBlock) => None,
            Err(fs::TryLockError::Error(error)) => panic!("{error}"),
        });
    };

    let mut command = rig.cmd(&api);
    command.env("CM_TEST_AGAIN_SECONDS", "0");
    let runner = rig.run_with(command, "60");
    calls(&api, LOOP, 1);
    let (one, two) = (held(0), held(1));
    finish(one);
    // Let idle reap the first exit before the second worker finishes.
    thread::sleep(Duration::from_secs(1));
    finish(two);
    assert_eq!(counts(), (1, 1));

    calls(&api, LOOP, 2);
    let (three, four) = (held(2), held(3));
    // Keep both successors alive past the earliest possible third pass.
    thread::sleep(Duration::from_secs(11));
    let after_refill = counts();
    assert_eq!(requests(&api, "/asks").len(), 2);

    // The third exit wakes idle. The fourth, during that pass, must wake the next.
    let tips = forge.hold("tips");
    finish(three);
    tips.entered();
    finish(four);
    tips.release();
    calls(&api, LOOP, 4);
    runner.stop();
    assert_eq!(after_refill, (2, 2));
    assert_eq!(counts(), (4, 4));
}

#[test]
fn settled_rows_recheck_on_changes_errors_and_restart_while_merges_count_every_pass() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 3);
    let settings = fs::read_to_string(rig.path("settings.toml"))
        .unwrap()
        .replace("every = 1", "every = 2");
    rig.settings(&settings);
    forge.history_for(
        &repos[2],
        "",
        &sha(9),
        line(&merges(10, &["card/one"]), &sha(10)),
        None,
    );
    let error = forge.file(&runs_path(&repos[1]), "error");
    let log = minute_passes(&rig, 5, |pass, _, calls| {
        // Only the first row changes. The second fails after its tip moves.
        assert_eq!(
            calls.contains(&runs_path(&repos[0])),
            matches!(pass, 1 | 2),
            "{calls}"
        );
        assert_eq!(
            calls.contains(&runs_path(&repos[1])),
            matches!(pass, 1 | 4 | 5),
            "{calls}"
        );
        assert!(calls.contains(&runs_path(&repos[2])), "{calls}");
        match pass {
            1 => rig.settings(&settings.replacen("every = 2", "every = 3", 1)),
            3 => {
                forge.answer("tips", tips(&[10, 11, 11]));
                fs::write(&error, "HTTP 503: busy").unwrap();
            }
            4 => {
                forge.answer("tips", tips(&[10, 10, 11]));
                fs::remove_file(&error).unwrap();
            }
            _ => {}
        }
    });
    has_line(&log, "HTTP 503: busy");
    assert_eq!(log.matches("1 of 2 card merges").count(), 5, "{log}");
    let log = one_pass(&rig, &serve(&rig, vec![]));
    has_line(&log, "0 of 3 card merges since v1.0.0");
    has_line(&log, "0 of 2 card merges since v1.0.1");
    assert!(writes(&rig).is_empty());
}

#[test]
fn settled_rows_skip_path_counts_but_retry_webhooks_on_each_pass() {
    let rig = Rig::new();
    let (_, repos) = idle_rows(&rig, 3);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &settings
            .replace(
                "[release.tool-01]",
                "[release.tool-01]\nwebhook_file = \"hook-url\"",
            )
            .replace("[release.tool-02]", "[release.tool-02]\npaths = [\"src/\"]"),
    );
    let hook = serve_hook(&rig, vec![], 1);
    let log = minute_passes(&rig, 3, |pass, _, calls| {
        assert_eq!(calls.contains(&runs_path(&repos[0])), pass == 1, "{calls}");
        assert_eq!(calls.contains(&runs_path(&repos[2])), pass == 1, "{calls}");
        if pass == 1 {
            let ended = json!({"repository":repos[1],"ended":[
                {"version":"1.0.1","source":sha(10),"ending":"released","untold":"released"}
            ]});
            fs::write(
                rig.path("state/cm/demo/release.json"),
                json!({"releases":{"tool-01":ended}}).to_string(),
            )
            .unwrap();
        }
        assert_eq!(told(&hook), vec!["released"; pass - 1]);
    });
    has_line(&log, "the webhook was not told, trying again next pass");
    assert_eq!(log.matches("0 of 1 card merges since v1.0.2").count(), 1);
}

#[test]
#[ignore = "measure one pass with artificial forge latency"]
fn idle_release_pass() {
    let rig = Rig::new();
    let (_, repos) = idle_rows(&rig, 12);
    tool(&rig.path("bin"), "gh", &format!("sleep 0.1\n{GH}"));
    let api = serve(&rig, vec![]);
    let log = one_pass(&rig, &api);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert_eq!(calls.lines().count(), 3 * repos.len() + 1);
    assert_eq!(
        log.matches("0 of 1 card merges").count(),
        repos.len(),
        "{log}"
    );
    let pass = log
        .lines()
        .find(|line| line.contains("pass ended"))
        .unwrap();
    eprintln!("{} requests, {pass}", calls.lines().count());
}

#[test]
fn independent_reads_overlap_within_four_slots_and_report_in_order() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 6);
    let mut holds: Vec<_> = repos
        .iter()
        .map(|repo| forge.hold(&runs_path(repo)))
        .collect();
    let tags = forge.hold(&format!("repos/{}/git/matching-refs/tags/v", repos[2]));
    fs::write(forge.file(&runs_path(&repos[1]), "error"), "HTTP 503: busy").unwrap();
    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    for hold in &holds[..4] {
        hold.entered();
    }
    // Let another repository get as far as tags while the first is still
    // reading runs. Neither call frees a slot for a fifth repository.
    holds.remove(2).release();
    tags.entered();
    let calls_file = rig.path("home/gh-calls");
    let started = fs::read_to_string(&calls_file).unwrap();
    assert_eq!(started.lines().count(), 6, "{started}");
    tags.release();
    for hold in holds.into_iter().rev() {
        hold.release();
    }
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    let lines = release_lines(&log);
    assert_eq!(lines.len(), repos.len(), "{log}");
    let calls = fs::read_to_string(calls_file).unwrap();
    for (i, repo) in repos.iter().enumerate() {
        let paths: Vec<_> = calls
            .lines()
            .filter(|line| line.starts_with(&format!("api repos/{repo}/")))
            .collect();
        assert_eq!(paths[0], format!("api {}", runs_path(repo)));
        assert!(lines[i].contains(repo), "{log}");
        if i == 1 {
            assert_eq!(paths.len(), 1);
            assert!(lines[i].contains("HTTP 503: busy"), "{log}");
        } else {
            assert_eq!(
                paths[1],
                format!("api repos/{repo}/git/matching-refs/tags/v --paginate --slurp")
            );
            assert!(
                lines[i].contains(&format!("0 of 1 card merges since v1.0.{i}")),
                "{log}"
            );
        }
    }
}

#[test]
fn idle_histories_overlap_and_report_a_failure_in_order() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 5);
    let first = forge.hold(&history_path(&repos[0]));
    let runs = forge.hold(&runs_path(&repos[1]));
    let second = forge.hold(&history_path(&repos[1]));
    forge.answer(
        &history_path(&repos[1]),
        json!({"data":{"repository":{"main":null}}}),
    );

    // The revert and the merge it cancels straddle the page boundary.
    let mut revert = line(&[(sha(12), "undo")], &sha(11));
    revert[0]["message"] = json!(format!("Undo\n\nThis reverts commit {}.", sha(11)));
    forge.history_for(&repos[2], "", &sha(9), revert, Some("older"));
    forge.history_for(
        &repos[2],
        "-older",
        &sha(9),
        line(&merges(10, &["card/one"]), &sha(10)),
        None,
    );

    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    first.entered();
    runs.release();
    second.entered();
    second.release();
    let file = rig.path("home/gh-calls");
    let started = until(|| {
        let calls = fs::read_to_string(&file).unwrap();
        (calls.lines().count() >= 13).then_some(calls)
    });
    assert_eq!(started.lines().count(), 13, "{started}");
    assert!(!started.contains(&runs_path(&repos[4])), "{started}");
    assert!(!started.contains("cursor=older"), "{started}");
    first.release();
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    let lines = release_lines(&log);
    assert_eq!(lines.len(), repos.len(), "{log}");
    for (i, repo) in repos.iter().enumerate() {
        assert!(lines[i].contains(repo), "{log}");
        if i == 1 {
            assert!(lines[i].contains("the repository has no main"), "{log}");
        } else {
            assert!(
                lines[i].contains(&format!("0 of 1 card merges since v1.0.{i}")),
                "{log}"
            );
        }
    }
    let calls = fs::read_to_string(file).unwrap();
    assert_eq!(calls.lines().count(), 3 * repos.len() + 2, "{calls}");
    assert!(calls.contains("cursor=older"), "{calls}");
}

#[test]
fn a_new_tag_while_queued_leaves_too_few_merges_to_dispatch() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 2);
    let repo = &repos[1];
    let head = sha(11);
    forge.history_for(
        repo,
        "",
        &sha(9),
        line(&merges(10, &["card/one"]), &sha(10)),
        None,
    );
    let first = forge.hold(&history_path(&repos[0]));
    let queued = forge.hold(&history_path(repo));
    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    first.entered();
    queued.entered();
    // The queued query names the old tag. The new one includes the merge.
    let tags = format!("repos/{repo}/git/matching-refs/tags/v");
    forge.answer(
        &tags,
        json!([[{"ref":"refs/tags/v1.0.2","object":{"sha":head,"type":"commit"}}]]),
    );
    queued.release();
    first.release();
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    has_line(
        &log,
        &format!("{repo}: 0 of 1 card merges since v1.0.2 (source {head})"),
    );
    assert!(writes(&rig).is_empty(), "{log}");
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    let reads: Vec<_> = calls
        .lines()
        .filter(|call| !call.contains("query ReleaseTips") && call.contains("tool-01"))
        .collect();
    assert_eq!(reads.len(), 6, "{calls}");
    for (round, tag) in reads.as_chunks::<3>().0.iter().zip([sha(10), head]) {
        assert_eq!(round[0], format!("api {}", runs_path(repo)));
        assert_eq!(round[1], format!("api {tags} --paginate --slurp"));
        assert!(round[2].contains(&format!("tag={tag}")), "{calls}");
    }
}

#[test]
fn a_hold_and_a_manual_publish_stop_before_history() {
    let rig = Rig::new();
    let (forge, repos) = idle_rows(&rig, 4);
    let publish = run(801, &format!("1.0.3 publish {}", sha(12)), None, 1);
    forge.answer(&runs_path(&repos[2]), json!({"workflow_runs":[publish]}));

    // The last release's publish is still listed, but its attempt ended.
    let publish = run(
        802,
        &format!("1.0.3 publish {}", sha(10)),
        Some("success"),
        1,
    );
    forge.answer(&runs_path(&repos[3]), json!({"workflow_runs":[publish]}));
    let dir = rig.path("state/cm/demo");
    create(&dir);
    let held = json!({"repository":repos[1],"ended":[],"held":{
        "after":"1.0.1","source":sha(11),"run":800,"card":"review-bump"
    }});
    let released = json!({"repository":repos[3],"ended":[
        {"version":"1.0.3","source":sha(10),"ending":"released"}
    ]});
    fs::write(
        dir.join("release.json"),
        json!({"releases":{"tool-01":held, "tool-03":released}}).to_string(),
    )
    .unwrap();
    let first = forge.hold(&history_path(&repos[0]));
    let last = forge.hold(&history_path(&repos[3]));
    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    first.entered();
    last.entered();
    last.release();
    first.release();
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    has_line(&log, "no release after 1.0.1");
    has_line(&log, "waiting for the publish run 801 of 1.0.3");
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    has_line(&log, "0 of 1 card merges since v1.0.3");
    assert_eq!(calls.matches("query ReleaseMerges").count(), 2, "{calls}");
    assert!(!calls.contains("name=tool-01"), "{calls}");
    assert!(!calls.contains("name=tool-02"), "{calls}");
}

#[test]
fn a_publish_started_while_queued_is_not_dispatched_again() {
    let (rig, forge, source) = counted(6, &SIX);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        r#"{settings}
[release.before]
repository = "{OTHER}"
workflow = "release.yml"
tag_prefix = "v"
every = 1
card_prefix = "card/"
jobs = ["build"]
"#
    ));
    forge.answer(
        &runs_path(OTHER),
        json!({"workflow_runs":[publish_run(800, &source, None)]}),
    );
    forge.answer(
        &format!("repos/{OTHER}/git/matching-refs/tags/v"),
        json!([[{"ref":"refs/tags/v0.122.0","object":{"sha":sha(9),"type":"commit"}}]]),
    );
    let first = forge.hold(&runs_path(OTHER));
    let tags = forge.hold(&format!("repos/{REPO}/git/matching-refs/tags/v"));
    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    first.entered();
    // The second row has already read its runs. A person now starts the
    // same workflow the loop would have dispatched from that list.
    tags.entered();
    forge.runs(&[publish_run(802, &source, None)]);
    tags.release();
    first.release();
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    assert!(writes(&rig).is_empty(), "{log}");
    has_line(
        &log,
        &format!("{REPO}: waiting for the publish run 802 of 0.123.0"),
    );
}

#[test]
fn an_interrupt_during_the_tip_query_starts_no_release() {
    let (rig, forge, _) = counted(1, &["card/demo/a"]);
    let tips = forge.hold("tips");
    let api = serve(&rig, vec![]);
    let runner = rig.run(&api, "60");
    tips.entered();
    runner.signal("INT");
    tips.release();
    runner.finish();
    assert!(!rig.path("home/gh-order").exists());
    assert!(writes(&rig).is_empty());
}

#[test]
fn a_signal_during_overlapping_reads_starts_no_release() {
    let tags = format!("repos/{OTHER}/git/matching-refs/tags/cm-ci-");
    let history = history_path(OTHER);
    for (signal, path) in [
        ("TERM", &tags),
        ("INT", &tags),
        ("TERM", &history),
        ("INT", &history),
    ] {
        let (rig, forge, _) = counted(6, &SIX);
        pair(&rig, OTHER, None);
        pair_tags(&forge, OTHER, "0.1.2", "0.4.2", &sha(10));
        forge.history_for(OTHER, "", &sha(9), line(&merges(100, &SIX), &sha(10)), None);
        ci_floor(&forge, OTHER, &sha(106), "minor");
        let first = forge.hold(&runs_path(REPO));
        let second = forge.hold(path);
        let api = serve(&rig, vec![]);
        let runner = start(&rig, &api);
        first.entered();
        second.entered();
        runner.signal(signal);
        second.release();
        first.release();
        let log = text(&runner.finish()).1;
        assert!(writes(&rig).is_empty(), "{signal}: {log}");
        assert!(!rig.path("state/cm/demo/release.json").exists(), "{log}");
        assert_eq!(log.contains("cm run: drained"), signal == "TERM", "{log}");
        passes(&rig, &api, 1);
        assert_eq!(writes(&rig).len(), 2);
    }
}

/// The reads that lead to a release take a while, and a drain can begin during any of them.
#[test]
fn a_drain_that_begins_during_a_read_cuts_nothing() {
    let (rig, forge, head) = counted(1, &["card/demo/a"]);
    let api = serve(&rig, vec![]);
    let floor = format!("repos/{REPO}/actions/runs?head_sha={head}&per_page=100");
    let hold = forge.hold(&floor);
    let runner = start(&rig, &api);
    hold.terminate(&runner);
    let log = text(&runner.finish()).1;
    assert_eq!(writes(&rig), Vec::<String>::new(), "{log}");
    assert!(log.contains("cm run: drained"), "{log}");
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
}

/// A drain begins no release however many cards landed, and the next loop does.
#[test]
fn a_drain_cuts_nothing() {
    let (rig, _forge, head) = counted(2, &["card/demo/a"]);
    drain::hold_workers(&rig);
    let api = serve(&rig, vec![lane("build", &["card-1"], 1, 0)]);
    let runner = start(&rig, &api);
    drain::held(&rig, &api);
    drain::drain(&runner, &api);
    configure(&rig, 1);
    drain::more_passes(&api, 3);
    assert_eq!(writes(&rig), Vec::<String>::new());
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
    assert_eq!(writes(&rig), Vec::<String>::new(), "{log}");
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
}

/// The release under way goes on through a drain to its end, and the one due after it waits.
#[test]
fn a_drain_goes_on_with_the_release_in_flight() {
    let rig = Rig::new();
    let (forge, source) = eligible(&rig);
    forge.after().runs(&[publish_run(802, &source, None)]);
    drain::hold_workers(&rig);
    let api = serve(&rig, vec![lane("build", &["card-1"], 1, 0)]);
    let runner = start(&rig, &api);
    drain::held(&rig, &api);
    until(|| (!writes(&rig).is_empty()).then_some(()));
    drain::drain(&runner, &api);
    let lock = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    lock.lock().unwrap();
    let passed = Some("success");
    let (forge, source) = published(&rig, 1, &[("attest", passed), ("publish-image", passed)]);
    configure(&rig, 1);
    let next = sha(21);
    let landed = [
        (next.clone(), "card/demo/next"),
        (source.clone(), "card/demo/z"),
    ];
    forge.history("", &source, line(&landed, &sha(19)), None);
    forge.ci(&next, &[]);
    drop(lock);
    until(|| (!told(&api).is_empty()).then_some(()));
    drain::more_passes(&api, 2);
    let publish = publish_dispatch(&source);
    assert_eq!(writes(&rig), vec![publish]);
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
    assert_eq!(writes(&rig).len(), 1, "{log}");
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig).len(), 2);
}

/// v0.123.0 published from `sha(20)` at `sha(30)`; the tag's run 900 has these jobs.
fn published(rig: &Rig, attempt: u32, jobs: &[(&str, Option<&str>)]) -> (Forge, String) {
    let (forge, source) = eligible(rig);
    let commit = sha(30);
    forge.tags(
        "v",
        &[("v0.122.0", &sha(10)), ("v0.123.0", commit.as_str())],
    );
    forge.tags(
        "chart-",
        &[("chart-1.4.0", &sha(10)), ("chart-1.4.1", commit.as_str())],
    );
    forge.runs(&[publish_run(802, &source, Some("success"))]);
    let concluded = if jobs.iter().any(|(_, c)| c.is_none()) {
        None
    } else {
        Some("failure")
    };
    forge.tag_runs("v0.123.0", &[run(900, "Build", concluded, attempt)]);
    forge.tag_runs("chart-1.4.1", &[]);
    forge.jobs(900, jobs);
    // Main has not moved since the release's source.
    forge.history(
        "",
        &source,
        line(&[(source.clone(), "card/demo/z")], &sha(19)),
        None,
    );
    (forge, source)
}

#[test]
fn a_cancelled_macos_build_beside_passing_listed_jobs_is_ready_and_named() {
    let rig = Rig::new();
    published(
        &rig,
        1,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
            ("macos", Some("cancelled")),
        ],
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 3);
    let line = format!(
        "{REPO}: released v0.123.0 and chart-1.4.1 from {}; not passed, not required: macos cancelled",
        sha(20)
    );
    has_line(&log, &line);
    assert_eq!(told(&api), vec![line]);
    assert_eq!(writes(&rig), Vec::<String>::new());
    has_line(&log, "0 of 6 card merges since v0.123.0");
    // A restarted loop does not tell it again.
    passes(&rig, &api, 1);
    assert_eq!(told(&api).len(), 1);
}

#[test]
fn an_attestation_failing_three_times_is_rerun_twice_then_failed() {
    let rig = Rig::new();
    let red = [
        ("attest", Some("failure")),
        ("publish-image", Some("success")),
    ];
    let (forge, source) = published(&rig, 1, &red);
    let second = forge.after();
    second.tag_runs("v0.123.0", &[run(900, "Build", Some("failure"), 2)]);
    // The fourth attempt would pass; no third re-run reaches it.
    let third = second.after();
    third.tag_runs("v0.123.0", &[run(900, "Build", Some("failure"), 3)]);
    third.after().jobs(
        900,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 5);
    let rerun = format!("run rerun 900 -R {REPO} --failed");
    assert_eq!(writes(&rig), vec![rerun.clone(), rerun]);
    has_line(
        &log,
        "re-ran the failed jobs of run 900 after attempt 1: attest",
    );
    has_line(
        &log,
        "re-ran the failed jobs of run 900 after attempt 2: attest",
    );
    let failed = format!(
        "{REPO}: the release of 0.123.0 from {source} failed: attest still failed in run 900 after 3 attempts"
    );
    has_line(&log, &failed);
    assert_eq!(told(&api), vec![failed]);
}

#[test]
fn a_rerun_the_forge_has_not_shown_is_not_made_again() {
    let rig = Rig::new();
    published(
        &rig,
        1,
        &[
            ("attest", Some("failure")),
            ("publish-image", Some("success")),
        ],
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 3);
    assert_eq!(
        writes(&rig),
        vec![format!("run rerun 900 -R {REPO} --failed")]
    );
    has_line(
        &log,
        "made the re-run of run 900 after attempt 1 of 0.123.0 from",
    );
}

#[test]
fn a_failure_holds_until_main_moves_past_its_source() {
    let rig = Rig::new();
    let (forge, source) = eligible(&rig);
    forge.runs(&[publish_run(801, &source, Some("failure"))]);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    let failed = format!(
        "{REPO}: the release of 0.123.0 from {source} failed: the publish run 801 ended failure"
    );
    has_line(&log, &failed);
    has_line(&log, "nothing more until main moves past it");
    assert_eq!(writes(&rig), Vec::<String>::new());

    // A dependency bump lands: main has moved, and the six cards still stand.
    let head = sha(21);
    let mut nodes = line(&[(head.clone(), "dependabot/cargo/serde")], &source);
    nodes.extend(line(&[(source.clone(), "card/demo/z")], &sha(19)));
    nodes.extend(line(&merges(14, &SIX[..5]), &sha(10)));
    forge.history("", &sha(9), nodes, None);
    forge.ci(&head, &[]);
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)], "{log}");
    assert_eq!(told(&api), vec![failed]);
}

/// Main moved to `sha(21)` by a dependency bump above the six cards of `counted`.
fn moved(forge: &Forge) -> String {
    let head = sha(21);
    let mut nodes = line(&[(head.clone(), "dependabot/cargo/serde")], &sha(106));
    nodes.extend(line(&merges(100, &SIX), &sha(10)));
    nodes.extend(line(&[(sha(10), "card/demo/released")], &sha(9)));
    forge.history("", &sha(9), nodes, None);
    forge.ci(&head, &[]);
    head
}

#[test]
fn a_refused_publish_is_told_and_holds_until_main_moves_even_across_a_restart() {
    let (rig, forge, head) = counted(6, &SIX);
    configure_with(&rig, 6, "webhook_file = \"hook-url\"\ntell = \"failures\"");
    fs::write(
        forge.0.join("write-error"),
        "could not create workflow dispatch event: HTTP 422: Unexpected inputs provided",
    )
    .unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    let failed = format!(
        "{REPO}: the release of 0.123.0 from {head} failed: the forge refused the publish \
         dispatch: "
    );
    has_line(&log, &failed);
    has_line(&log, "nothing more until main moves past it");
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
    let notices = told(&api);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].starts_with(&failed) && notices[0].contains("HTTP 422"));

    fs::remove_file(forge.0.join("write-error")).unwrap();
    let head = moved(&forge);
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig)[1..], [publish_dispatch(&head)]);
}

#[test]
fn a_rate_limited_write_is_retried_without_a_notice() {
    for error in [
        "HTTP 429: too many requests",
        "HTTP 403: API rate limit exceeded",
    ] {
        let (rig, forge, head) = counted(6, &SIX);
        fs::write(forge.0.join("write-error"), error).unwrap();
        let api = serve(&rig, vec![]);
        passes(&rig, &api, 2);
        let made = writes(&rig);
        assert!(made.len() >= 2, "{error}: {made:?}");
        assert_eq!(made, vec![publish_dispatch(&head); made.len()], "{error}");
        assert_eq!(told(&api), Vec::<String>::new(), "{error}");
    }
}

/// `release.json`'s pending write, made `ago` seconds earlier.
fn backdate(rig: &Rig, ago: u64) {
    let path = rig.path("state/cm/demo/release.json");
    let mut kept: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let at = kept["releases"]["dekopon"]["pending"]["at"]
        .as_u64()
        .unwrap();
    kept["releases"]["dekopon"]["pending"]["at"] = json!(at - ago);
    fs::write(&path, kept.to_string()).unwrap();
}

#[test]
fn a_dispatch_with_no_clear_answer_waits_for_the_forge_then_fails() {
    let (rig, forge, head) = counted(6, &SIX);
    fs::write(forge.0.join("write-error"), "HTTP 502: Bad Gateway").unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(&log, "the publish dispatch got no clear answer");
    has_line(&log, "made the publish dispatch of 0.123.0 from");
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);

    backdate(&rig, 31 * 60);
    let log = passes(&rig, &api, 2);
    let failed = format!(
        "{REPO}: the release of 0.123.0 from {head} failed: the publish dispatch got no clear \
         answer, and the forge did not show it in 31 minutes"
    );
    has_line(&log, &failed);
    has_line(&log, "nothing more until main moves past it");
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
    assert_eq!(told(&api), vec![failed]);
}

#[test]
fn a_loop_restarted_before_the_forge_shows_a_write_does_not_make_it_again() {
    // A publish and a re-run, each made and never shown.
    let cases: Vec<(Rig, Vec<String>)> = vec![
        {
            let (rig, _forge, head) = counted(6, &SIX);
            (rig, vec![publish_dispatch(&head)])
        },
        {
            let rig = Rig::new();
            published(
                &rig,
                1,
                &[
                    ("attest", Some("failure")),
                    ("publish-image", Some("success")),
                ],
            );
            (rig, vec![format!("run rerun 900 -R {REPO} --failed")])
        },
    ];
    for (rig, once) in cases {
        let api = serve(&rig, vec![]);
        passes(&rig, &api, 1);
        let log = passes(&rig, &api, 2);
        has_line(&log, "and the forge does not show it yet");
        assert_eq!(writes(&rig), once);
    }
}

#[test]
fn a_refused_rerun_fails_the_release() {
    let rig = Rig::new();
    let (forge, source) = published(
        &rig,
        1,
        &[
            ("attest", Some("failure")),
            ("publish-image", Some("success")),
            ("macos", Some("cancelled")),
        ],
    );
    fs::write(
        forge.0.join("write-error"),
        "HTTP 403: run cannot be rerun; its workflow file may be broken",
    )
    .unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 3);
    let failed = format!(
        "{REPO}: the release of 0.123.0 from {source} failed: the forge refused the re-run of \
         run 900 after attempt 1: "
    );
    has_line(&log, &failed);
    assert_eq!(
        writes(&rig),
        vec![format!("run rerun 900 -R {REPO} --failed")]
    );
    assert_eq!(told(&api).len(), 1);
}

#[test]
fn a_red_listed_job_names_the_other_jobs_that_did_not_pass() {
    let rig = Rig::new();
    let (_forge, source) = published(
        &rig,
        3,
        &[
            ("attest", Some("failure")),
            ("publish-image", Some("success")),
            ("macos", Some("cancelled")),
        ],
    );
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 2);
    assert_eq!(
        told(&api),
        vec![format!(
            "{REPO}: the release of 0.123.0 from {source} failed: attest still failed in run 900 \
             after 3 attempts; not passed, not required: macos cancelled"
        )]
    );
}

#[test]
fn a_tag_at_another_commit_fails_it_through_an_annotated_tag() {
    let rig = Rig::new();
    let (forge, source) = published(
        &rig,
        1,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    let annotated = sha(40);
    forge.answer(
        &format!("repos/{REPO}/git/matching-refs/tags/v"),
        json!([[
            {"ref": "refs/tags/v0.122.0", "object": {"sha": sha(10), "type": "commit"}},
            {"ref": "refs/tags/v0.123.0", "object": {"sha": annotated, "type": "tag"}},
        ]]),
    );
    forge.answer(
        &format!("repos/{REPO}/git/tags/{annotated}"),
        json!({"object": {"sha": sha(31), "type": "commit"}}),
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(
        &log,
        &format!(
            "{REPO}: the release of 0.123.0 from {source} failed: chart-1.4.1 is at {}, not at v0.123.0's commit {}",
            sha(30),
            sha(31)
        ),
    );
}

#[test]
fn a_listed_job_that_never_ran_fails_it() {
    let rig = Rig::new();
    let (_forge, source) = published(&rig, 1, &[("attest", Some("success"))]);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(
        &log,
        &format!(
            "{REPO}: the release of 0.123.0 from {source} failed: no run for the tags had a job \
             named publish-image"
        ),
    );
}

#[test]
fn a_webhook_that_refuses_is_told_again_next_pass_and_then_not_again() {
    let rig = Rig::new();
    published(
        &rig,
        1,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    let api = serve_hook(&rig, vec![], 1);
    let log = passes(&rig, &api, 3);
    has_line(&log, "the webhook was not told, trying again next pass");
    passes(&rig, &api, 1);
    let posts = told(&api);
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert_eq!(posts[0], posts[1]);
    assert!(!log.contains("hook-url") && !log.contains(&format!("{}/hook", api.url)));
}

#[test]
fn no_webhook_file_logs_the_release_and_posts_nothing() {
    let rig = Rig::new();
    published(
        &rig,
        1,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    configure_with(&rig, 6, "");
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    has_line(&log, &format!("{REPO}: released v0.123.0 and chart-1.4.1"));
    assert_eq!(told(&api), Vec::<String>::new());
}

#[test]
fn every_is_read_again_on_each_pass() {
    let (rig, _forge, head) = counted(7, &SIX);
    let api = serve(&rig, vec![]);
    let runner = start(&rig, &api);
    let before = requests(&api, DEMAND).len();
    calls(&api, DEMAND, before + 2);
    assert_eq!(writes(&rig), Vec::<String>::new());
    configure(&rig, 6);
    let now = requests(&api, DEMAND).len();
    calls(&api, DEMAND, now + 2);
    let log = text(&runner.stop()).1;
    has_line(&log, "6 of 7 card merges");
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
}

// Change the files at demand, after this pass has read them and renewed tokens.
// Only the next pass sees the damage. Keep the same process through the repair.
fn reload_after_damage(file: &str, broken: &str, diagnostic: &str) {
    let (rig, _forge, head) = counted(7, &SIX);
    let state = rig.basic(vec![]);
    let settings = rig.path("settings.toml");
    let valid = fs::read_to_string(&settings)
        .unwrap()
        .replace("every = 7", "every = 6");
    let path = rig.path(file);
    let damaged = if path == settings {
        valid.replace("every = 6", broken)
    } else {
        broken.to_owned()
    };
    let token = rig.path("tokens/demo/build.jwt");
    let demands = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            demands.set(demands.get() + 1);
            match demands.get() {
                1 => {
                    fs::remove_file(&token).unwrap();
                    fs::write(&settings, &valid).unwrap();
                    fs::write(&path, &damaged).unwrap();
                }
                2 => {
                    assert!(token.exists(), "renewal was skipped");
                    assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
                    if path == settings {
                        fs::write(&settings, &valid).unwrap();
                    } else {
                        fs::remove_file(&path).unwrap();
                    }
                }
                _ => {}
            }
        }
        state.answer(req)
    });
    let runner = start(&rig, &api);
    calls(&api, DEMAND, 4);
    let log = text(&runner.stop()).1;
    has_line(&log, "6 of 7 card merges");
    assert!(
        log.contains(diagnostic) && !log.contains("private-value"),
        "{log}"
    );
    // Only an unused journal allows the cut to proceed on the damaged pass.
    let (before, _) = log.split_once("dispatched the publish").unwrap();
    let expected_pass = if file.ends_with("deploy.json") { 2 } else { 3 };
    assert_eq!(before.matches(PASS_LINE).count(), expected_pass, "{log}");
    assert_eq!(writes(&rig), [publish_dispatch(&head)]);
}

#[test]
fn reload_renews_and_recovers_from_invalid_release_settings() {
    reload_after_damage("settings.toml", "every = 'private-value'", "invalid type");
}

#[test]
fn reload_renews_and_recovers_from_broken_deploy_journal_without_a_deploy() {
    reload_after_damage("state/cm/demo/deploy.json", "{", "deploy.json");
}

#[test]
fn reload_renews_and_recovers_from_broken_release_journal() {
    reload_after_damage("state/cm/demo/release.json", "{", "release.json");
}

/// Run 900 failed its first attempt on attest; once re-run, its own read shows attempt 2 in
/// progress while the runs for the tags still list attempt 1 failed.
fn rerun_listed_behind(rig: &Rig) -> (Forge, String) {
    let (forge, source) = published(
        rig,
        1,
        &[
            ("attest", Some("failure")),
            ("publish-image", Some("success")),
        ],
    );
    forge.after().answer(
        &format!("repos/{REPO}/actions/runs/900"),
        run(900, "Build", None, 2),
    );
    (forge, source)
}

#[test]
fn a_missing_tag_cannot_repeat_an_observed_job_retry() {
    for core in [true, false] {
        let rig = Rig::new();
        let (forge, source) = rerun_listed_behind(&rig);
        let api = serve(&rig, vec![]);
        has_line(&passes(&rig, &api, 2), "its own read showed attempt 2");
        omit_tag(&rig, &api, &forge, core);
        let log = one_pass(&rig, &api);
        assert_eq!(writes(&rig), [format!("run rerun 900 -R {REPO} --failed")]);
        has_line(&log, "its own read showed attempt 2");
        assert!(told(&api).is_empty());
        tagged(&forge, &source, "success");
        forge.tag_runs("v0.123.0", &[run(900, "Build", Some("success"), 2)]);
        passes(&rig, &api, 2);
        assert_eq!(kept(&rig)["ended"][0]["ending"], "released");
        assert_eq!(told(&api).len(), 1);
        assert_eq!(writes(&rig).len(), 1);
    }
}

fn omit_tag(rig: &Rig, api: &StandIn, forge: &Forge, core: bool) {
    if core {
        forge.tags("v", &[("v0.122.0", &sha(10))]);
    } else {
        forge.tags("chart-", &[("chart-1.4.0", &sha(10))]);
    }
    one_pass(rig, api);
    forge.tags("v", &[("v0.123.0", &sha(30))]);
    forge.tags("chart-", &[("chart-1.4.1", &sha(30))]);
}

#[test]
fn a_tag_run_listing_behind_a_rerun_waits_and_makes_no_second_write() {
    let rig = Rig::new();
    let (forge, source) = rerun_listed_behind(&rig);
    // Any write past the first would be refused while attempt 2 runs.
    fs::write(
        forge.after().0.join("write-error"),
        "HTTP 403: This workflow is already running",
    )
    .unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 4);
    has_line(
        &log,
        "the runs for the tags list run 900 at attempt 1, and its own read showed attempt 2; \
         waiting for the listing to catch up",
    );
    // A restarted loop keeps the attempt it saw.
    let log = passes(&rig, &api, 2);
    has_line(
        &log,
        "list run 900 at attempt 1, and its own read showed attempt 2",
    );
    let rerun = format!("run rerun 900 -R {REPO} --failed");
    assert_eq!(writes(&rig), vec![rerun.clone()]);
    assert_eq!(told(&api), Vec::<String>::new());

    // The listing catches up: attempt 2 passed.
    forge.tag_runs("v0.123.0", &[run(900, "Build", Some("success"), 2)]);
    forge.jobs(
        900,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    let log = passes(&rig, &api, 2);
    let released = format!("{REPO}: released v0.123.0 and chart-1.4.1 from {source}");
    has_line(&log, &released);
    passes(&rig, &api, 1);
    assert_eq!(told(&api), vec![released]);
    assert_eq!(writes(&rig), vec![rerun]);
}

#[test]
fn a_tag_run_listing_that_stays_behind_gets_exactly_one_rerun() {
    let rig = Rig::new();
    rerun_listed_behind(&rig);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 5);
    assert_eq!(
        writes(&rig),
        vec![format!("run rerun 900 -R {REPO} --failed")]
    );
    assert_eq!(told(&api), Vec::<String>::new());
}

/// What `release.json` keeps.
fn kept(rig: &Rig) -> Value {
    journal(rig, "release")["dekopon"].take()
}

fn journal(rig: &Rig, file: &str) -> Value {
    let text = fs::read_to_string(rig.path(&format!("state/cm/demo/{file}.json"))).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["releases"].take()
}

#[test]
fn the_ci_floor_on_the_head_gives_the_version_and_its_basis_is_kept() {
    for (bump, version) in [
        ("patch", "0.122.1"),
        ("minor", "0.123.0"),
        ("major", "0.123.0"),
    ] {
        let (rig, forge, head) = counted(6, &SIX);
        // The newest successful run with a floor counts: 902 failed, 901 uploaded none.
        forge.ci(
            &head,
            &[
                run(902, "CI", Some("failure"), 1),
                run(901, "Docs", Some("success"), 1),
                run(900, "CI", Some("success"), 1),
            ],
        );
        forge.floor(902, "patch");
        forge.floor(900, bump);
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 2);
        assert_eq!(writes(&rig), vec![dispatch_of(&head, version)], "{bump}");
        let says = match bump {
            "major" => "says major, a minor before 1.0".to_owned(),
            other => format!("says {other}"),
        };
        has_line(
            &log,
            &format!(
                "dispatched the publish of {version} (chart 1.4.1) from {head}; version: the \
                 semver-floor of CI run 900 {says}"
            ),
        );
        assert_eq!(
            kept(&rig)["flight"]["basis"],
            json!({"from": "floor", "bump": bump, "run": 900})
        );
    }
}

#[test]
fn no_floor_from_a_successful_run_is_the_next_minor_recorded_as_the_fallback() {
    let (rig, forge, head) = counted(6, &SIX);
    // A floor from a run that did not succeed is no floor.
    forge.ci(
        &head,
        &[
            run(901, "CI", Some("failure"), 1),
            run(900, "Docs", Some("success"), 1),
        ],
    );
    forge.floor(901, "patch");
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig), vec![publish_dispatch(&head)]);
    let why = format!(
        "no successful run of the 2 on {head} uploaded one (run 900: gh run download -R \
         {REPO}: no artifact matches any of the names or patterns provided)"
    );
    has_line(
        &log,
        &format!("version: the next minor, with no semver-floor: {why}"),
    );
    assert_eq!(
        kept(&rig)["flight"]["basis"],
        json!({"from": "fallback", "why": why})
    );
}

#[test]
fn ci_still_running_on_the_head_holds_the_cut_until_it_ends() {
    let (rig, forge, head) = counted(6, &SIX);
    forge.ci(&head, &[run(900, "CI", None, 1)]);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig), Vec::<String>::new());
    has_line(
        &log,
        &format!("waiting for CI run 900 on {head} before reading its semver-floor"),
    );

    forge.ci(&head, &[run(900, "CI", Some("success"), 1)]);
    forge.floor(900, "patch");
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), vec![dispatch_of(&head, "0.122.1")]);
}

#[test]
fn a_refused_cut_keeps_its_basis_in_the_ended_record() {
    let (rig, forge, head) = counted(6, &SIX);
    fs::write(forge.0.join("write-error"), "HTTP 422: Unexpected inputs").unwrap();
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    let kept = kept(&rig);
    assert_eq!(kept["ended"][0]["source"], head.as_str());
    assert_eq!(kept["ended"][0]["basis"]["from"], "fallback");
    assert_eq!(kept["flight"], Value::Null);
}

/// A rig at v1.4.0 whose head's CI run 900 says major, with an owner card folder in a ledger
/// checkout and a plan token. The API takes any card, after refusing the first `refusals`.
fn major_from_1_0(refusals: usize) -> (Rig, Forge, String, PathBuf, StandIn) {
    let (rig, forge, head) = counted(6, &SIX);
    let ledger = repository(&rig.path("ledger"), &[("cards/README", "cards\n")]);
    token(&rig.path("tokens"), "demo", "plan", None);
    let owner_cards = ledger.join("cards");
    configure_with(
        &rig,
        6,
        &format!(
            "webhook_file = \"hook-url\"\nowner_cards = \"{}\"",
            owner_cards.display()
        ),
    );
    forge.tags("v", &[("v1.3.0", &sha(1)), ("v1.4.0", &sha(10))]);
    forge.ci(&head, &[run(900, "CI", Some("success"), 1)]);
    forge.floor(900, "major");
    let state = rig.basic(vec![]);
    let refused = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.method == "PUT" && req.path.starts_with("/v1/epochs/demo/cards/") {
            if refused.get() < refusals {
                refused.set(refused.get() + 1);
                return (503, json!({"error": "unavailable"}).to_string());
            }
            let card = req.path.rsplit('/').next().unwrap();
            let written = json!({"repeated": false, "receipt": {"kind": "created", "card": card},
                "opened": []});
            return (200, written.to_string());
        }
        state.answer(req)
    });
    (rig, forge, head, owner_cards, api)
}

const OWNER_CARD: &str = "release-dekopon-after-1.4.0-is-major";

#[test]
fn a_major_floor_from_1_0_cuts_nothing_and_files_one_owner_card() {
    let (rig, forge, head, _, api) = major_from_1_0(0);
    let log = passes(&rig, &api, 3);
    assert_eq!(writes(&rig), Vec::<String>::new());
    let card = OWNER_CARD;
    let created = requests(&api, &format!("/v1/epochs/demo/cards/{card}"));
    assert_eq!(created.len(), 1, "{log}");
    assert_eq!(created[0].json()["lane"], "disputes");
    let file = sh(
        &rig.path("ledger/origin.git"),
        &["show", &format!("main:cards/{card}.md")],
    );
    let header = format!("+++\nname = \"cmrn:demo:card/{card}\"\nrelies_on = []\n");
    assert!(file.starts_with(&header), "{file}");
    assert!(file.contains("classes = [\"owner-question\"]"), "{file}");
    assert!(file.contains(&head) && file.contains("v1.4.0"), "{file}");
    has_line(
        &log,
        &format!(
            "no release after 1.4.0 from {head}: the semver-floor of CI run 900 says major, and \
             from 1.0 on that version is the owner's call"
        ),
    );
    has_line(&log, &format!("; owner card {card}"));
    assert_eq!(kept(&rig)["held"]["card"], card);

    // The owner tags a release by hand at the head: the loop counts from it again.
    forge.tags("v", &[("v1.4.0", &sha(10)), ("v2.0.0", &head)]);
    let log = passes(&rig, &api, 1);
    has_line(&log, "0 of 6 card merges since v2.0.0");
    assert_eq!(kept(&rig)["held"], Value::Null);
    assert_eq!(writes(&rig), Vec::<String>::new());
}

#[test]
fn an_owner_card_filed_again_after_a_refusal_keeps_the_file_it_wrote() {
    let (rig, _forge, _head, owner_cards, api) = major_from_1_0(1);
    let log = passes(&rig, &api, 3);
    has_line(&log, "was not filed, trying again next pass");
    let created = requests(&api, &format!("/v1/epochs/demo/cards/{OWNER_CARD}"));
    assert_eq!(created.len(), 2, "{log}");
    assert_eq!(kept(&rig)["held"]["card"], OWNER_CARD);
    let file = fs::read_to_string(owner_cards.join(format!("{OWNER_CARD}.md"))).unwrap();
    assert!(file.contains("classes = [\"owner-question\"]"), "{file}");
}

#[test]
fn a_file_already_at_the_owner_cards_path_is_left_as_it_is() {
    let (rig, _forge, _head, owner_cards, api) = major_from_1_0(0);
    let file = owner_cards.join(format!("{OWNER_CARD}.md"));
    fs::write(&file, "a draft of the owner's own\n").unwrap();
    let log = passes(&rig, &api, 2);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "a draft of the owner's own\n"
    );
    has_line(&log, "is already there with other content; left as it is");
    assert!(requests(&api, &format!("/v1/epochs/demo/cards/{OWNER_CARD}")).is_empty());
    assert_eq!(kept(&rig)["held"]["card"], Value::Null);
    assert_eq!(writes(&rig), Vec::<String>::new());
}

#[test]
fn a_held_release_adopts_no_publish_and_holds_until_a_newer_tag() {
    let (rig, forge, head, _, api) = major_from_1_0(0);
    passes(&rig, &api, 1);
    assert_eq!(kept(&rig)["held"]["after"], "1.4.0");
    // A publish of the next patch of the held source, run by hand, succeeded.
    forge.runs(&[run(
        801,
        &format!("Release v1.4.1 publish {head}"),
        Some("success"),
        1,
    )]);
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig), Vec::<String>::new(), "{log}");
    has_line(&log, &format!("no release after 1.4.0 from {head}"));
    assert_eq!(kept(&rig)["held"]["after"], "1.4.0");

    // An older newest tag, v1.4.0 deleted, is no newer release: the hold stands.
    forge.runs(&[]);
    forge.tags("v", &[("v1.3.0", &sha(1))]);
    let log = passes(&rig, &api, 1);
    has_line(&log, &format!("no release after 1.4.0 from {head}"));
    assert_eq!(kept(&rig)["held"]["after"], "1.4.0");
    assert_eq!(writes(&rig), Vec::<String>::new());
}

#[test]
fn a_refused_floor_download_is_read_again_not_taken_as_missing() {
    let (rig, forge, head) = counted(6, &SIX);
    forge.ci(&head, &[run(900, "CI", Some("success"), 1)]);
    forge.floor(900, "patch");
    let refused = forge.0.join("floor-900.error");
    fs::write(&refused, "HTTP 403: Resource not accessible by integration").unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig), Vec::<String>::new(), "{log}");
    has_line(
        &log,
        "the forge refused the semver-floor of CI run 900, reading it again next pass",
    );

    fs::remove_file(&refused).unwrap();
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), vec![dispatch_of(&head, "0.122.1")]);
}

#[test]
fn a_row_held_for_a_major_floor_goes_on_once_it_sets_a_bump() {
    let (rig, _forge, head, _, api) = major_from_1_0(0);
    passes(&rig, &api, 1);
    assert_eq!(kept(&rig)["held"]["after"], "1.4.0");
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace("every = 6", "every = 6\nbump = \"minor\""));
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), [dispatch_of(&head, "1.5.0")]);
    assert_eq!(kept(&rig)["held"], Value::Null);
}

/// Neither has a floor of its own to be told apart by, and neither needs one.
#[test]
fn two_rows_of_one_repository_that_set_a_bump_share_no_floor() {
    let (rig, forge, head) = counted(6, &SIX);
    pair(&rig, REPO, None);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &text
            .replace("floor = \"ci-floor\"", "bump = \"patch\"")
            .replace("every = 6", "every = 6\nbump = \"minor\""),
    );
    pair_tags(&forge, REPO, "0.1.2", "0.4.2", &sha(10));
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    let cut = |workflow: &str, version: &str| {
        format!(
            "workflow run {workflow} -R {REPO} --ref main -f sha={head} -f version={version} \
             -f publish_commit=now"
        )
    };
    assert_eq!(
        writes(&rig),
        [cut("release.yml", "0.2.0"), cut("ci.yml", "0.4.3")]
    );
}

#[test]
fn boot_refuses_a_bump_beside_a_floor_and_words_that_bump_and_tell_do_not_take() {
    let (rig, _, _) = counted(6, &SIX);
    let api = serve(&rig, vec![]);
    for (keys, says) in [
        (
            "bump = \"minor\"\nfloor = \"semver-floor\"",
            "[release.dekopon]: bump and floor each say what the version goes by: keep bump to cut \
             at once with that bump, or floor to wait for CI's",
        ),
        (
            "bump = \"major\"",
            "unknown variant `major`, expected `patch` or `minor`",
        ),
        (
            "tell = \"all\"",
            "unknown variant `all`, expected `failures`",
        ),
    ] {
        configure_with(&rig, 6, keys);
        let why = boot_error(&rig, &api);
        assert!(why.contains(says), "{why}");
    }
}

const OTHER: &str = "example-org/other";

fn pair(rig: &Rig, second: &str, cards: Option<&Path>) {
    let first = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let (base, _) = first.split_once("[release.dekopon]").unwrap();
    let owner = cards
        .map(|p| format!("owner_cards = {p:?}"))
        .unwrap_or_default();
    rig.settings(&format!(
        r#"{base}
[release.cm]
repository = "{REPO}"
workflow = "release.yml"
tag_prefix = "cm-"
every = 6
card_prefix = "card/"
jobs = ["build"]
{owner}

[release.cm-ci]
repository = "{second}"
workflow = "ci.yml"
tag_prefix = "cm-ci-"
floor = "ci-floor"
every = 5
card_prefix = "card/"
jobs = ["build"]
{owner}
"#
    ));
}

fn pair_tags(forge: &Forge, second: &str, version: &str, ci_version: &str, ci_tag: &str) {
    // The forge's prefix search for cm- also returns cm-ci-.
    forge.tags(
        "cm-",
        &[
            (&format!("cm-{version}"), &sha(10)),
            (&format!("cm-ci-{ci_version}"), ci_tag),
        ],
    );
    forge.answer(&format!("repos/{second}/git/matching-refs/tags/cm-ci-"),
        json!([[{"ref":format!("refs/tags/cm-ci-{ci_version}"),"object":{"sha":ci_tag,"type":"commit"}}]]));
    forge.answer(
        &format!(
            "repos/{second}/actions/workflows/ci.yml/runs?event=workflow_dispatch&per_page=50"
        ),
        json!({"workflow_runs":[]}),
    );
}

/// The first dispatch makes the second workflow's publish visible. A second
/// asset of the same repository must see it. So must a pending dispatch in
/// another repository, whose absence would otherwise end the attempt.
#[test]
fn a_second_asset_and_a_pending_dispatch_read_at_their_turn() {
    for second in [REPO.to_ascii_uppercase().as_str(), OTHER] {
        let (rig, forge, head) = counted(6, &SIX);
        pair(&rig, second, None);
        pair_tags(&forge, second, "0.1.2", "0.4.2", &sha(10));
        if second == OTHER {
            let dir = rig.path("state/cm/demo");
            create(&dir);
            let kept = json!({"repository":second,"ended":[],"pending":{
                "write":{"dispatch":"publish"},"version":"0.4.3","source":head,"at":1
            }});
            fs::write(
                dir.join("release.json"),
                json!({"releases":{"cm-ci":kept}}).to_string(),
            )
            .unwrap();
        }
        let publish = run(811, &format!("0.4.3 publish {head}"), None, 1);
        let path = format!(
            "repos/{second}/actions/workflows/ci.yml/runs?event=workflow_dispatch&per_page=50"
        );
        forge
            .after()
            .answer(&path, json!({"workflow_runs":[publish]}));
        let api = serve(&rig, vec![]);
        let log = one_pass(&rig, &api);
        has_line(
            &log,
            &format!("{second}: waiting for the publish run 811 of 0.4.3"),
        );
        let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
        let query = calls.lines().next().unwrap();
        assert_eq!(
            query.matches("repository(").count(),
            if second == OTHER { 2 } else { 1 }
        );
        let (before, _) = calls.split_once("workflow run release.yml").unwrap();
        assert!(!before.contains(&path), "{calls}");
        assert_eq!(writes(&rig).len(), 1);
    }
}

fn ci_floor(forge: &Forge, second: &str, head: &str, bump: &str) {
    forge.answer(
        &format!("repos/{second}/actions/runs?head_sha={head}&per_page=100"),
        json!({"workflow_runs":[run(900, "CI", Some("success"), 1)]}),
    );
    fs::write(
        forge.0.join("ci-floor-900.json"),
        json!({"bump": bump}).to_string(),
    )
    .unwrap();
}

#[test]
fn independent_counts_and_floors_in_one_or_two_repositories() {
    for second in [REPO, OTHER] {
        let (rig, forge, head) = counted(6, &SIX);
        pair(&rig, second, None);
        let base = if second == REPO { 102 } else { 202 };
        let ci_tag = sha(base);
        pair_tags(&forge, second, "0.1.2", "0.4.2", &ci_tag);
        if second == OTHER {
            forge.history_for(
                OTHER,
                "",
                &sha(201),
                line(&merges(202, &SIX[..3]), &ci_tag),
                None,
            );
        }
        forge.ci(&head, &[run(900, "CI", Some("success"), 1)]);
        forge.floor(900, "patch");
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 1);
        let count = if second == REPO { 4 } else { 3 };
        has_line(
            &log,
            &format!("{second}: {count} of 5 card merges since cm-ci-0.4.2"),
        );
        let first = format!(
            "workflow run release.yml -R {REPO} --ref main -f sha={head} -f version=0.1.3 -f publish_commit=now"
        );
        assert_eq!(writes(&rig).as_slice(), std::slice::from_ref(&first));
        let flight = journal(&rig, "release")["cm"].clone();

        let next = sha(base + 5);
        forge.history_for(
            second,
            "",
            &sha(base - 1),
            line(&merges(base, &SIX[..5]), &ci_tag),
            None,
        );
        ci_floor(&forge, second, &next, "minor");
        let log = passes(&rig, &api, 2);
        has_line(&log, "ci-floor of CI run 900 says minor");
        assert_eq!(
            writes(&rig),
            [
                first,
                format!(
                    "workflow run ci.yml -R {second} --ref main -f sha={next} -f version=0.5.0 -f publish_commit=now"
                )
            ]
        );
        let state = journal(&rig, "release");
        assert_eq!(state["cm"], flight);
        assert_eq!(state["cm"]["flight"]["source"], head);
        assert_eq!(state["cm-ci"]["flight"]["source"], next);
        assert_eq!(state["cm-ci"]["flight"]["version"], "0.5.0");
        assert_eq!(state["cm-ci"]["flight"]["basis"]["bump"], "minor");

        // Finish both attempts through their own workflows and tags.
        let cuts = [
            (REPO, "release.yml", "cm-", "0.1.3", &head, 801),
            (second, "ci.yml", "cm-ci-", "0.5.0", &next, 811),
        ];
        let expected = writes(&rig);
        for (repo, workflow, prefix, version, source, id) in cuts {
            let path = format!(
                "repos/{repo}/actions/workflows/{workflow}/runs?event=workflow_dispatch&per_page=50"
            );
            let tag = format!("{prefix}{version}");
            let publish = run(
                id + 1,
                &format!("{version} publish {source}"),
                Some("success"),
                1,
            );
            forge.answer(&path, json!({"workflow_runs":[publish]}));
            forge.answer(&format!("repos/{repo}/git/matching-refs/tags/{prefix}"),
                json!([[{"ref":format!("refs/tags/{tag}"),"object":{"sha":source,"type":"commit"}}]]));
            forge.answer(
                &format!("repos/{repo}/actions/runs?branch={tag}&per_page=100"),
                json!({"workflow_runs":[run(id + 2, "build", Some("success"), 1)]}),
            );
            forge.answer(
                &format!("repos/{repo}/actions/runs/{}/jobs?per_page=100", id + 2),
                json!([{"jobs":[{"name":"build","conclusion":"success"}]}]),
            );
        }
        let log = passes(&rig, &api, 2);
        let state = journal(&rig, "release");
        assert_eq!(
            state["cm"]["ended"][0]["tags"],
            json!(["cm-0.1.3"]),
            "{log}"
        );
        assert_eq!(
            state["cm-ci"]["ended"][0]["tags"],
            json!(["cm-ci-0.5.0"]),
            "{log}"
        );
        assert_eq!(writes(&rig), expected);
    }
}

#[test]
fn equal_major_versions_file_distinct_cards_in_one_or_two_repositories() {
    for second in [REPO, OTHER] {
        let (rig, forge, head, cards, api) = major_from_1_0(0);
        pair(&rig, second, Some(&cards));
        pair_tags(&forge, second, "1.4.0", "1.4.0", &sha(10));
        if second == OTHER {
            forge.history_for(OTHER, "", &sha(9), line(&merges(100, &SIX), &sha(10)), None);
        }
        ci_floor(&forge, second, &head, "major");
        passes(&rig, &api, 2);
        let state = journal(&rig, "release");
        for name in ["cm", "cm-ci"] {
            let id = format!("release-{name}-after-1.4.0-is-major");
            assert_eq!(state[name]["held"]["card"], id);
            assert_eq!(
                requests(&api, &format!("/v1/epochs/demo/cards/{id}")).len(),
                1
            );
        }
        assert!(writes(&rig).is_empty());
    }
}

#[test]
fn chartless_cut_sends_and_checks_only_the_core_tag_and_never_deploys() {
    let (rig, forge, head) = counted(6, &SIX);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace("chart_tag_prefix = \"chart-\"", ""));
    let commit = sha(30);
    let published = forge.after();
    published.runs(&[publish_run(802, &head, Some("success"))]);
    published.tags("v", &[("v0.123.0", &commit)]);
    published.tag_runs("v0.123.0", &[run(900, "build", Some("success"), 1)]);
    published.jobs(
        900,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    published.history(
        "",
        &head,
        line(&[(head.clone(), "card/demo/a")], &sha(105)),
        None,
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 4);
    has_line(&log, &format!("released v0.123.0 from {head}"));
    let dispatch = format!(
        "workflow run release.yml -R {REPO} --ref main -f sha={head} -f version=0.123.0 -f publish_commit=now"
    );
    assert_eq!(writes(&rig), [dispatch]);
    assert_eq!(kept(&rig)["ended"][0]["tags"], json!(["v0.123.0"]));
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(
        !calls.contains("chart") && !calls.contains("/releases/tags/"),
        "{calls}"
    );
    assert!(!rig.path("state/cm/demo/deploy.json").exists());
}

fn boot_error(rig: &Rig, api: &StandIn) -> String {
    let before = api.requests().len();
    let out = start(rig, api).output();
    assert!(!out.status.success());
    assert_eq!(before, api.requests().len());
    text(&out).1
}

#[test]
fn boot_refuses_bare_release_bad_names_and_all_shared_selectors() {
    let (rig, _, _) = counted(6, &SIX);
    let api = serve(&rig, vec![]);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace("[release.dekopon]", "[release]"));
    let why = boot_error(&rig, &api);
    assert!(
        why.contains("[release]") && why.contains("[release.<name>]"),
        "{why}"
    );
    for name in ["Bad", "a_b", "a.b", ""] {
        rig.settings(&text.replace("[release.dekopon]", &format!("[release.'{name}']")));
        let why = boot_error(&rig, &api);
        assert!(why.contains("invalid release name"), "{why}");
    }
    let (_, rest) = text.split_once("[release.dekopon]").unwrap();
    rig.settings(&format!(
        "{text}\n[release.another-2]{}",
        rest.replace(REPO, &REPO.to_ascii_uppercase())
    ));
    let why = boot_error(&rig, &api);
    for field in ["workflow", "tag_prefix", "chart_tag_prefix", "floor"] {
        assert!(
            why.contains(&format!(
                "[release.another-2] and [release.dekopon] share {field}"
            )),
            "{why}"
        );
    }
    assert!(writes(&rig).is_empty());
}

#[path = "deploy.rs"]
mod deploy;
#[path = "release_paths.rs"]
mod release_paths;
#[path = "stuck.rs"]
mod stuck;
#[path = "word.rs"]
mod word;
