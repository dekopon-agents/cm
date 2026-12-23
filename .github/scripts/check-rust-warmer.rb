# Run from the repository root with Ruby 3. No Actions service needed.
require "digest"
require "yaml"

ci = YAML.safe_load(File.read(".github/workflows/ci.yml"))
warmer = YAML.safe_load(File.read(".github/workflows/warm-rust-cache.yml"))
check = ci.fetch("jobs").fetch("check")
warm = warmer.fetch("jobs").fetch("warm")

# Psych reads an unquoted YAML 1.1 "on" as true.
events = warmer["on"] || warmer.fetch(true)
raise "unexpected trigger" unless events.keys == ["push"] && events["push"]["branches"] == ["main"]
inputs = %w[src/** tests/** cm-ci/** openapi/** README.md **/build.rs **/Cargo.toml **/Cargo.lock
            **/.cargo/** rust-toolchain.toml clippy.toml .github/workflows/**]
raise "missing push inputs" unless (inputs - events["push"].fetch("paths")).empty?
raise "unexpected permissions" unless warmer["permissions"] == { "contents" => "read" }
raise "unexpected jobs" unless warmer["jobs"].keys == ["warm"]
raise "unexpected concurrency" unless warm["concurrency"] == {
  "group" => 'warm-rust-cache-${{ github.ref }}', "cancel-in-progress" => false
}

# Exercise the job guard independently of the push filter. Reject unknown expressions.
def enabled?(guard, ref, opt_in, deleted = false)
  guard.split(" && ").all? do |term|
    case term
    when "github.ref == 'refs/heads/main'" then ref == "refs/heads/main"
    when "!github.event.deleted" then !deleted
    when "vars.CM_WARM_RUST_CACHE == 'true'" then opt_in.casecmp?("true")
    else raise "unexpected job condition: #{term}"
    end
  end
end

guard = warm.fetch("if")
main = "refs/heads/main"
raise "opt-in ignored" unless enabled?(guard, main, "true")
["", "false", "1"].each { |value| raise "enabled without opt-in" if enabled?(guard, main, value) }
raise "enabled off main" if enabled?(guard, "refs/heads/topic", "true")
raise "enabled for deletion" if enabled?(guard, main, "true", true)

%w[env defaults].each { |field| raise "workflow #{field} differs" unless warmer[field] == ci[field] }
host = check.fetch("steps")
steps = warm.fetch("steps")
raise "job setup differs" unless warm.except("name", "if", "concurrency", "steps") == check.except("name", "steps")
raise "checkout or toolchain differs" unless steps.take(2) == host.take(2)
raise "cache differs" unless steps[2] == host[2].merge("id" => "cache")
report = steps.fetch(3)
raise "missing key evidence" unless report.dig("env", "TOOLCHAIN_KEY") == host[2].dig("with", "key") &&
                                    report.dig("env", "CACHE_HIT") == '${{ steps.cache.outputs.cache-hit }}' &&
                                    report.fetch("run").include?("sha256sum Cargo.lock")

# Simulate a compiler pin change in the explicit single-file hashFiles input.
# The identical pinned action computes the remaining key components on the runner.
keys = [host[2], steps[2]].map do |cache|
  expression = cache.fetch("with").fetch("key")
  file = expression[/\A\$\{\{ hashFiles\('([^']+)'\) \}\}\z/, 1]
  raise "expected a toolchain key" unless file == "rust-toolchain.toml"
  pin = File.binread(file)
  [pin, pin.sub(/^channel = ".*"$/, 'channel = "nightly"')].map do |input|
    Digest::SHA256.hexdigest(Digest::SHA256.digest(input))
  end
end
raise "compiler change lost" unless keys.first == keys.last && keys.first.uniq.size == 2

# A miss and an exact restore must both reach the same fallible validation steps.
# The floor's steps come after them, on landed commits alone.
validation = host.drop(3).reject { |s| s["name"]&.start_with?("Floor: ") }
raise "conditional validation" unless validation.all? { |s| (s.keys - %w[name run env]).empty? }
raise "missing host checks" unless validation.take(3).map { |s| s["run"] } == [
  "cargo fmt --all --check", "cargo clippy --workspace --all-targets --locked -- -D warnings",
  "cargo test --workspace --locked"
]
raise "missing binary check" unless validation.fetch(3).fetch("run").include?(".github/scripts/check-binary.sh")
raise "missing musl build" unless validation.fetch(4).fetch("run").include?("--target x86_64-unknown-linux-musl")
raise "warm commands differ" unless steps.drop(4).map { |s| s.except("name") } == [
  { "run" => "time #{validation[1]['run']}" }, { "run" => "time #{validation[2]['run']} --no-run" }
]
puts "Main opt-in, host cache parity, compiler change and unconditional checks passed."
