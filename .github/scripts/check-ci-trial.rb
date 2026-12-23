# Run offline and before publishing any comparison. Match the actual commands,
# including their target and environment, even when the step names still match.
require "yaml"

ci, trial = %w[ci ci-trial].map do |name|
  YAML.safe_load_file(".github/workflows/#{name}.yml", aliases: true)
end

def check(condition, message)
  abort "**No comparison.** #{message}" unless condition
end

events = trial["on"] || trial[true] # YAML 1.1
read = { "contents" => "read" }
check(events == { "push" => { "branches" => ["ci-trial/**"] } }, "Unexpected trigger.")
check(trial["permissions"] == read && trial["env"] == ci["env"], "Permissions or environment changed.")
check(!trial.to_s.include?("secrets."), "Trial uses a secret.")
jobs = trial.fetch("jobs")
baseline = ci.fetch("jobs").fetch("check")
# The floor's steps run on landed commits alone, never on a trial's branch.
checkout, toolchain, cache, *validation = baseline.fetch("steps").reject { |s| s["name"]&.start_with?("Floor: ") }
check(ci["jobs"].size == 1, "Check new CI jobs: #{ci['jobs'].keys.join(', ')}.")

# The host build and smoke check have separate timers in the trial.
commands = validation.flat_map do |step|
  step.fetch("run", step["uses"]).lines.map { |line| [line.chomp, step.except("run", "name")] }
end
seed = %w[serial host musl].to_h { |role| [role, jobs.fetch("seed_#{role}").fetch("steps")] }
seed.each do |role, steps|
  setup = steps.take(3).map { |s| s.except("name", "id") }
  check(setup.take(2) == [checkout, toolchain], "#{role} missing CI checkout or toolchain.")
  check(setup.last["uses"] == cache["uses"] && setup.last.dig("with", "key") == cache.dig("with", "key"),
        "#{role} missing CI Rust cache setup.")
  inputs = setup.last.fetch("with")
  check(inputs["prefix-key"] == "ci-trial-${{ github.run_id }}-${{ github.run_attempt }}-${{ startsWith(github.job, 'cold') && github.job || env.ROLE }}" &&
        inputs["shared-key"] == '${{ env.ROLE }}' && inputs["save-if"] == "${{ startsWith(github.job, 'seed') }}",
        "#{role} cache isolation changed.")
  verify = steps.fetch(3)
  check(steps.take(4) == seed["serial"].take(4) && verify["name"] == "Verify cache" &&
        verify.dig("env", "HIT") == '${{ steps.cache.outputs.cache-hit }}' &&
        verify.dig("env", "WARM") == "${{ startsWith(github.job, 'warm') }}",
        "#{role} missing cache verification.")
end

previous = %w[seed_serial seed_host seed_musl]
expected = previous.to_h { |name| [name, nil] }
%w[cold1 cold2 cold3 warm1 warm2 warm3].each_with_index do |pair, index|
  schedules = [%w[serial], %w[host musl]]
  schedules.reverse! if index.odd?
  schedules.each do |roles|
    names = roles.map { |role| "#{pair}_#{role}" }
    actual = names.flat_map do |name|
      job = jobs.fetch(name)
      expected[name] = previous
      job.fetch("steps").drop(4).flat_map do |step|
        step.fetch("run").lines.map { |line| [line.chomp, step.except("run", "name")] }
      end
    end
    missing = (commands - actual).map(&:first)
    check(actual == commands, "#{names.join(' + ')} missing or changed CI commands: `#{missing.join(' / ')}`.")
    previous = names
  end
end
check(jobs.keys.sort == (expected.keys + ["report"]).sort, "Unexpected jobs.")
expected.each do |name, needs|
  role = name.split("_").last
  check(jobs[name] == {
    "runs-on" => baseline["runs-on"], "env" => { "ROLE" => role }, "steps" => seed.fetch(role),
    "if" => '${{ !cancelled() && !github.event.deleted }}', "needs" => needs
  }.compact, "Unexpected dependencies, setup, permissions or phases for #{name}.")
end
report = jobs.fetch("report")
check(report["needs"] == previous && report["permissions"] == read.merge("actions" => "read") &&
      report["if"] == '${{ always() && !github.event.deleted }}', "Report guard or permissions changed.")
puts "Both schedules cover CI on #{baseline['runs-on']}."
