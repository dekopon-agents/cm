# When would CI repeat work?

**Keep main CI and both release calls enabled.** This is an offline comparison.
The repository asks for queue landing, but that does not establish enforcement.
No live policy, landed commit, external consumer inventory or cache logs were inspected.

| Question | Evidence in this checkout | Decision today |
| --- | --- | --- |
| Must every change to main use the queue? | Intent in AGENTS.md. Effective rules and bypasses unknown. | Keep main |
| Did the queue validate the exact landed or tagged commit? | No run or attempt records for a real SHA. | Run CI |
| Who needs the main run? | One local workflow listens for CI completion: [Dependabot's patches](workflows/queue-dependabot.yml). It acts on `pull_request` runs only, so it doesn't need the main run. Both releases use the callable workflow. External dependencies unknown. | Keep main |
| Can another job supply the host cache? | The opt-in warmer has matching inputs. No attributed upload and later exact restores observed. | Keep the main writer |

## Replay one decision

Run from the repository root with Ruby 3, Minitest and a local origin/main ref.
The script reads JSON and checkout files. It cannot dispatch, cancel, publish or change settings.

```sh
actionlint .github/workflows/*.yml
ruby .github/scripts/check-rust-warmer.rb
ruby .github/scripts/check-ci-policy.rb
ruby .github/scripts/check-queue-dependabot.rb
ruby .github/scripts/ci-policy.rb .github/scripts/fixtures/queue-ci.json 2026-01-15T12:00:00Z
```

The last command replays a **synthetic** fully evidenced main push as of the supplied time.
It would omit 267 runner seconds. The observed pre-merge delay in the example is 45 seconds,
the warmer costs 110 runner seconds, and cache transfers total 3,000,000 bytes. None of these
numbers is a live estimate. Omit the time argument to evaluate at the current time. Stale
evidence keeps CI. The candidate uses conservative trial limits of one hour for the snapshot
and seven days from run creation. Reconsider both with real data before any activation.

The candidate keeps CI's single required `fmt, clippy, test` job verbatim for PRs, merge groups,
callers and unproven main pushes. It creates no replacement success status. A PR can supersede
only earlier queued or running CI runs of that PR with a different head. For that comparison
supply `number`, `run_number`, `head_sha` and `active_runs` from the same repository.
A direct-main repository must continue validating pushes.

The [Mac tests](workflows/mac.yml) are outside this comparison. They run on pull requests and
main, and are skipped in the queue, so a queue run proves nothing about them. Keep them out of
`ci.yml`: a release calls it, and GitHub can skip every job that needs a called workflow when
[one job inside it was skipped](https://github.com/orgs/community/discussions/189172). Omitting
the main CI run leaves the Mac run on main, the only one that saves the Mac cache.

## Evidence to collect before deciding

Use a trusted operator export for one event at a time. The fixture shows the normalized fields.
Never accept a proof file supplied by a PR or tag as authority. Record the decision time and
what was available then, including failures, retries and missing pages. Omit an unavailable
section. A later successful rerun cannot justify an earlier skip.

1. Record the push ref, repository, forced/deleted flags and exact commit SHA. For main use the
   landed SHA, even if the queue used a different commit with the same tree. For a tag peel it
   to a commit. In `checkout`, record that SHA, its merge base with origin/main and the version
   string under the package's manifest path. For example, `refs/tags/cm-ci-0.1.0` requires
   `"cm-ci/Cargo.toml": "0.1.0"`. A `cm-0.22.0` tag requires `"Cargo.toml": "0.22.0"`.
   A `cm` tag may sit on a commit that only puts the version on top of main. Record that
   commit's `parents` and `changed_files` too.
   The candidate runs the existing checkout and version job first. Bad versions or ancestry
   stop there. A valid tag needs only the queue proof below to omit the callable job.
   Otherwise the build needs both version and successful callable CI. Each build still checks
   out the tag. Targets, packaging, binary checks, checksums, provenance, publishing, tap and
   latest selection retain their existing jobs and permissions.
2. Resolve the trusted repository's CI workflow by path. Export its ID and path in `workflow`.
   List its runs filtered by `merge_group` and exact SHA, **without** filtering by conclusion.
   Require one main-queue run. Attach `definition_sha256` computed from the workflow bytes at
   that commit and compare to the reviewed checkout. Collect every job and step for the latest
   attempt, then confirm the run and attempt are still current. Preserve counts across pages.
   Discard incomplete, expired, conflicting or unavailable responses. A matching check name
   alone establishes nothing.
3. For main, inspect effective branch rules, applicable repository and inherited rulesets,
   branch protection, exemptions and admin, role and app bypasses. Include only enforced rules
   matching main. Record the union of possible bypasses. Mark `policy.complete` only with full
   visibility and verified coverage of direct pushes. Require PRs, queue and the aggregate check.
4. Inventory workflow listeners, required statuses, release and deployment automation, reports,
   badges and external integrations keyed to main pushes. Mark `consumers.complete` only after
   checking external owners too. List each dependency and test its alternative on a real run.
   An empty list is meaningful only with a completed inventory.
5. Follow the [cache trial](rust-cache.md#separately-authorized-trial). For one fresh key include
   all competing uploads and retries, with confirmed outcomes `saved` or `not_saved`. Reconcile
   the winning attempt with the entry's creation time, ID, version and size. Mark `cache.complete`
   only after that reconciliation. Record one later PR and queue pair restoring that entry.
   A prefix hit, miss, reservation conflict or unknown winner cannot replace the main writer.

## Measure the trade

Replay a representative window before proposing a switch. For each package count triggered tags,
early rejects, valid tags eligible for reuse and valid tags falling back by reason. Divide eligible
by all valid tags. Sum actual job durations across attempts of the duplicate main or callable CI
in `ci_runner_seconds`. Total the retained seconds for fallbacks and report their elapsed wait from
version completion through validation separately. Exclude builds and publishing from savings.
Record proof lookup overhead separately if measured. Missing measurements stay null.

For `pre_merge_delay_seconds` measure only time validation actually blocked landing after other
requirements cleared. Main runs start after landing and cannot save that time. Compare queue and
PR waits against a matched baseline. Track warmer runner seconds, billed minutes and cache bytes
in both directions including retries, as well as cold-reader costs. Review real misses, fallback
costs and dependency coverage before separately authorizing any workflow or policy change.
