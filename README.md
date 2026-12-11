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

**Wait for the weekly allowance check before using the loop live.** In testing, start the
runner with `cm --epoch <epoch> run --loop --every <seconds> --key <file> --lanes <table> --settings <file>`.
Each pass renews tokens due within six hours and rereads both configuration files. The lane
table uses the same format as `cm epoch apply` and supplies each lane's harness, model and
effort. The runner settings map each harness to its command and each lane to its directories.

```toml
[harnesses]
codex-exec = ["codex", "exec", "--model", "{model}", "-c", 'model_reasoning_effort="{effort}"', "-"]

[lanes.example-worker]
checkout = "/path/to/clone"
worktrees = "/path/to/worktrees"
logs = "/path/to/logs"
```

Paths can be relative to the runner's working directory. A Claude lane requires a `profile`
that names an existing `~/.claude-<profile>` directory. The runner rejects `memory` and names
with a slash. Only workers on that lane receive the profile through `CLAUDE_CONFIG_DIR`.
Each confirmed start gets a detached worktree and a log named after its launch. Git
resolves the effective origin in the configured checkout, including relative URLs and
conditional includes. Before launching the worker, the runner verifies that these URLs
apply in its linked worktree. A later attempt can take over the branch of a finished
`cm work` that recorded its worktree ownership. The runner can free a branch held by
an abandoned rebase or bisect while preserving the earlier worktree's files and index.
Ctrl-C lets an in-flight start finish through its API retries and launches its worker if
confirmed. Workers already launched finish independently.
