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
effort. The runner settings map each harness to its command and each lane to its fallback
origin and directories. Model lanes use either `codex-exec` or `claude-print`. For lanes with
`adopts = true`, the runner starts `cm work --direct`. The worker checks that `.cm-direct.toml`
on the origin's `main` grants direct commits for the claim's target repository.

```toml
[run]
ceiling = 6

[harnesses]
codex-exec = ["codex", "exec", "--model", "{model}", "-c", 'model_reasoning_effort="{effort}"', "-"]

[repositories]
"owner/another-repository" = "/path/to/another-repository.git"

[lanes.example-worker]
origin = "/path/to/repository.git"
worktrees = "/path/to/worktrees"
logs = "/path/to/logs"
```

`[run] ceiling` limits the number of starts per model lane in a rolling hour. It defaults to
6 and accepts non-negative integers. Set it to 0 to pause new model starts.

Use an absolute local path or a network address for each origin. The lane's `origin` is
required. The optional `[repositories]` table uses case-insensitive repository names, with
one entry per repository. With the table present, use Git's credential helpers or SSH keys
for authentication. Mapped origins and lane fallbacks must omit inline credentials. The
`worktrees` and `logs` directories can be relative to the runner's working directory.
A `claude-print` lane requires a `profile` that names an existing
`~/.claude-<profile>` directory. The runner rejects `memory` and names with a slash. Workers on
that lane receive the profile through `CLAUDE_CONFIG_DIR`.

Before the pass sends any starts, it reads each account needed for those starts with
`codexbar`. A pass holds an account's starts if its weekly gauge is unavailable or has
reached the ceiling. The ceiling is 95% for `codex` and 90% for each `claude:<profile>`.
Workers already running continue.

The loop logs the start of each pass to stderr, along with each lane held by its account
gauge or unable to start claimable cards because of capacity or the hourly limit.

To authorize starts past a weekly gauge ceiling, add a top-level `push_through` entry to the
settings file. Use the account's weekly `resetsAt` from `codexbar` as `until`.

```toml
push_through = [{ account = "codex", until = "2026-12-14T00:00:00Z" }]
```

The reported reset must be within one hour of `until`. The earlier time ends the authorization,
even during a pass. Delete the entry to withdraw authorization for the next pass. If the gauge
supplies no reset, the loop holds starts at the ceiling.

With `[repositories]`, the worker claims without a base commit. For work and gate cards it
clones the origin mapped to the claim's target repository, falling back to the lane's origin
if the repository is unmapped or the claim has no target. If a preflight is claimed before
cloning and has no target base, its verdict names the selected origin's main tip.

A bug worker always starts at the lane origin's `main` tip. Publish child files in this
worktree (`.`) and give `cm child --worktree .` a `--file` path in it. The bug result uses
this worktree's `HEAD` by default. If the subject maps to a different origin, the worker
also gets a clone of its default branch at `.cm/subject/` for reading. The launch prompt
names both paths. A matching origin, an unmapped subject or no target means just one clone.

If the API refuses the claim with `no_base`, the worker clones the lane's origin and retries
under the same launch with its main tip. If the claim requires a different worktree origin
or clone setup fails after claiming, the worker releases the claim before running the
harness. If Git leaves a new launch directory, the worker can keep an unanswered release
in `.cm/unsent.json` for `cm work --resend --worktree <clone>`, even if Git failed to check
out files.

Omit `[repositories]` to clone the lane's origin before claiming with its main tip. Workers
fetch and push through the origin they cloned. Each worker uses an independent clone at
`<worktrees>/<launch>` and appends output to `<logs>/<launch>.log`.
A new attempt picks up the card's published branch in its own clone. Earlier attempts keep
their clones and unpublished changes. Ctrl-C lets an in-flight start finish through its
API retries and launches its worker if confirmed. Workers already launched finish independently.
