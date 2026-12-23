# cm

`cm` is the cm API's command line: one Rust binary, plus `cm-ci/`, a small program the release
workflows run. [README.md](README.md) describes the commands and the runner; `cm --help` is the
reference.

## Build and test

The toolchain is pinned in `rust-toolchain.toml`. CI (`.github/workflows/ci.yml`, job "fmt, clippy,
test") runs these, and a pull request needs them green:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --locked && .github/scripts/check-binary.sh target/debug/cm <Cargo.toml version>
```

CI also builds `x86_64-unknown-linux-musl`, which needs `musl-gcc`.

`.github/workflows/mac.yml` (job "macOS tests") runs the tests of the code only a Mac runs, on pull
requests and on `main`: `cargo test --locked --bin cm --test work --test reap`.

Before you report, run these:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --locked --bin cm
```

Then run every test you added or changed, by name, and the test file or module for the code you
changed: `cargo test --locked --test run_loop gauges::` for the gauges,
`cargo test --locked --test work supervision::` for `src/spawn.rs`, `cargo test --locked -p cm-ci`
for `cm-ci/`. GitHub runs the whole suite on Linux, on the pull request and again in the merge
queue, and the tests that need a Mac on a Mac. Don't run the whole suite yourself, even when a task
says it passes: that means GitHub's run. It takes a long time on a busy machine, and what fails is
usually the machine.

When a test your change doesn't reach fails, and passes when run alone, name it in the pull request
and go on.

## Layout

- `openapi/cm-api.json` is the API's OpenAPI document, vendored. `build.rs` generates the client
  from it, so a route the client and the API disagree on does not compile. The API server is not in
  this repository; a change to the document lands with the client code that uses it.
- `src/api.rs` is the generated client and the one way commands call the API. `src/strict.rs`
  refuses an answer with a key the document does not give.
- `src/spawn.rs` is the only place that starts a process: `clippy.toml` bans `Command` elsewhere.
- `src/run/`, `src/work/`, `src/worktree/`, `src/git/` and `src/harness/`: the runner, one worker
  from claim to report, and the Git it wraps. `src/tokens.rs`: minting and renewal.
- `tests/` runs the built binary against `tests/common`, a stand-in API that answers with the
  document's shapes and keeps every request it was sent.

## Releases

`Cargo.toml`'s version is the release. The **Cut release** workflow tags a commit on `main` as
`cm-X.Y.Z`; `release.yml` checks that the tag matches `Cargo.toml` and sits on `main`, then builds,
publishes and updates the Homebrew tap. `cm-ci-X.Y.Z` tags release `cm-ci` through
`release-cm-ci.yml`. The 0.19 line, which wrote campaign folders on disk, stays at the tag `cm-0.19.0`.

## Pull requests

- Branch from current `origin/main`. `main` merges only through the merge queue.
- Open the pull request ready for review. Title: the change in one sentence. Body: what changed and
  why, the tests that cover it, and the tests you ran.
