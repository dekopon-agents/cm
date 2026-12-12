# cm

`cm` is the command line of the cm API: every command is one call on a client generated at build
time from the API's OpenAPI document, vendored as [`openapi/cm-api.json`](openapi/cm-api.json), so
a route the two sides disagree on does not compile, and an answer with a key the document does not
give is an error naming it. `cm --help` lists the commands. The API's address is `CM_API`; tokens
are minted locally from an Ed25519 key (`cm key new`, `cm token mint`, `cm token renew`) and read
on every call from `<CM_TOKEN_DIR or ~/.config/cm/tokens>/<epoch>/<name>.jwt`. `cm upgrade` puts
the release the API asks for in place of this binary, after checking its sha256 file.

The epoch comes from `--epoch`, then `CM_EPOCH`, then `epoch` in the user's
`~/.config/cm/config.toml` (or `$XDG_CONFIG_HOME/cm/config.toml`). Worktree reports use
the epoch recorded with the claim when `--epoch` is omitted.

The 0.19 line, which wrote campaign folders on disk, stays at the tag `cm-0.19.0` and its release.
`main` merges through a merge queue.

## Manual work

`cm work --lane <name>` starts a launch with the lane's work token and claims its head. Use a
runner lane table and settings file. Place them beside `config.toml` as `lanes.toml` and
`settings.toml`, set `lanes` and `settings` paths in `config.toml`, or pass `--lanes` and
`--settings`. Relative config paths start at the config directory.

The worktree defaults to `<worktrees>/<launch>`. A missing folder, including one named by
`--worktree`, is cloned from the lane's configured origin. The claim determines its checkout.
An adopting lane requires a matching direct grant on fetched `origin/main` before its work
harness starts. Before a new named manual launch and after a named manual claim is refused
as unclaimable, cm uses the run token to check demand. If the lane serves another card first,
cm names both cards. To retry a recorded launch, use the command printed when cm began
recording the start.

New model starts use the lane account's weekly gauge and `push_through` settings. If the
configured command or override invokes `codex` or `claude`, it must match the lane account's
provider. Work on a recorded launch does not check the weekly gauge again.

A command after `--` overrides the configured harness. Harnesses read the packet from stdin.
For a `codex exec` command without an explicit last-message option, cm sets
`--output-last-message .cm/result.json` and supplies `.cm/result.schema.json` if the command
does not already specify a schema. An explicit last-message option or a wrapper can continue
to arrange for the result to appear in `.cm/result.json`.

## Runner

`cm run --once` prints model lane start counts, files faults and stalls, and checks the daily
copy. Add `--worktree <dir>` to work the ship lane. `--checkout` is an alias.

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

To authorize starts past a ceiling, add a top-level `push_through` entry to the settings file.
Use the account's weekly `resetsAt` from `codexbar` as `until`.

```toml
push_through = [{ account = "codex", until = "2026-12-14T00:00:00Z" }]
```

The reported reset must be within one hour of `until`. The earlier time ends the authorization,
even during a pass. Delete the entry to withdraw authorization for the next pass. If the gauge
supplies no reset, the loop holds starts at the ceiling.

Each confirmed start gets an independent clone at `<worktrees>/<launch>` and appends output to
`<logs>/<launch>.log`. A new attempt picks up the card's published branch in its own clone.
Earlier attempts keep their clones and unpublished changes.
Ctrl-C lets an in-flight start finish through its API retries and launches its worker if
confirmed. Workers already launched finish independently.
