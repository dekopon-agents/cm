# Run from the repository root with Ruby 3, Minitest and jq. It runs the workflow's own scripts
# with a stand-in gh, which keeps both repositories in a file, and calls nothing outside this
# checkout.
require "json"
require "minitest/autorun"
require "open3"
require "tmpdir"
require "yaml"

class TestApiDocument < Minitest::Test
  parallelize_me!

  # The world: `docs` and `log` are the API's documents and commits at each ref, newest first; `main`
  # and `next` are this repository's documents; `pull` is the open pull request, and `head` and
  # `runs` its commit and CI's runs there, newest first. Whatever of the API's no log may show has
  # "private" in it.
  GH = <<~'RUBY'
    require "json"
    require "open3"
    world = JSON.parse(File.read(ENV.fetch("WORLD")))
    args = ARGV.dup
    abort "not api" unless args.shift == "api"
    fields, method, input, filter, url, silent = {}, nil, nil, nil, nil, false
    until args.empty?
      case (arg = args.shift)
      when "-f", "-F" then key, value = args.shift.split("=", 2); fields[key] = value
      when "-X" then method = args.shift
      when "-H" then abort "accept" unless args.shift == "Accept: application/vnd.github.raw+json"
      when "--input" then input = args.shift
      when "--jq" then filter = args.shift
      when "--silent" then silent = true
      when "--paginate" then nil
      else url = arg
      end
    end
    method ||= fields.empty? && input.nil? ? "GET" : "POST"
    token = ENV.fetch("GH_TOKEN")
    world["calls"] << [method, url, token]
    File.write(ENV.fetch("WORLD"), JSON.dump(world))
    query = fields["query"].to_s[/enqueuePullRequest|timelineItems|associatedPullRequests/]
    if [url, query].compact.any? { |text| text.include?(world["fail"] || "\0") }
      puts '{"message":"private words"}' if url.include?("private")
      abort world["offline"] ? "Get \"https://api.github.com/#{url}\": dial tcp: no route to host" : "gh: No commit found for #{url} (HTTP 500)"
    end
    pull = world["pull"]
    api = "repos/o/private-repo"
    commits = ->(ref) { JSON.dump(world["log"].fetch(ref).map { |sha| { sha: sha, commit: { message: "private words" } } }) }
    abort "the wrong token" unless token == (url.start_with?(api) ? "api" : method == "GET" || %w[timelineItems associatedPullRequests].include?(query) ? "read" : "cm")
    answer =
      case "#{method} #{url}"
      when "POST graphql"
        case query
        when "associatedPullRequests"
          nodes = pull ? [pull.slice("number", "mergeable", "isInMergeQueue")] : []
          JSON.dump(data: { repository: { main: { target: { oid: "main-sha", tree: { oid: "main-tree" } } },
                                          next: world["next"] && { associatedPullRequests: { nodes: nodes } } } })
        when "timelineItems"
          abort "number" unless fields["number"] == "7"
          added = world["added"] ? [{ createdAt: world["added"] }] : []
          JSON.dump(data: { repository: { pullRequest: { timelineItems: { nodes: added } } } })
        when "enqueuePullRequest"
          abort "expectedHeadOid" unless fields["query"].include?("{pullRequestId: $pull, expectedHeadOid: $head}")
          abort "the head" unless fields.values_at("pull", "head") == ["PR_7", world["head"]]
          pull["isInMergeQueue"] = true
          world["added"] = "2026-01-01T00:20:00Z"
          "{}"
        end
      when "GET repos/o/r/pulls?state=open&base=main&head=o:api-document/next"
        JSON.dump([pull && { number: 7, node_id: "PR_7", user: { login: world["author"] },
                             head: { sha: world["head"], repo: world["fork"] ? nil : { full_name: "o/r" } } }].compact)
      when "GET repos/o/r/commits/#{world['head']}"
        JSON.dump(author: world["committer"] && { login: world["committer"] }, commit: { verification: { verified: world["signed"] } })
      when "GET repos/o/r/actions/workflows/ci.yml/runs?head_sha=#{world['head']}&event=pull_request"
        JSON.dump(workflow_runs: world["runs"])
      when "GET #{api}/git/matching-refs/tags/cm-api-?per_page=100"
        world["tags"].map { |tag| JSON.dump([{ ref: "refs/tags/#{tag}" }]) }.join # a page each
      when %r{\AGET #{api}/contents/private-path/api.json\?ref=(.+)\z} then world["docs"].fetch($1)
      when %r{\AGET #{api}/commits\?sha=([^&]+)&path=private-path/api.json&per_page=100\z} then commits[$1]
      when "GET repos/o/r/contents/openapi/cm-api.json?ref=main-sha" then world["main"]
      when "GET repos/o/r/contents/openapi/cm-api.json?ref=api-document/next" then world["next"]
      when "POST repos/o/r/git/trees"
        world["tree"] = JSON.parse(File.read(input))
        '{"sha":"new-tree"}'
      when "POST repos/o/r/git/commits"
        world["commit"] = fields
        '{"sha":"new-commit"}'
      when "POST repos/o/r/git/refs", "PATCH repos/o/r/git/refs/heads/api-document/next"
        abort "the ref" if (method == "POST") != world["next"].nil?
        abort "not forced" if method == "PATCH" && fields["force"] != "true"
        abort "ref" if method == "POST" && fields["ref"] != "refs/heads/api-document/next"
        abort "sha" unless fields["sha"] == "new-commit"
        world["next"] = world["tree"]["tree"][0]["content"]
        world["head"] = "new-commit"
        world["runs"] = []
        pull["mergeable"] = "MERGEABLE" if pull
        "{}"
      when "POST repos/o/r/pulls"
        abort "a second pull request" if pull
        world["pull"] = { "number" => 7, "mergeable" => "UNKNOWN", "isInMergeQueue" => false }.merge(fields)
        '{"number":7}'
      when "PATCH repos/o/r/pulls/7"
        pull.merge!(fields)
        if fields["state"] == "closed"
          world["closed"] = pull
          world["pull"] = nil
        end
        "{}"
      else abort "gh: Not Found (HTTP 404)"
      end
    File.write(ENV.fetch("WORLD"), JSON.dump(world))
    answer, = Open3.capture2("jq", "-r", filter, stdin_data: answer) if filter
    print answer unless silent
  RUBY

  APP = "release-app[bot]"
  GREEN = { "conclusion" => "success", "run_started_at" => "2026-01-01T00:10:00Z" }.freeze
  RED = GREEN.merge("conclusion" => "failure").freeze

  def setup
    @workflow = YAML.safe_load_file(".github/workflows/api-document.yml")
    @propose, @queue = @workflow["jobs"].values_at("propose", "queue")
  end

  def document(version, *routes)
    JSON.pretty_generate("info" => { "title" => "cm-api", "version" => version }, "paths" => routes) + "\n"
  end

  # The API's main holds documents one, two and three, and releases 0.2.9 and 0.2.16 hold the first
  # two, each with its version. This main has the first.
  def world(**changes)
    { "tags" => %w[cm-api-0.2.9 cm-api-0.2.16 cm-api-0.2.17-rc1 cm-api-0.2.2],
      "docs" => { "cm-api-0.2.16" => document("0.2.16", "one", "two"), "private-1" => document("0.1.0", "one"),
                  "private-2" => document("0.1.0", "one", "two"), "private-3" => document("0.1.0", "one", "two", "three") },
      "log" => { "cm-api-0.2.16" => %w[private-0.2.16 private-2 private-1], "main" => %w[private-3 private-2 private-1] },
      "main" => document("0.2.9", "one"), "next" => nil, "pull" => nil, "calls" => [], "author" => APP,
      "committer" => APP, "signed" => true, "head" => "old-commit", "runs" => [] }
      .merge(changes.transform_keys(&:to_s))
  end

  def pull(**changes)
    { "number" => 7, "mergeable" => "MERGEABLE", "isInMergeQueue" => false }.merge(changes.transform_keys(&:to_s))
  end

  def script(dir, step, env)
    assert_equal "bash", step["shell"]
    env = { "GITHUB_REPOSITORY" => "o/r", "RUNNER_TEMP" => dir, "GITHUB_OUTPUT" => "#{dir}/output",
            "PATH" => "#{dir}/bin:#{ENV.fetch('PATH')}" }.merge(@workflow["env"], env)
    out, result = Open3.capture2e(env, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", step["run"])
    [out, result.success?]
  end

  # Runs the block with the stand-in on `world`, which it changes, and gives the log.
  def run_on(world, ok)
    Dir.mktmpdir do |dir|
      Dir.mkdir("#{dir}/bin")
      File.write("#{dir}/bin/gh.rb", GH)
      File.write("#{dir}/bin/gh", "#!/bin/sh\nexec '#{RbConfig.ruby}' --disable=gems '#{dir}/bin/gh.rb' \"$@\"\n", perm: 0o755)
      File.write("#{dir}/world", JSON.dump(world.merge("calls" => [])))
      File.write("#{dir}/output", "")
      log, passed = yield dir
      assert_equal ok, passed, log
      refute_includes log, "private"
      world.replace(JSON.parse(File.read("#{dir}/world")))
      log
    end
  end

  # One run of `propose`. Leaves the job's output in @waiting.
  def propose(world, ok: true)
    run_on(world, ok) do |dir|
      _, compare, act = @propose["steps"].select { |step| step["run"] }
      env = { "WORLD" => "#{dir}/world" }
      log, passed = script(dir, compare, env.merge("GH_TOKEN" => "read", "API_TOKEN" => "api",
                                                   "API_REPOSITORY" => "private-repo", "API_PATH" => "private-path/api.json"))
      outputs = File.readlines("#{dir}/output", chomp: true).to_h { |line| line.split("=", 2) }
      @waiting = outputs["waiting"].to_s
      if passed && !outputs["todo"].to_s.empty?
        more, passed = script(dir, act, env.merge("GH_TOKEN" => "cm", "TODO" => outputs["todo"],
                                                  "PULL" => outputs["pull"], "VERSION" => outputs["version"]))
        log += more
      end
      [log, passed]
    end
  end

  # One run of `queue`.
  def queue(world, ok: true)
    run_on(world, ok) do |dir|
      script(dir, @queue["steps"][1], "WORLD" => "#{dir}/world", "GH_TOKEN" => "read", "QUEUE_TOKEN" => "cm", "APP" => APP)
    end
  end

  # One dispatch: `queue` follows `propose` when that says so.
  def dispatch(world)
    log = propose(world)
    @waiting == "true" ? log + queue(world) : log
  end

  def writes(world) = world["calls"].select { |_, _, token| token == "cm" }

  def test_the_same_document_opens_nothing_whatever_its_version
    same = world(main: document("0.2.15", "one", "two"))
    assert_includes propose(same), "main has the document of 0.2.16"
    assert_empty writes(same)
  end

  def test_a_new_document_opens_one_pull_request_with_that_file_whole
    new = world
    propose(new)
    file = { "path" => "openapi/cm-api.json", "mode" => "100644", "type" => "blob", "content" => new["docs"]["cm-api-0.2.16"] }
    assert_equal({ "base_tree" => "main-tree", "tree" => [file] }, new["tree"])
    assert_equal "new-tree", new["commit"]["tree"]
    assert_equal "main-sha", new["commit"]["parents[]"]
    opened = new["pull"]
    assert_equal ["Take the API document of release 0.2.16", "api-document/next", "main"], opened.values_at("title", "head", "base")
    assert_equal "#{opened['title']}\n\n#{opened['body']}", new["commit"]["message"]

    assert_includes propose(new), "#7 has the document of 0.2.16"
    assert_empty writes(new) # or CI would start again every ten minutes
  end

  def test_a_branch_left_without_a_pull_request_is_used_again
    left = world(next: document("0.2.9", "one"))
    propose(left)
    assert_equal left["docs"]["cm-api-0.2.16"], left["next"]
    assert_equal 7, left["pull"]["number"]
  end

  def test_a_newer_document_moves_the_open_pull_request
    newer = world
    propose(newer)
    newer["tags"] << "cm-api-0.3.0"
    newer["docs"]["cm-api-0.3.0"] = document("0.3.0", "one", "two", "three")
    newer["log"]["cm-api-0.3.0"] = %w[private-0.3.0 private-3 private-2 private-1]
    propose(newer)
    assert_equal newer["docs"]["cm-api-0.3.0"], newer["next"]
    assert_equal "Take the API document of release 0.3.0", newer["pull"]["title"]
    assert_equal 1, writes(newer).count { |_, url, _| url.include?("git/refs") }
    refute(writes(newer).any? { |method, url, _| [method, url] == ["POST", "repos/o/r/pulls"] })
  end

  def test_a_release_that_changes_only_the_version_moves_nothing
    still = world(next: document("0.2.15", "one", "two"), pull: pull)
    propose(still)
    assert_empty writes(still)
  end

  def test_a_conflict_moves_it_and_a_queued_one_is_left_alone
    met = world(next: document("0.2.16", "one", "two"), pull: pull(mergeable: "CONFLICTING"))
    propose(met)
    assert_equal "MERGEABLE", met["pull"]["mergeable"]

    queued = world(next: document("0.2.9", "one"), pull: pull(isInMergeQueue: true))
    assert_includes propose(queued), "in the merge queue"
    assert_equal ["graphql"], queued["calls"].map { |call| call[1] }

    queued["main"] = queued["next"]
    queued["pull"] = nil
    dispatch(queued)
    assert_equal queued["docs"]["cm-api-0.2.16"], queued["next"]
    assert_equal "Take the API document of release 0.2.16", queued["pull"]["title"]
  end

  def test_a_main_ahead_of_the_release_opens_nothing
    ahead = world(main: document("0.1.0", "one", "two", "three"))
    assert_includes propose(ahead), "main has a newer document than 0.2.16's"
    assert_empty writes(ahead)
  end

  def test_a_list_that_ends_before_the_release_stops_the_run
    long = world(main: document("0.1.0", "one", "two", "three"))
    long["log"]["main"] = %w[private-3]
    long["docs"]["private-3"] = document("0.1.0", "another")
    propose(long, ok: false)
    assert_empty writes(long)
  end

  def test_it_closes_the_pull_request_main_no_longer_needs
    [%w[one two], %w[one two three]].each do |routes|
      landed = world(main: document("0.1.0", *routes), next: document("0.2.16", "one", "two"), pull: pull)
      propose(landed)
      assert_nil landed["pull"]
      assert_equal 1, writes(landed).size
    end
  end

  def test_an_error_or_a_document_that_does_not_read_changes_nothing
    ["graphql", "matching-refs", "contents/private-path", "contents/openapi", "commits?sha=main", "ref=private-3"].each do |url|
      [true, false].each do |offline|
        failed = world(fail: url, offline: offline)
        log = propose(failed, ok: false)
        assert_match(/^::error::line \d+ of this script failed \(#{offline ? 'no HTTP status' : 'HTTP 500'}\)$/, log)
        assert_empty writes(failed), url
      end
    end
    ["", "{"].each do |text|
      broken = world
      broken["docs"]["cm-api-0.2.16"] = text
      assert_includes propose(broken, ok: false), "::error::line"
      assert_empty writes(broken)
    end
    propose(world(tags: []), ok: false)
  end

  def test_a_run_that_stopped_half_way_is_finished_by_the_next
    ["git/trees", "git/commits", "git/refs", "r/pulls"].each do |url|
      stopped = world(fail: url)
      propose(stopped, ok: false)
      assert_nil stopped["pull"]
      stopped.delete("fail")
      propose(stopped)
      assert_equal stopped["docs"]["cm-api-0.2.16"], stopped["next"]
      assert_equal 7, stopped["pull"]["number"]
    end
  end

  def test_when_it_runs_and_what_its_tokens_can_do
    on = @workflow["on"] || @workflow[true]
    refute on.key?("schedule")
    assert on.key?("workflow_dispatch")
    assert_equal({ "workflows" => ["CI"], "types" => ["completed"], "branches" => ["api-document/next"] }, on["workflow_run"])
    assert_equal "CI", YAML.safe_load_file(".github/workflows/ci.yml", aliases: true)["name"]
    assert_equal({ "contents" => "read", "pull-requests" => "read", "actions" => "read" }, @workflow["permissions"])
    assert_equal({ "group" => "api-document", "cancel-in-progress" => false }, @workflow["concurrency"])

    _, read, _, write, act = @propose["steps"]
    tokens = [read, write, @queue["steps"][0]].map do |step|
      step["with"].select { |key, _| key == "repositories" || key.start_with?("permission-") }
    end
    writer = { "repositories" => "cm", "permission-contents" => "write", "permission-pull-requests" => "write" }
    assert_equal [{ "repositories" => "${{ secrets.API_DOCUMENT_REPOSITORY }}", "permission-contents" => "read" }, writer, writer], tokens
    assert_equal ["steps.compare.outputs.todo != ''"] * 2, [write["if"], act["if"]]
    (@propose["steps"] + @queue["steps"]).each { |step| refute_includes step["run"].to_s, "${{" }
  end

  def test_where_the_document_is_comes_from_secrets_and_without_them_no_token_is_made
    assert_equal({ "API_REPOSITORY" => "${{ secrets.API_DOCUMENT_REPOSITORY }}", "API_PATH" => "${{ secrets.API_DOCUMENT_PATH }}" },
                 @propose["env"])
    look = @propose["steps"][0]
    [["", ""], ["", "path"], ["repo", ""], %w[repo path]].each do |repository, path|
      log, passed = script(Dir.tmpdir, look, "API_REPOSITORY" => repository, "API_PATH" => path)
      assert_equal [repository, path] == %w[repo path], passed
      assert_includes log, "API_DOCUMENT_REPOSITORY and API_DOCUMENT_PATH" unless passed
    end
  end

  def test_when_each_job_runs
    run = "github.event.workflow_run"
    assert_equal "github.event_name != 'workflow_run'", @propose["if"]
    assert_equal({ "waiting" => "${{ steps.compare.outputs.waiting }}" }, @propose["outputs"])
    assert_equal "propose", @queue["needs"]
    assert_equal "!cancelled() && (needs.propose.outputs.waiting == 'true' || github.event_name == 'workflow_run' && " \
                 "#{run}.conclusion == 'success' && #{run}.event == 'pull_request' && " \
                 "#{run}.head_repository.full_name == github.repository)", @queue["if"]
  end

  def waiting(**changes) = world(next: document("0.2.16", "one", "two"), pull: pull, runs: [GREEN], **changes)

  def test_a_green_pull_request_is_queued_once
    green = waiting
    assert_includes queue(green), "#7 is in the merge queue"
    assert green["pull"]["isInMergeQueue"]

    green["pull"]["isInMergeQueue"] = false # the queue dropped it
    assert_includes dispatch(green), "if it was dropped, run CI on it again"
    assert_empty writes(green)

    green["runs"] = [GREEN.merge("run_started_at" => "2026-01-01T00:30:00Z")]
    dispatch(green)
    assert green["pull"]["isInMergeQueue"]
  end

  def test_a_queue_job_that_failed_is_made_good_by_the_next_dispatch
    ["r/pulls", "commits/old-commit", "ci.yml/runs", "timelineItems", "enqueuePullRequest"].each do |url|
      missed = waiting(fail: url)
      queue(missed, ok: false)
      refute missed["pull"]["isInMergeQueue"]
      missed.delete("fail")
      dispatch(missed)
      assert missed["pull"]["isInMergeQueue"], url
    end
  end

  def test_from_a_new_document_to_the_queue_by_dispatches_alone
    new = world
    dispatch(new)
    assert_includes dispatch(new), "CI has not passed on #7 at new-commit"
    new["runs"] = [GREEN]
    dispatch(new)
    assert new["pull"]["isInMergeQueue"]
  end

  def test_any_other_pull_request_or_commit_waits
    [{ pull: nil }, { author: "someone" }, { fork: true }, { committer: "someone" }, { committer: nil }, { signed: false },
     { runs: [] }, { runs: [RED] }, { runs: [RED, GREEN] }, { runs: [GREEN.merge("conclusion" => nil)] }].each do |change|
      other = waiting(**change)
      assert_includes queue(other), "::notice::"
      assert_empty writes(other), change
    end
  end
end
