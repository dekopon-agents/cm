# Run from the repository root with Ruby 3 and Minitest.
require "minitest/autorun"
require "open3"
require "tmpdir"
require_relative "ci-policy"

class TestCIPolicy < Minitest::Test
  SAMPLE = File.read("#{__dir__}/fixtures/queue-ci.json")
  NOW = Time.iso8601("2026-01-15T12:00:00Z")
  CHECK = "fmt, clippy, test"
  RELEASES = { "cm" => ["release.yml", "Cargo.toml"],
               "cm-ci" => ["release-cm-ci.yml", "cm-ci/Cargo.toml"] }

  def setup
    @sample = JSON.parse(SAMPLE)
    @ci = YAML.safe_load_file(CIPolicy::CI)
  end

  def report(sample = @sample, now: NOW)
    @policy = CIPolicy.new(sample, now: now)
    @policy.report
  end

  def release(package, sample = @sample)
    manifest = RELEASES.fetch(package).last
    version = File.read(manifest)[/^version = "([^"]+)"$/, 1]
    sample.merge("ref" => "refs/tags/#{package}-#{version}",
                 "checkout" => { "sha" => sample["sha"], "merge_base_with_main" => sample["sha"],
                                 manifest => version })
  end

  def test_current_triggers_and_full_ci
    assert_equal "CI", @ci["name"]
    assert_equal({ "pull_request" => nil, "merge_group" => nil, "workflow_call" => nil,
                   "push" => { "branches" => ["main"] } }, @ci["on"] || @ci[true])
    assert_equal({ "contents" => "read" }, @ci["permissions"])
    assert_equal ["check"], @ci["jobs"].keys
    assert_equal %w[name runs-on steps], @ci.dig("jobs", "check").keys.sort
    %w[pull_request merge_group workflow_call].each do |event|
      result = report(@sample.merge("event_name" => event, "number" => 12))
      assert_equal "run", result[:decision]
      assert_equal [CHECK], result[:checks]
      assert_equal @ci["jobs"], @policy.jobs
      assert_empty result[:cancel_run_ids]
    end
    assert_equal "ignore", report(@sample.merge("ref" => "refs/heads/topic"))[:decision]
  end

  # The Mac job may be skipped, so it stays out of the workflow the releases call and wait for.
  def test_mac_job_is_separate_and_only_main_saves_its_cache
    mac = YAML.safe_load_file(".github/workflows/mac.yml")
    assert_equal({ "pull_request" => nil, "merge_group" => nil, "push" => { "branches" => ["main"] } },
                 mac["on"] || mac[true])
    assert_equal @ci["permissions"], mac["permissions"]
    assert_equal ["test"], mac["jobs"].keys
    job = mac.dig("jobs", "test")
    assert_equal %w[concurrency if name runs-on steps], job.keys.sort # no needs: it waits for nothing
    assert_equal "macos-15", job["runs-on"]
    refute_equal CHECK, job["name"]
    assert_equal "github.event_name == 'pull_request' || github.ref == 'refs/heads/main'", job["if"]
    assert_equal({ "group" => "mac-tests-${{ github.event.pull_request.number || github.run_id }}",
                   "cancel-in-progress" => true }, job["concurrency"])

    linux = @ci.dig("jobs", "check", "steps")
    checkout, toolchain, cache, build, run = job["steps"]
    assert_equal 5, job["steps"].size
    assert_equal linux.take(2), [checkout, toolchain]
    assert_equal linux[2]["uses"], cache["uses"]
    assert_equal({ "shared-key" => "cm-mac", "save-if" => linux[2].dig("with", "save-if") }, cache["with"])

    targets = "--bin cm --test work --test reap"
    [[build, "Build", "test --locked #{targets} --no-run"], [run, "Tests", "test --locked #{targets}"]].each do |step, label, args|
      assert_equal %w[name run], step.keys.sort
      [0, 101].each { |status| assert_timed_step(step["run"], label, args, status) }
    end
  end

  # Run the step's own script with a stand-in cargo: the time is reported and the status kept.
  def assert_timed_step(script, label, args, status)
    Dir.mktmpdir do |dir|
      File.write("#{dir}/cargo", "#!/bin/sh\necho \"$*\" >> '#{dir}/args'\nexit #{status}\n", perm: 0o755)
      env = { "PATH" => "#{dir}:#{ENV.fetch('PATH')}", "GITHUB_STEP_SUMMARY" => "#{dir}/summary" }
      out, result = Open3.capture2e(env, "bash", "-e", "-c", script)
      assert_equal status, result.exitstatus, out
      assert_equal "#{args}\n", File.read("#{dir}/args")
      assert_match(/\A- #{label}: \d+s\n\z/, File.read("#{dir}/summary"))
    end
  end

  def test_only_obsolete_pr_runs_are_cancelled
    old = @sample.dig("runs", "workflow_runs", 0).merge(
      "event" => "pull_request", "run_number" => 10, "status" => "in_progress",
      "pull_requests" => [{ "number" => 12 }]
    )
    active = [old, old.merge("id" => 124, "status" => "queued")]
    [{ "run_number" => 12 }, { "pull_requests" => [{ "number" => 13 }] }, { "event" => "merge_group" },
     { "event" => "workflow_call" }, { "event" => "push" }, { "path" => "another.yml" },
     { "status" => "completed" }, { "head_sha" => "b" * 40 }].each do |change|
      active << old.merge(change).merge("id" => 200 + active.length)
    end
    pr = @sample.merge("event_name" => "pull_request", "number" => 12, "head_sha" => "b" * 40,
                       "run_number" => 11, "active_runs" => active)
    assert_equal [123, 124], report(pr)[:cancel_run_ids]
    assert_empty report(pr.except("number"))[:cancel_run_ids]
    %w[merge_group workflow_call].each { |event| assert_empty report(pr.merge("event_name" => event))[:cancel_run_ids] }
  end

  def test_exact_landing_and_costs
    result = report
    assert_equal "omit", result[:decision]
    assert_empty @policy.jobs
    assert_equal ["verified"], result[:evidence].values.uniq
    assert_equal({ potential_saved_runner_seconds: 267, retained_ci_runner_seconds: 0,
                   pre_merge_delay_seconds: 45, warmer_runner_seconds: 110,
                   cache_transfer_bytes: 3_000_000 }, result[:costs])
    assert_nil report(@sample.except("measurements"))[:costs][:potential_saved_runner_seconds]
    result = report(@sample.except("runs", "consumers", "policy", "cache"))
    assert_equal "run", result[:decision]
    assert_equal @ci["jobs"], @policy.jobs
    assert_equal 0, result[:costs][:potential_saved_runner_seconds]
    assert_equal 267, result[:costs][:retained_ci_runner_seconds]
    assert_equal ["unknown"], result[:evidence].values.uniq
  end

  def change(path, value)
    sample = JSON.parse(SAMPLE)
    keys = path.split(".").map { |k| k.match?(/^\d+$/) ? k.to_i : k }
    key = keys.pop
    (keys.empty? ? sample : sample.dig(*keys))[key] = value
    sample
  end

  def test_policy_consumers_and_warmer_are_independent_gates
    {
      "policy.bypass_actors" => [{ "actor_type" => "RepositoryRole" }],
      "policy.complete" => false, "policy.ref" => "refs/heads/dev", "policy.enforcement" => "evaluate",
      "policy.rules.1.type" => "other", "policy.rules.0.type" => "other",
      "policy.rules.2.parameters.required_status_checks" => [],
      "consumers.complete" => false, "consumers.main_run.0.alternative_verified" => false,
      "consumers.main_run.0.alternative" => "",
      "cache.complete" => false, "cache.absent_before" => false, "cache.warmer_enabled" => false,
      "cache.uploads.0.path" => CIPolicy::CI, "cache.uploads.0.result" => "conflict",
      "cache.uploads.1" => @sample.dig("cache", "uploads", 0).merge("path" => CIPolicy::CI),
      "cache.readers.0.restored" => nil, "cache.readers.1.restored" => "host-cm-prefix",
      "cache.readers.0.requested" => "another", "cache.readers.1.path" => "different.yml",
      "cache.readers.0.at" => "2026-01-14T09:59:59Z", "cache.entry.version" => "v2",
      "cache.entry.id" => 81, "cache.readers" => []
    }.each do |path, value|
      result = report(change(path, value))
      assert_equal "run", result[:decision], path
      assert_equal "verified", result[:evidence][:proof], path
      assert_equal @ci["jobs"], @policy.jobs
    end
    assert_equal "omit", report(change("consumers.main_run", []))[:decision]
    assert_equal "reuse", report(release("cm", @sample.except("cache", "policy", "consumers")))[:decision]
  end

  def assert_fallback(sample, label, now: NOW)
    result = report(sample, now: now)
    assert_equal "run", result[:decision], label
    refute_equal "verified", result[:evidence][:proof], label
    RELEASES.each_key do |package|
      tag = report(release(package, sample), now: now)
      assert_equal "call", tag[:decision], label
      assert_equal %w[version ci], tag[:build_needs]
      assert_equal 267, tag[:costs][:retained_ci_runner_seconds]
    end
  end

  def test_bad_or_incomplete_proof
    run = "runs.workflow_runs.0"
    job = "jobs.jobs.0"
    {
      "repository" => "other/cm", "forced" => true, "deleted" => true,
      "runs.total_count" => 2, "runs.workflow_runs" => [], "workflow.id" => 7,
      "#{run}.repository.full_name" => "other/cm", "#{run}.head_repository.full_name" => "other/cm",
      "#{run}.event" => "pull_request", "#{run}.head_branch" => "gh-readonly-queue/dev/pr-10",
      "#{run}.path" => ".github/workflows/unrelated.yml", "#{run}.name" => "other",
      "#{run}.definition_sha256" => "old", "#{run}.head_sha" => "b" * 40,
      "#{run}.created_at" => "2026-01-08T11:59:59Z", "#{run}.updated_at" => "2026-01-15T12:01:00Z",
      "#{run}.status" => "in_progress", "#{run}.run_attempt" => 3,
      "jobs.total_count" => 2, "jobs.jobs" => [], "jobs.jobs.1" => @sample.dig("jobs", "jobs", 0),
      "#{job}.name" => "similar", "#{job}.workflow_name" => "other", "#{job}.run_id" => 124,
      "#{job}.head_sha" => "b" * 40, "#{job}.run_attempt" => 1, "#{job}.status" => "queued",
      "#{job}.steps" => [], "#{job}.steps.3.conclusion" => "skipped"
    }.each { |path, value| assert_fallback(change(path, value), path) }
    [run, job].each do |object|
      %w[failure cancelled skipped timed_out neutral stale].each do |conclusion|
        assert_fallback(change("#{object}.conclusion", conclusion), "#{object} #{conclusion}")
      end
    end
    %w[workflow runs jobs observed_at].each { |key| assert_fallback(@sample.except(key), key) }
    assert_fallback(@sample.merge("jobs" => nil), "API unavailable")
    assert_fallback(@sample, "stale response", now: NOW + 3601)
    assert_fallback(@sample, "future response", now: NOW - 1)
  end

  def test_release_graphs
    RELEASES.each do |package, (file, _)|
      path = ".github/workflows/#{file}"
      workflow = YAML.safe_load_file(path)
      jobs = workflow.fetch("jobs")
      assert_equal({ "push" => { "tags" => ["#{package}-[0-9]*"] } }, workflow["on"] || workflow[true])
      assert_equal({ "contents" => "read" }, workflow["permissions"])
      assert_equal "ci", jobs.dig("version", "needs")
      assert_equal "version", jobs.dig("build", "needs")
      assert_equal 0, jobs.dig("version", "steps", 0, "with", "fetch-depth")
      %w[reuse call].each do |decision|
        tag = release(package)
        tag.delete("jobs") if decision == "call"
        result = report(tag)
        assert_equal path, result[:workflow]
        assert_equal decision, result[:decision]
        planned = @policy.jobs
        assert_equal jobs.fetch("version").except("needs"), planned.fetch("version")
        if decision == "call"
          assert_equal jobs.fetch("ci").merge("needs" => "version"), planned.fetch("ci")
          assert_equal %w[version ci], planned.dig("build", "needs")
        else
          refute planned.key?("ci")
          assert_equal ["version"], planned.dig("build", "needs")
        end
        refute planned.fetch("build").key?("if") # retain the implicit success gate
        assert_equal jobs["build"].except("needs"), planned["build"].except("needs")
        assert_equal jobs.except("version", "ci", "build"), planned.except("version", "ci", "build")
      end
    end
  end

  def test_version_first_against_real_shell_steps
    # On main, with this tree's versions: main itself may have moved on.
    head = IO.popen(%w[git merge-base HEAD origin/main], &:read).strip
    RELEASES.each do |package, (file, manifest)|
      steps = YAML.safe_load_file(".github/workflows/#{file}").dig("jobs", "version", "steps")
      script = steps.find { |step| step["id"] == "version" }.fetch("run")
      tag = release(package)
      version = tag["checkout"][manifest]
      [[version, head, true], ["999.999.999", head, false], ["1.2.3-extra", head, false],
       [version, "0" * 40, false]].each do |suffix, sha, valid|
        name = "#{package}-#{suffix}"
        env = { "TAG" => name, "GITHUB_SHA" => sha, "GITHUB_OUTPUT" => File::NULL }
        out, err, status = Open3.capture3(env, "bash", "-c", script)
        assert_equal valid, status.success?, out + err
        tag["ref"] = "refs/tags/#{name}"
        tag["checkout"]["merge_base_with_main"] = nil if sha != head
        assert_equal(valid ? "reuse" : "reject", report(tag)[:decision], name)
        assert_equal ["version"], @policy.jobs.keys unless valid
      end
      tag = release(package)
      tag["checkout"].delete(manifest)
      assert_equal "reject", report(tag)[:decision]
      tag = release(package)
      tag["checkout"]["sha"] = "b" * 40
      assert_equal "reject", report(tag)[:decision]
    end
    assert_equal "ignore", report(@sample.merge("ref" => "refs/tags/cm-dev"))[:decision]
  end

  # The tag's own CI must run: no queue run was ever on the version commit.
  def test_a_version_commit_on_top_of_main_is_a_release_of_cm_alone
    main = "b" * 40
    made = lambda do |package, change = {}|
      tag = release(package, @sample.except("runs"))
      tag["checkout"].merge!("merge_base_with_main" => main, "parents" => [main],
                             "changed_files" => %w[Cargo.lock Cargo.toml], **change)
      report(tag)[:decision]
    end
    assert_equal "call", made.call("cm")
    assert_equal "reject", made.call("cm-ci")
    [{ "changed_files" => %w[Cargo.toml src/main.rs] }, { "parents" => ["c" * 40] },
     { "parents" => [main, "c" * 40] }].each { |change| assert_equal "reject", made.call("cm", change), change }
  end

  FLOOR = "github.event_name == 'merge_group' || " \
          "(github.event_name == 'push' && github.ref == 'refs/heads/main')"

  def test_the_floor_is_measured_last_and_only_on_a_landed_commit
    steps = @ci.dig("jobs", "check", "steps")
    floor = steps.last(3)
    assert(floor.all? { |s| s["name"].start_with?("Floor: ") && s["if"] == FLOOR })
    assert(steps[0...-3].none? { |s| s.key?("if") })
    fetch, measure, upload = floor
    assert_includes fetch["run"], "refs/tags/cm-*:refs/tags/cm-*"
    assert_equal "target/debug/cm api floor > semver-floor.json", measure["run"]
    assert_match(%r{\Aactions/upload-artifact@\h{40}\z}, upload["uses"])
    assert_equal %w[semver-floor semver-floor.json], upload["with"].values_at("name", "path")
  end

  # What the loop dispatches and reads back, as the README's contract has it.
  def test_dispatch_release_meets_the_loops_contract
    workflow = YAML.safe_load_file(".github/workflows/dispatch-release.yml")
    inputs = (workflow["on"] || workflow[true]).fetch("workflow_dispatch").fetch("inputs")
    assert_equal %w[publish_commit sha version], inputs.keys.sort
    assert_equal "", inputs.dig("publish_commit", "default")
    assert_equal "Release ${{ inputs.version }} ${{ inputs.publish_commit == '' && 'preview' || " \
                 "'publish' }} ${{ inputs.sha }}", workflow["run-name"]
    assert_equal({ "contents" => "read" }, workflow["permissions"])
    preview, publish = workflow["jobs"].fetch_values("preview", "publish")
    assert_equal %w[preview publish], workflow["jobs"].keys
    assert_equal "inputs.publish_commit == ''", preview["if"]
    assert_equal "inputs.publish_commit != ''", publish["if"]
    upload = preview["steps"].last.fetch("with")
    assert_equal %w[release-preview release-preview.json], upload.values_at("name", "path")
    refute_match(/git push|secrets\./, preview.to_s)
    make, token, push = publish["steps"].last(3)
    assert_match(/version-commit "\$SHA" "\$VERSION" --expect "\$PUBLISH_COMMIT"\z/, make["run"])
    assert_includes token["uses"], "actions/create-github-app-token@"
    assert_includes push.dig("env", "GH_TOKEN"), "steps.#{token['id']}.outputs.token"
    assert_includes push["run"], '"$PUBLISH_COMMIT:refs/tags/cm-$VERSION"'
  end

  # A release row lists this job alone in `jobs`, so its success must mean every other's.
  def test_the_tap_waits_for_every_other_release_job
    jobs = YAML.safe_load_file(".github/workflows/release.yml").fetch("jobs")
    assert_equal "update the Homebrew tap", jobs.dig("tap", "name")
    needs = ->(job) { [*jobs.dig(job, "needs")].flat_map { |need| [need, *needs.call(need)] } }
    assert_equal (jobs.keys - ["tap"]).sort, needs.call("tap").uniq.sort
  end
end
