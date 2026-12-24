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

  HEAD = "a" * 40
  APP = { "login" => "release-app[bot]" }
  PULL = { "node_id" => "PR_1", "state" => "open", "user" => APP, "base" => { "ref" => "main" },
           "head" => { "sha" => HEAD, "ref" => "api-document/next", "repo" => { "full_name" => "o/r" } } }
  COMMIT = { "author" => APP, "commit" => { "verification" => { "verified" => true } } }

  # The world: `docs` and `log` are the API's documents and commits at each ref, newest first; `main`
  # and `next` are this repository's documents; `pull` is the open pull request.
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
    if url.include?(world["fail"] || "\0")
      puts '{"message":"private words"}' if url.include?("campaign-trail")
      abort "gh: Server Error (HTTP 500)"
    end
    pull = world["pull"]
    trail = "repos/dekopon-agents/campaign-trail"
    commits = ->(ref) { JSON.dump(world["log"].fetch(ref).map { |sha| { sha: sha, commit: { message: "private words" } } }) }
    abort "the wrong token" unless token == (url.start_with?(trail) ? "api" : method == "GET" || url == "graphql" ? "read" : "cm")
    answer =
      case "#{method} #{url}"
      when "POST graphql"
        nodes = pull ? [pull.slice("number", "mergeable", "isInMergeQueue")] : []
        JSON.dump(data: { repository: { main: { target: { oid: "main-sha", tree: { oid: "main-tree" } } },
                                        next: world["next"] && { associatedPullRequests: { nodes: nodes } } } })
      when "GET #{trail}/git/matching-refs/tags/cm-api-?per_page=100"
        world["tags"].map { |tag| JSON.dump([{ ref: "refs/tags/#{tag}" }]) }.join # a page each
      when %r{\AGET #{trail}/contents/campaign-api/openapi/cm-api.json\?ref=(.+)\z} then world["docs"].fetch($1)
      when %r{\AGET #{trail}/commits\?sha=([^&]+)&path=campaign-api/openapi/cm-api.json&per_page=\d+\z} then commits[$1]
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
      "docs" => { "cm-api-0.2.16" => document("0.2.16", "one", "two"), "one" => document("0.1.0", "one"),
                  "two" => document("0.1.0", "one", "two"), "three" => document("0.1.0", "one", "two", "three") },
      "log" => { "cm-api-0.2.16" => %w[release-0.2.16 two one], "main" => %w[three two one] },
      "main" => document("0.2.9", "one"), "next" => nil, "pull" => nil, "calls" => [] }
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

  # One run of `propose` on `world`, which it changes. Gives the log.
  def propose(world, ok: true)
    Dir.mktmpdir do |dir|
      Dir.mkdir("#{dir}/bin")
      File.write("#{dir}/bin/gh.rb", GH)
      File.write("#{dir}/bin/gh", "#!/bin/sh\nexec '#{RbConfig.ruby}' --disable=gems '#{dir}/bin/gh.rb' \"$@\"\n", perm: 0o755)
      File.write("#{dir}/world", JSON.dump(world.merge("calls" => [])))
      File.write("#{dir}/output", "")
      compare, act = @propose["steps"].select { |step| step["run"] }
      env = { "WORLD" => "#{dir}/world" }
      log, passed = script(dir, compare, env.merge("GH_TOKEN" => "read", "API_TOKEN" => "api"))
      outputs = File.readlines("#{dir}/output", chomp: true).to_h { |line| line.split("=", 2) }
      if passed && !outputs["todo"].to_s.empty?
        more, passed = script(dir, act, env.merge("GH_TOKEN" => "cm", "TODO" => outputs["todo"],
                                                  "PULL" => outputs["pull"], "VERSION" => outputs["version"]))
        log += more
      end
      assert_equal ok, passed, log
      refute_includes log, "private words"
      world.replace(JSON.parse(File.read("#{dir}/world")))
      log
    end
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
    newer["log"]["cm-api-0.3.0"] = %w[release-0.3.0 three two one]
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
  end

  def test_a_main_ahead_of_the_release_opens_nothing
    ahead = world(main: document("0.1.0", "one", "two", "three"))
    assert_includes propose(ahead), "main has a newer document than 0.2.16's"
    assert_empty writes(ahead)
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
    ["graphql", "matching-refs", "contents/campaign-api", "contents/openapi", "commits?sha=main"].each do |url|
      failed = world(fail: url)
      propose(failed, ok: false)
      assert_empty writes(failed), url
    end
    ["", "{"].each do |text|
      broken = world
      broken["docs"]["cm-api-0.2.16"] = text
      propose(broken, ok: false)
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
    assert_equal [{ "cron" => "3-59/10 * * * *" }], on["schedule"]
    assert on.key?("workflow_dispatch")
    assert_equal({ "workflows" => ["CI"], "types" => ["completed"], "branches" => ["api-document/next"] }, on["workflow_run"])
    assert_equal "CI", YAML.safe_load_file(".github/workflows/ci.yml")["name"]
    assert_equal({ "contents" => "read", "pull-requests" => "read" }, @workflow["permissions"])

    read, _, write, act = @propose["steps"]
    tokens = [read, write, @queue["steps"][0]].map do |step|
      step["with"].select { |key, _| key == "repositories" || key.start_with?("permission-") }
    end
    writer = { "repositories" => "cm", "permission-contents" => "write", "permission-pull-requests" => "write" }
    assert_equal [{ "repositories" => "campaign-trail", "permission-contents" => "read" }, writer, writer], tokens
    assert_equal ["steps.compare.outputs.todo != ''"] * 2, [write["if"], act["if"]]
    (@propose["steps"] + @queue["steps"]).each { |step| refute_includes step["run"].to_s, "${{" }
  end

  def test_only_a_green_pull_request_run_of_this_repository_is_queued
    run = "github.event.workflow_run"
    assert_equal ["github.event_name == 'workflow_run'", "#{run}.conclusion == 'success'", "#{run}.event == 'pull_request'",
                  "#{run}.head_repository.full_name == github.repository"], @queue["if"].split(" && ")
    assert_equal "github.event_name != 'workflow_run'", @propose["if"]
  end

  # One run of `queue` at HEAD. Gives its log, whether it passed and the calls it made.
  def queue(pulls: [PULL], commit: COMMIT, status: 0)
    Dir.mktmpdir do |dir|
      Dir.mkdir("#{dir}/bin")
      { "pulls" => JSON.dump(pulls), "commit" => JSON.dump(commit), "calls" => "" }
        .each { |name, text| File.write("#{dir}/#{name}", text) }
      File.write("#{dir}/bin/gh", <<~SH, perm: 0o755)
        #!/bin/sh
        printf '%s\\n' "$*" >> '#{dir}/calls'
        case "$2" in
          repos/o/r/commits/#{HEAD}/pulls) cat '#{dir}/pulls' ;;
          repos/o/r/commits/#{HEAD}) cat '#{dir}/commit' ;;
        esac
        exit #{status}
      SH
      log, passed = script(dir, @queue["steps"][1], "HEAD" => HEAD, "APP" => APP["login"])
      [log, passed, File.read("#{dir}/calls")]
    end
  end

  def test_the_apps_pull_request_is_queued_at_the_commit_ci_passed_on
    log, passed, calls = queue(pulls: [PULL.merge("state" => "closed", "node_id" => "PR_0"), PULL])
    assert passed, log
    assert_includes calls, "api graphql -f pull=PR_1 -f head=#{HEAD} -f query="
    assert_includes calls, "enqueuePullRequest(input: {pullRequestId: $pull, expectedHeadOid: $head})"
  end

  def test_any_other_pull_request_or_commit_waits
    head = PULL["head"]
    others = [{ "state" => "closed" }, { "user" => { "login" => "someone" } }, { "base" => { "ref" => "topic" } },
              { "head" => head.merge("sha" => "b" * 40) }, { "head" => head.merge("ref" => "topic") },
              { "head" => head.merge("repo" => { "full_name" => "fork/r" }) }, { "head" => head.merge("repo" => nil) }]
             .map { |change| { pulls: [PULL.merge(change)] } }
    commits = [COMMIT.merge("author" => { "login" => "someone" }), COMMIT.merge("author" => nil),
               { "author" => APP, "commit" => { "verification" => { "verified" => false } } }].map { |commit| { commit: commit } }
    [{ pulls: [] }, *others, *commits].each do |other|
      log, passed, calls = queue(**other)
      assert passed, log
      assert_includes log, "::notice::"
      refute_includes calls, "graphql", other
    end
    refute queue(status: 1)[1]
  end
end
