# cm

`cm` is the cm API's command line: one Rust binary, plus `cm-ci/`, a small program the release
workflows run. [README.md](README.md) describes the commands and the runner; `cm --help` is the
reference.

## Build and test

The toolchain is pinned in `rust-toolchain.toml`. Linux CI (`.github/workflows/ci.yml`) splits
these checks across four parallel jobs. The required "fmt, clippy, test" job waits for all four
and checks their results.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --locked && .github/scripts/check-binary.sh target/debug/cm <Cargo.toml version>
```

The first job runs format, clippy, the smaller tests, the binary check and the
`x86_64-unknown-linux-musl` build (needs `musl-gcc`). It measures the release floor on
`main` and in the merge queue. The other three jobs each take one of `work`, `run` and
`chat_cases` plus part of `run_loop`. See `.github/scripts/test-group.sh` for the split.
New integration targets and modules run automatically. The merge queue skips tests, including
the first job's tests. Pull requests, pushes to `main` and `cm-ci` release tags run all four jobs.
A `cm` release reuses a passing run on `main` when it can. Otherwise it runs all four.

While the repository variable `CI_BOX` is `on`, a pull request from a branch of this repository runs
all of it in the first job, on our own runner: `.github/scripts/own-runner.sh`. The other three skip.
A test that fails there runs once more alone, and a warning on the run names it.
A check added to `ci.yml` goes into that script too.

`.github/workflows/mac.yml` (job "macOS tests") runs the tests of the code only a Mac runs, on pull
requests and on `main`: `cargo test --locked --bin cm --test work`.

Before you report, run these:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --locked --bin cm
```

Then run every test you added or changed, by name, and the test file or module for the code you
changed: `cargo test --locked --test run_loop gauges::` for the gauges,
`cargo test --locked --test work supervision::` for `src/spawn.rs`, `cargo test --locked -p cm-ci`
for `cm-ci/`. Don't run the whole suite yourself, even when a task says it passes: that means
GitHub's run. It takes a long time on a busy machine, and what fails is usually the machine.

When a test your change doesn't reach fails, and passes when run alone, name it in the pull request
and go on.

## Layout

- `openapi/cm-api.json` is the API's OpenAPI document, vendored. `build.rs` generates the client
  from it, so a route the client and the API disagree on does not compile. The API server is not in
  this repository; a change to the document lands with the client code that uses it. A release
  whose document needs no code comes by itself: `.github/workflows/api-document.yml` opens the pull
  request and queues it when CI passes. `ruby .github/scripts/check-api-document.rb` tests that.
- `src/api.rs` is the generated client and the one way commands call the API. `src/strict.rs`
  refuses an answer with a key the document does not give.
- `src/spawn.rs` is the only place that starts a process, and `cm-ci/src/git.rs` the only one in
  `cm-ci`: `clippy.toml` bans `Command` elsewhere.
- `src/run/`, `src/work/`, `src/worktree/`, `src/git/` and `src/harness/`: the runner, one worker
  from claim to report, and the Git it wraps. `src/tokens.rs`: minting and renewal.
- `tests/` runs the built binary against `tests/common`, a stand-in API that answers with the
  document's shapes and keeps every request it was sent.

## Releases

The release loop (`cm run --loop`, README "Releases every N cards") cuts cm's releases. Nobody
edits the version in `Cargo.toml` by hand: a release puts it on the tag's own commit, one on top of
`main` that never lands there. So `main`'s version lags the newest release. The version itself
comes from the floor CI uploads on `main`: `cm api floor` asks for a minor when the newest release
could not read every answer the vendored document allows, and otherwise for a patch.

A person cuts a release with the same workflow, **Dispatch release**, in two runs:

```sh
gh workflow run dispatch-release.yml -f sha=<full SHA on main> -f version=X.Y.Z
gh run download <run id> -n release-preview   # its "commit" is what the tag would go on
gh workflow run dispatch-release.yml -f sha=<the same SHA> -f version=X.Y.Z -f publish_commit=<commit>
```

The first run, the preview, pushes nothing. But a loop with a row for this workflow takes up a
preview of the newest release's version, its next patch or its next minor, and publishes it itself,
however few cards have landed: while that loop runs, preview only what may be released. The preview
refuses a version below `Cargo.toml`'s at that commit. The second makes the same commit again,
refuses if it differs, and pushes the tag `cm-X.Y.Z`. `release.yml` then checks that the tag is on
`main` or on a commit that changes only `Cargo.toml` and `Cargo.lock` on top of one that is.

`cm-ci release-ci` uses the tagged commit on `main`, or its parent when the tag's tree is exactly
what `version-commit` would make. It waits up to 15 minutes for the newest `ci.yml` push run on
`main` at that source. If its latest attempt passed, the builds start. Otherwise, including when
the tree differs or GitHub gives no answer, CI must pass on the tag first. After all builds pass,
the workflow publishes and updates the Homebrew tap. The tap follows the newest release.
Neither release workflow saves Rust caches on tags.

`cm-ci-X.Y.Z` tags on `main` release `cm-ci` through `release-cm-ci.yml`, at the version
`cm-ci/Cargo.toml` says there. The 0.19 line, which wrote campaign
folders on disk, stays at the tag `cm-0.19.0` and its release.

## Pull requests

- Branch from current `origin/main`. `main` merges only through the merge queue.
- Open the pull request ready for review. Title: the change in one sentence. Body: what changed and
  why, the tests that cover it, and the tests you ran.
