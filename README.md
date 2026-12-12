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
```

Use an absolute local path or a network address for `origin`. Each lane fetches and pushes
through that address. The `worktrees` and `logs` directories can be relative to the runner's
working directory. A `claude-print` lane requires a `profile` that names an existing
`~/.claude-<profile>` directory. The runner rejects `memory` and names with a slash. Workers on
that lane receive the profile through `CLAUDE_CONFIG_DIR`.

Before the pass sends any starts, it reads each account needed for those starts with
`codexbar`. A pass holds an account's starts if its weekly gauge is unavailable or has
reached the ceiling. The ceiling is 95% for `codex` and 90% for each `claude:<profile>`.
Workers already running continue.

To authorize starts past a ceiling or with an unreadable gauge, add a top-level
`push_through` entry to the settings file.

```toml
push_through = [{ account = "codex" }, { account = "claude:review", until = "2026-12-14T00:00:00Z" }]
```

The optional `until` is an RFC 3339 time string. An entry without `until` lasts one week
from the settings file's modification time when the runner first sees it. The account's
weekly reset can end an entry sooner, even during a pass. Complete gauge output can
supply a reset even if the gauge command fails or its usage percentage is missing.

The runner keeps each unchanged entry's original edit time and earliest observed reset
across saves and restarts. For `settings.toml`, it stores them in
`settings.toml.push-through.json`. The adjacent `settings.toml.push-through.lock`
also keeps pending updates recoverable if the runner stops during a save. If the
runner cannot load or save that state, it reports the error and applies the ordinary
weekly ceilings.

Delete an entry to withdraw authorization on the next pass. To renew an ended entry,
change its `until`, or leave it out for a pass before adding it again. A bad entry holds
starts for its account and is reported each pass. Entries with no known account are
reported and hold no lanes.

Each confirmed start gets an independent clone at `<worktrees>/<launch>` and appends output to
`<logs>/<launch>.log`. A new attempt picks up the card's published branch in its own clone.
Earlier attempts keep their clones and unpublished changes.
Ctrl-C lets an in-flight start finish through its API retries and launches its worker if
confirmed. Workers already launched finish independently.
