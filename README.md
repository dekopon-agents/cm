# cm

`cm` is the command line of the cm API: every command is one call on a client generated at build
time from the API's OpenAPI document, vendored as [`openapi/cm-api.json`](openapi/cm-api.json), so
a route the two sides disagree on does not compile, and an answer with a key the document does not
give is an error naming it. `cm --help` lists the commands. The API's address is `CM_API`; tokens
are minted locally from an Ed25519 key (`cm key new`, `cm token mint`, `cm token renew`) and read
on every call from `<CM_TOKEN_DIR or ~/.config/cm/tokens>/<epoch>/<name>.jwt`. `cm upgrade` puts
the release the API asks for in place of this binary, after checking its sha256 file.

The 0.19 line, which wrote campaign folders on disk, stays at the tag `cm-0.19.0` and its release.
`main` merges through a merge queue.

## Runner

`cm run --once` prints model lane start counts, files faults and stalls, and checks the daily
copy. Add `--checkout <dir>` to work the ship lane.

Start the runner with
`cm --epoch <epoch> run --loop --every <seconds> --key <file> --lanes <table> --settings <file>`.
Each pass renews tokens due within six hours and rereads both configuration files. The lane
table uses the same format as `cm epoch apply` and supplies each lane's harness, model and
effort. The runner settings map each harness to its command and each lane to its repository
and directories. Model lanes use either `codex-exec` or `claude-print`. For lanes with
`adopts = true`, the runner starts `cm work --direct`. The worker checks that `.cm-direct.toml`
on the origin's `main` grants direct commits for the claim's target repository.

```toml
[harnesses]
codex-exec = ["codex", "exec", "--model", "{model}", "-c", 'model_reasoning_effort="{effort}"', "-"]

[lanes.example-worker]
origin = "/path/to/repository.git"
worktrees = "/path/to/worktrees"
logs = "/path/to/logs"
ceiling = 6
```

Use an absolute local path or a network address for `origin`. Each lane fetches and pushes
through that address. The `worktrees` and `logs` directories can be relative to the runner's
working directory. A `claude-print` lane requires a `profile` that names an existing
`~/.claude-<profile>` directory. The runner rejects `memory` and names with a slash. Workers on
that lane receive the profile through `CLAUDE_CONFIG_DIR`.

Set `ceiling` in a lane's settings table to a positive integer. It defaults to six per
rolling hour and takes effect on the next pass. A malformed ceiling line holds its lane
until repaired. The allowance counts starts whose claims were released or lapsed without a
report. Submissions, verdicts, bug results, and asks leave the allowance available. Unresolved starts reserve slots while they can still claim
or report. Three consecutive starts that miss the ten-minute claim window pause the lane.

Before the pass sends any starts, it reads each account needed for those starts with
`codexbar`. A pass holds an account's starts if its weekly gauge is unavailable or has
reached the ceiling. The ceiling is 95% for `codex` and 90% for each `claude:<profile>`.
Workers already running continue.

To authorize starts past a ceiling, add a top-level `push_through` entry to the settings file.
Use the account's weekly `resetsAt` from `codexbar` as `until`.

```toml
push_through = [{ account = "codex", until = "2026-12-14T00:00:00Z" }]
```

The reported reset must be within one hour of `until`. The earlier time ends the authorization,
even during a pass. Delete the entry to withdraw authorization for the next pass. If the gauge
supplies no reset, the loop holds starts at the ceiling.

The loop logs holds when they begin or change reason. Hourly holds show when wasted
starts expire and how long unresolved starts may reserve slots. The loop logs a
new line if that timing changes. An observed weekly hold covers the account's
lanes with claimable work, including lanes already at capacity. When an explained
hold persists for more than a day of observed
passes, the runner logs one owner notice for that cause with the affected cards. A card
waiting for a start to claim does not file a stall. An unexplained wait observed for more
than a day files the usual owner bug. Restarting the loop starts a new observation period.

Each confirmed start gets an independent clone at `<worktrees>/<launch>` and appends output to
`<logs>/<launch>.log`. A new attempt picks up the card's published branch in its own clone.
Earlier attempts keep their clones and unpublished changes.
Ctrl-C lets an in-flight start finish through its API retries and launches its worker if
confirmed. Workers already launched finish independently.
