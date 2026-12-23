# Offline decision model only. See ../ci-policy.md for the observation format.
require "digest"
require "json"
require "time"
require "yaml"

class CIPolicy
  REPO = "dekopon-agents/cm"
  MAIN = "refs/heads/main"
  CI = ".github/workflows/ci.yml"
  WARMER = ".github/workflows/warm-rust-cache.yml"
  RELEASES = { "cm" => "release.yml", "cm-ci" => "release-cm-ci.yml" }
  SHA = /\A[0-9a-f]{40}\z/
  attr_reader :jobs

  def initialize(sample, now: Time.now)
    @sample = sample
    @now = now
    @ci = YAML.safe_load_file(CI)
    @checks = @ci.fetch("jobs").values.map { |job| job.fetch("name") }
  end

  def report
    @jobs = {}
    event = @sample["event_name"]
    ref = @sample["ref"]
    case event
    when "pull_request", "merge_group", "workflow_call"
      events(@ci).fetch(event)
      @jobs = @ci.fetch("jobs")
      { workflow: CI, decision: "run", checks: @checks,
        cancel_run_ids: event == "pull_request" ? obsolete_pr_runs : [] }
    when "push"
      if ref == MAIN && events(@ci).dig("push", "branches").include?("main")
        main
      elsif ref.is_a?(String) && ref.start_with?("refs/tags/")
        release(ref.delete_prefix("refs/tags/"))
      else
        { decision: "ignore" }
      end
    else
      { decision: "ignore" }
    end
  end

  private

  def events(workflow)
    workflow["on"] || workflow.fetch(true) # Psych's YAML 1.1 "on"
  end

  # Replaying an older run must not cancel the current head, or any other PR.
  def obsolete_pr_runs
    number = @sample["number"]
    current = @sample["run_number"]
    head = @sample["head_sha"]
    return [] unless @sample["repository"] == REPO && positive_id?(number) && positive_id?(current) &&
                     commit?(head) && @sample["active_runs"].is_a?(Array)

    @sample["active_runs"].filter_map do |run|
      next unless run.is_a?(Hash) && run["event"] == "pull_request" && run["path"] == CI &&
                  run["repository"].is_a?(Hash) && run["repository"]["full_name"] == REPO &&
                  %w[queued in_progress].include?(run["status"]) && positive_id?(run["id"]) &&
                  positive_id?(run["run_number"]) && run["run_number"] < current &&
                  commit?(run["head_sha"]) && run["head_sha"] != head

      prs = run["pull_requests"]
      run["id"] if prs.is_a?(Array) && prs.size == 1 && prs.first.is_a?(Hash) && prs.first["number"] == number
    end
  end

  def main
    evidence = {
      queue_only: observe { queue_policy },
      proof: observe { proof },
      consumers: observe { consumers },
      cache: observe { cache }
    }
    retire = evidence.values.all? { |result| result == "verified" }
    @jobs = @ci.fetch("jobs") unless retire
    { workflow: CI, decision: retire ? "omit" : "run", checks: retire ? [] : @checks,
      evidence: evidence, costs: costs(retire) }
  end

  def release(tag)
    RELEASES.each do |package, file|
      path = ".github/workflows/#{file}"
      workflow = YAML.safe_load_file(path)
      next unless events(workflow).dig("push", "tags").any? { |glob| File.fnmatch?(glob, tag, File::FNM_PATHNAME) }

      source = workflow.fetch("jobs")
      raise "unexpected CI caller" unless source.dig("ci", "uses") == "./#{CI}"

      @jobs = { "version" => source.fetch("version").except("needs") }
      return { workflow: path, decision: "reject", jobs: @jobs.keys } unless valid_version?(package, tag)

      reason = observe { proof }
      reuse = reason == "verified"
      # Omit the call only on proof. Never treat a skipped or missing call as success.
      @jobs["ci"] = source.fetch("ci").merge("needs" => "version") unless reuse
      build_needs = @jobs.keys
      @jobs.merge!(source.except("version", "ci"))
      @jobs.fetch("build")["needs"] = build_needs
      return { workflow: path, decision: reuse ? "reuse" : "call", proof: reason,
               jobs: @jobs.keys, build_needs: build_needs, costs: costs(reuse) }
    end
    { decision: "ignore" }
  end

  # Model the existing version step on the checked-out, peeled commit.
  def valid_version?(package, tag)
    checkout = @sample["checkout"]
    sha = @sample["sha"]
    manifest = package == "cm" ? "Cargo.toml" : "cm-ci/Cargo.toml"
    match = /\A#{Regexp.escape(package)}-([0-9]+\.[0-9]+\.[0-9]+)\z/.match(tag)
    match && commit?(sha) && checkout.is_a?(Hash) && checkout["sha"] == sha &&
      (checkout["merge_base_with_main"] == sha || (package == "cm" && version_commit?(checkout))) &&
      checkout[manifest] == match[1]
  end

  # One commit on top of main that changes only cm's version, as dispatch-release.yml makes it.
  def version_commit?(checkout)
    parents = checkout["parents"]
    files = checkout["changed_files"]
    parents.is_a?(Array) && parents.size == 1 && commit?(parents.first) &&
      checkout["merge_base_with_main"] == parents.first &&
      files.is_a?(Array) && (files - %w[Cargo.toml Cargo.lock]).empty?
  end

  def costs(saved)
    measurements = @sample["measurements"] || {}
    seconds = lambda do |key|
      n = measurements[key] if measurements.is_a?(Hash)
      n if n.is_a?(Numeric) && n.finite? && n >= 0
    end
    ci = seconds.call("ci_runner_seconds")
    { potential_saved_runner_seconds: saved ? ci : 0, retained_ci_runner_seconds: saved ? 0 : ci,
      pre_merge_delay_seconds: seconds.call("pre_merge_delay_seconds"),
      warmer_runner_seconds: seconds.call("warmer_runner_seconds"),
      cache_transfer_bytes: seconds.call("cache_transfer_bytes") }
  end

  def positive_id?(id)
    id.is_a?(Integer) && id.positive?
  end

  def commit?(sha)
    sha.is_a?(String) && SHA.match?(sha) && sha != "0" * 40
  end

  def timestamp(value)
    Time.iso8601(value)
  end

  # A missing section or malformed API response never establishes equivalence.
  def observe
    return "different repository" unless @sample["repository"] == REPO
    return "stale snapshot" unless (@now - 3600..@now).cover?(timestamp(@sample.fetch("observed_at")))

    yield
  rescue KeyError, TypeError, ArgumentError, NoMethodError
    "unknown"
  end

  def queue_policy
    policy = @sample.fetch("policy")
    return "incomplete policy" unless policy["ref"] == MAIN && policy["complete"] == true &&
                                      policy["enforcement"] == "active"
    return "bypass possible" unless policy["bypass_actors"] == []

    rules = policy.fetch("rules")
    types = rules.map { |rule| rule.fetch("type") }
    return "direct landing possible" unless (%w[pull_request merge_queue] - types).empty?

    required = rules.select { |r| r["type"] == "required_status_checks" }.flat_map do |rule|
      rule.fetch("parameters").fetch("required_status_checks").map { |check| check.fetch("context") }
    end
    (@checks - required).empty? ? "verified" : "missing required check"
  end

  def consumers
    inventory = @sample.fetch("consumers")
    return "incomplete inventory" unless inventory["complete"] == true

    dependencies = inventory.fetch("main_run")
    return "unknown" unless dependencies.is_a?(Array)

    pending = dependencies.reject do |d|
      d["alternative_verified"] == true && d["alternative"].is_a?(String) && !d["alternative"].strip.empty?
    end
    pending.empty? ? "verified" : "still required by #{pending.map { |d| d.fetch('name') }.join(', ')}"
  end

  def successful?(item)
    item["status"] == "completed" && item["conclusion"] == "success"
  end

  def proof
    sha = @sample["sha"]
    return "invalid commit" unless commit?(sha)
    return "nonstandard push" unless @sample["forced"] == false && @sample["deleted"] == false

    # Latest runs filtered by workflow, merge_group and head_sha, without a success filter.
    listing = @sample.fetch("runs")
    runs = listing.fetch("workflow_runs")
    return "missing or ambiguous run" unless listing["total_count"] == 1 && runs.size == 1

    run = runs.first
    workflow = @sample.fetch("workflow")
    return "wrong source" unless run.dig("repository", "full_name") == REPO &&
                                 run.dig("head_repository", "full_name") == REPO &&
                                 run["head_sha"] == sha && run["event"] == "merge_group" &&
                                 run.fetch("head_branch").start_with?("gh-readonly-queue/main/")
    return "wrong workflow" unless workflow["path"] == CI && run["path"] == CI &&
                                   positive_id?(workflow["id"]) && run["workflow_id"] == workflow["id"] &&
                                   run["name"] == @ci["name"] &&
                                   run["definition_sha256"] == Digest::SHA256.file(CI).hexdigest
    return "unsuccessful run" unless positive_id?(run["id"]) && positive_id?(run["run_attempt"]) && successful?(run)
    observed = timestamp(@sample["observed_at"])
    created = timestamp(run.fetch("created_at"))
    updated = timestamp(run.fetch("updated_at"))
    return "expired or inconsistent run" unless @now - 7 * 86_400 <= created && created <= updated && updated <= observed

    page = @sample.fetch("jobs")
    jobs = page.fetch("jobs")
    return "incomplete jobs" unless page["total_count"] == @checks.size &&
                                    jobs.map { |job| job.fetch("name") }.sort == @checks.sort
    jobs.each do |job|
      return "unrelated job" unless job["run_id"] == run["id"] && job["run_attempt"] == run["run_attempt"] &&
                                    job["head_sha"] == sha && job["workflow_name"] == @ci["name"]
      return "unsuccessful job" unless successful?(job)

      expected = @ci.fetch("jobs").fetch("check").fetch("steps").drop(3).map do |step|
        step["name"] || "Run #{step.fetch('run')}"
      end
      validation = job.fetch("steps").select { |s| expected.include?(s["name"]) }
      return "incomplete validation" unless validation.map { |s| s["name"] } == expected &&
                                            validation.all? { |s| successful?(s) }
    end
    "verified"
  end

  def cache
    log = @sample.fetch("cache")
    return "unconfirmed attribution" unless log["complete"] == true && log["absent_before"] == true &&
                                            log["warmer_enabled"] == true
    entry = log.fetch("entry")
    key = entry.fetch("key")
    return "unknown entry" unless entry["ref"] == MAIN && positive_id?(entry["id"]) &&
                                  positive_id?(entry["size_in_bytes"]) && !key.strip.empty? &&
                                  !entry.fetch("version").strip.empty?

    uploads = log.fetch("uploads")
    return "ambiguous upload" unless uploads.all? { |u| %w[saved not_saved].include?(u["result"]) }

    winners = uploads.select { |upload| upload["result"] == "saved" }
    winner = winners.first
    return "no unique warmer save" unless winners.size == 1 && winner["path"] == WARMER &&
                                          positive_id?(winner["run_id"]) && positive_id?(winner["run_attempt"]) &&
                                          winner["key"] == key && winner["version"] == entry["version"] &&
                                          winner["entry_id"] == entry["id"]
    created = timestamp(entry["created_at"])
    readers = log.fetch("readers")
    return "missing readers" unless readers.map { |r| r["event"] }.sort == %w[merge_group pull_request]

    readers.each do |reader|
      return "missing exact restore" unless reader["path"] == CI && reader["requested"] == key &&
                                            reader["restored"] == key && reader["entry_id"] == entry["id"] &&
                                            reader["version"] == entry["version"] &&
                                            created < timestamp(reader["at"]) &&
                                            timestamp(reader["at"]) <= timestamp(@sample["observed_at"])
    end
    "verified"
  end
end

if $PROGRAM_NAME == __FILE__
  abort "usage: ruby #{$PROGRAM_NAME} snapshot.json [as-of-UTC]" unless (1..2).cover?(ARGV.size)
  sample = JSON.parse(File.read(ARGV[0]))
  now = ARGV[1] ? Time.iso8601(ARGV[1]) : Time.now
  puts JSON.pretty_generate(CIPolicy.new(sample, now: now).report)
end
