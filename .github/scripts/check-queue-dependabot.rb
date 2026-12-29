# Run from the repository root with Ruby 3, Minitest and jq. It runs the workflow's own scripts
# with a stand-in gh and cargo, and calls nothing outside this checkout.
require "json"
require "minitest/autorun"
require "open3"
require "tmpdir"
require "yaml"

class TestQueueDependabot < Minitest::Test
  HEAD = "a" * 40
  BOT = { "login" => "dependabot[bot]" }
  PULL = { "node_id" => "PR_1", "state" => "open", "user" => BOT, "base" => { "ref" => "main" },
           "head" => { "sha" => HEAD, "ref" => "dependabot/cargo/patch-0123456789" } }
  COMMIT = { "author" => BOT, "commit" => { "message" => "Bump examplelib\n\n$(false) `false`",
                                            "verification" => { "verified" => true } } }

  def setup
    @workflow = YAML.safe_load_file(".github/workflows/queue-dependabot.yml")
    @job = @workflow.dig("jobs", "queue")
    @steps = @job["steps"]
  end

  def test_updates_are_weekly_with_patches_and_minors_apart
    config = YAML.safe_load_file(".github/dependabot.yml")
    assert_equal %w[cargo github-actions], config["updates"].map { |update| update["package-ecosystem"] }
    config["updates"].each do |update|
      assert_equal "/", update["directory"]
      assert_equal({ "interval" => "weekly" }, update["schedule"])
      assert_equal [["patch"], ["minor"]], update["groups"].values.map { |group| group["update-types"] }
      refute update.key?("cooldown") # Dependabot's own days apply
    end
  end

  def test_it_acts_on_a_green_pull_request_run_of_dependabots_and_reads_only
    assert_equal({ "workflow_run" => { "workflows" => ["CI"], "types" => ["completed"] } },
                 @workflow["on"] || @workflow[true])
    assert_equal "CI", YAML.safe_load_file(".github/workflows/ci.yml", aliases: true)["name"]
    assert_equal({ "contents" => "read", "pull-requests" => "read" }, @workflow["permissions"])
    refute @job.key?("permissions")
    run = "github.event.workflow_run"
    assert_equal ["#{run}.conclusion == 'success'", "#{run}.event == 'pull_request'",
                  "#{run}.actor.login == 'dependabot[bot]'"], @job["if"].split(" && ")
    checkout, *others = @steps.select { |step| step["uses"]&.start_with?("actions/checkout@") }
    assert_empty others
    assert_equal({ "ref" => "main", "persist-credentials" => false }, checkout["with"])
    @steps.each { |step| refute_includes step["run"].to_s, "${{" } # nothing from outside in a script
  end

  def test_each_step_waits_for_the_answer_before_it
    ifs = @steps.map { |step| step["if"] }
    found = "steps.pull.outputs.id != ''"
    patch = "steps.only.outputs.patches == 'yes'"
    assert_equal [nil, found, found, found, found, patch, patch], ifs
    token = @steps[5]["with"]
    assert_equal({ "permission-contents" => "write", "permission-pull-requests" => "write" },
                 token.select { |key, _| key.start_with?("permission-") })
    assert_equal "cm", token["repositories"]
  end

  # Runs step `at` with `files` in the runner's folder. gh answers a read from the fixtures.
  def step(at, pulls: [], commit: {}, answer: "", status: 0, files: {}, env: {})
    Dir.mktmpdir do |dir|
      { "pulls" => JSON.dump(pulls), "commit" => JSON.dump(commit), "output" => "", "calls" => "" }
        .merge(files).each { |name, text| File.write("#{dir}/#{name}", text) }
      File.write("#{dir}/gh", <<~SH, perm: 0o755)
        #!/bin/sh
        printf '%s\\n' "$*" >> '#{dir}/calls'
        [ #{status} = 0 ] || exit #{status}
        case "$2" in
          repos/o/r/commits/#{HEAD}/pulls) cat '#{dir}/pulls' ;;
          repos/o/r/commits/#{HEAD}) cat '#{dir}/commit' ;;
        esac
      SH
      File.write("#{dir}/cargo", <<~SH, perm: 0o755)
        #!/bin/sh
        printf '%s\\n' "$*" >> '#{dir}/calls'
        cat >> '#{dir}/calls'
        echo '#{answer}'
        exit #{status}
      SH
      env = { "PATH" => "#{dir}:#{ENV.fetch('PATH')}", "GITHUB_REPOSITORY" => "o/r", "HEAD" => HEAD,
              "RUNNER_TEMP" => dir, "GITHUB_OUTPUT" => "#{dir}/output" }.merge(env)
      assert_equal "bash", @steps[at]["shell"]
      out, result = Open3.capture2e(env, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", @steps[at]["run"])
      message = "#{dir}/message"
      { ok: result.success?, out: out, output: File.read("#{dir}/output"), calls: File.read("#{dir}/calls"),
        message: (File.read(message) if File.exist?(message)) }
    end
  end

  def test_only_dependabots_open_cargo_pull_request_at_the_checked_commit_is_found
    found = step(0, pulls: [PULL.merge("state" => "closed", "node_id" => "PR_0"), PULL], commit: COMMIT)
    assert found[:ok], found[:out]
    assert_equal "id=PR_1\n", found[:output]
    assert_equal COMMIT.dig("commit", "message") + "\n", found[:message]
    head = PULL["head"]
    [{ "state" => "closed" }, { "user" => { "login" => "someone" } }, { "base" => { "ref" => "topic" } },
     { "head" => head.merge("sha" => "b" * 40) },
     { "head" => head.merge("ref" => "dependabot/github_actions/patch-0123456789") },
     { "head" => head.merge("ref" => "topic") }].each do |change|
      other = step(0, pulls: [PULL.merge(change)], commit: COMMIT)
      assert other[:ok], other[:out]
      assert_empty other[:output], change
      assert_includes other[:out], "::notice::"
    end
    assert_empty step(0, commit: COMMIT)[:output]
  end

  def test_a_commit_that_is_not_dependabots_or_not_verified_waits
    [COMMIT.merge("author" => { "login" => "someone" }), COMMIT.merge("author" => nil),
     COMMIT.merge("commit" => COMMIT["commit"].merge("verification" => { "verified" => false }))].each do |commit|
      other = step(0, pulls: [PULL], commit: commit)
      assert other[:ok], other[:out]
      assert_empty other[:output]
      assert_includes other[:out], "waits for a person"
    end
  end

  def test_the_answer_is_cm_cis_for_the_message
    %w[yes no].each do |answer|
      asked = step(4, answer: answer, files: { "message" => "the message" })
      assert_equal "patches=#{answer}\n", asked[:output], asked[:out]
      assert_equal "run --locked --quiet -p cm-ci -- dependabot-patch\nthe message", asked[:calls]
    end
  end

  def test_the_pull_request_is_queued_at_the_checked_commit
    queued = step(6, env: { "PULL" => "PR_1" })
    assert queued[:ok], queued[:out]
    assert_includes queued[:calls], "api graphql -f pull=PR_1 -f head=#{HEAD} -f query="
    assert_includes queued[:calls], "enqueuePullRequest(input: {pullRequestId: $pull, expectedHeadOid: $head})"
  end

  def test_an_error_fails_the_run_and_gives_no_answer
    [0, 4, 6].each do |at|
      failed = step(at, pulls: [PULL], commit: COMMIT, status: 1, files: { "message" => "" }, env: { "PULL" => "PR_1" })
      refute failed[:ok]
      assert_empty failed[:output]
    end
  end
end
