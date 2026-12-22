# Rust host cache experiment

[Warm Rust host cache](workflows/warm-rust-cache.yml) is off by default. Only a matching
push to main with the repository variable `CM_WARM_RUST_CACHE=true` can start a runner.
Removing the variable disables future runs. The job compiles Clippy and test dependencies
in CI's default host profiles. It runs no tests and publishes no release artifacts.
[CI](workflows/ci.yml) still validates every PR, merge group and main push, even on a miss.
Its main job can still save. Release builds have target-specific keys.

Check the workflow offline from the root with `actionlint .github/workflows/warm-rust-cache.yml`
and `ruby .github/scripts/check-rust-warmer.rb` (Ruby 3). The latter compares both setups and
simulates changing the compiler pin. The action computes the full keys on the runner.

## Separately authorized trial

1. Record a baseline with warming off. After approval, enable the variable for a planned
   toolchain or dependency update that gives **both** jobs a fresh host key. Verify the
   exact key was absent on main before the push. Keep the same action, namespace and
   inputs in both jobs. Leave required checks and writers in place.
2. In each rust-cache log, record the requested full key, restore prefix and actual restored
   key. Equal keys mean an exact hit. A different matching key means a prefix restore.
   A completed lookup with no entry means a miss. A false or empty `cache-hit` alone cannot
   distinguish these cases. Keep errors and cancellations separate. Use the input log
   (commit, run, attempt, compiler and hashes) and step durations, including restore and
   post-job save, alongside the timed Cargo commands.
3. Find **all** overlapping main CI and warmer runs, including retries. Compare post-job
   logs for the same full key and reconcile the winning upload with the main cache entry's
   key, version, creation time and size in Actions caches. Credit the warmer only with
   confirmed successful save evidence from its attempt and no competing successful save.
   A reservation conflict, an existing entry or ambiguous logs prove no win. If CI wins
   or attribution is unclear, repeat on the next fresh key.
4. With that entry still present, confirm exact restores of the same key in a later
   source-only PR and its merge queue run. Check that all validation ran. On the next
   matching main push, verify an exact restore, skipped upload in the post-job logs and
   unchanged entry ID and creation time. On a disposable PR with the same inputs, add a
   deliberately failing test. Confirm an exact hit and a failing CI test step, then close
   the PR without merging.
5. Disable the variable. Compare equivalent update and follow-up runs with the baseline.
   Sum billed minutes (also record runner minutes if billing is zero) and bytes downloaded
   and uploaded across **all** jobs, including the warmer and retries. Compare elapsed time
   from push to main CI completion and to the last main job, plus PR and queue durations.
   Keep restore-only consumers and removal of duplicate CI for separate decisions after
   reviewing these results.
