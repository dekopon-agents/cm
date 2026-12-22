# Compare two CI schedules

[CI schedule trial](workflows/ci-trial.yml) runs only on a push to `ci-trial/**`.
Start on clean, current `main`. Choose a fresh name and give the checks their own
commit, separate from any required check. Don't open a pull request.

```sh
branch=ci-trial/link-cost
git switch -c "$branch"
git commit --allow-empty -m "Measure CI schedules"
git push -u origin "$branch"
```

The serial job follows [CI](workflows/ci.yml). The split runs just the musl
build alongside the host job, keeping Clippy, workspace tests and the GNU
build together to reuse compiled dependencies. In warm run 50812330986,
tests took 7m42s and musl took 45s. Even hiding all 45s may be worth little
after the second runner's setup and queue wait.

## Read the run summary

Three seed jobs populate separate serial, host and musl caches for this
attempt. Each cold job looks up a unique unused key. Each warm job must
restore its role's exact key. Only seeds save. Six pairs alternate which
schedule runs first, three cold then three warm. All jobs use the pushed SHA.

The phase table shows Actions step seconds. A dash means the other job owns
that work. The schedule table excludes seeds and reporting. **Wall** runs
from completion of the preceding schedule (initially the last seed) to the
last finish. **Queue** sums delays from that same release to each job start,
including scheduler overhead. **Critical path** is the longest job duration
without queuing. **Runner** sums job durations including setup and teardown.
Parallel waits can overlap, so these columns don't add up.

Compare the median paired changes separately for cold and warm. Negative
wall means faster, positive runner means more runner seconds. Keep the tables
and run ID. Any failed, skipped, cancelled or missing work fails the report.
A stratum needs three complete pairs. If interrupted, push a new empty commit
for a fresh trial. A partial retry can't supply a matched set.

## Clean up even on failure

The repository is at GitHub's 10 GB cache limit. Trial caches can evict other
entries. Once the run has stopped, list just this branch's trial caches and
delete each listed ID, including any from retries. Check the list is empty
before deleting the branch.

```sh
gh cache list --ref "refs/heads/$branch" --key ci-trial- --limit 100 --json id,key,ref
# Repeat for each listed ID, replacing ID with its number
gh cache delete ID
git switch main
git branch -d "$branch"
git push origin --delete "$branch"
```

Offline checks from the repository root are `actionlint .github/workflows/ci-trial.yml`,
`ruby .github/scripts/check-ci-trial.rb` and `cargo test -p cm-ci --locked --test trial_report`.
Fixture times test the procedure only.
