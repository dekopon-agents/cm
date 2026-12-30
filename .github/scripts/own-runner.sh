#!/usr/bin/env bash
# Every Linux check in one job, on our own runner: it has the cores to compile once and
# run the four test groups side by side. It starts from an empty disk, with no sudo.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
# Nothing here is debugged or built twice, and without either it all compiles in half the time.
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
export CARGO_TERM_COLOR=never # `again` reads the output.
logs=$(mktemp -d)
failed=()

# Runs a command with its output kept aside, and prints it whole when the command ends.
step() {
    local name=$1 start=$SECONDS code=0
    shift
    "$@" > "$logs/$name" 2>&1 || code=$?
    {
        flock 9
        echo "::group::$name: $([[ $code == 0 ]] && echo passed || echo "FAILED ($code)") in $((SECONDS - start))s"
        cat "$logs/$name"
        echo "::endgroup::"
    } 9> "$logs/.lock"
    return "$code"
}

# This machine does other work too, and some tests depend on timing. Up to five of a group's tests
# that failed run once more, alone, and a warning names them. Never unless every test program
# ran to its result line and every failure has a name: something else may be wrong then.
again() {
    local log="$logs/$1" names passed programs
    mapfile -t names < <(sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$log" | sort -u)
    ((${#names[@]} >= 1 && ${#names[@]} <= 5)) || return 1
    programs=$(grep -c '^ *Running ' "$log")
    [[ $programs == $(grep -c '^test result: ' "$log") ]] || return 1
    # Cargo's last word after all of the small tests. The other groups are two programs each.
    if [[ $1 == checks ]]; then grep -qE '^error: [0-9]+ targets? failed:' "$log"; else [[ $programs == 2 ]]; fi || return 1
    [[ $(awk '/^test result: / { n += $6 } END { print n }' "$log") == "${#names[@]}" ]] || return 1
    step "$1 again" cargo test --workspace --locked --no-fail-fast -- --exact --test-threads 1 "${names[@]}" || return 1
    passed=$(awk '/^test result: ok/ { n += $4 } END { print n + 0 }' "$logs/$1 again")
    ((passed >= ${#names[@]})) || return 1
    echo "::warning::Failed beside the other tests, then passed alone: ${names[*]}"
}

rust() {
    command -v rustup || curl -fsSL https://sh.rustup.rs | sh -s -- -y --default-toolchain none
    rustup toolchain install && rustup target add x86_64-unknown-linux-musl && cargo fetch --locked
}

# The binary for a musl target, as the release builds it, and the checks a release makes of it.
binary() {
    export CARGO_TARGET_DIR=target/musl CC_x86_64_unknown_linux_musl=musl-gcc
    cargo build --locked --target x86_64-unknown-linux-musl &&
        .github/scripts/check-binary.sh target/musl/x86_64-unknown-linux-musl/debug/cm \
            "$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
}

step rust rust || exit 1
step format cargo fmt --all --check || failed+=(format)

# The tests take longest, so what doesn't need them gives way.
names=(clippy binary)
step clippy env CARGO_TARGET_DIR=target/clippy nice -n 5 \
    cargo clippy --workspace --all-targets --locked -- -D warnings &
pids=($!)
(renice -n 5 "$BASHPID" > /dev/null; step binary binary) &
pids+=($!)
if step compile cargo test --workspace --locked --no-run; then
    for group in checks work run chat_cases; do
        step "$group" .github/scripts/test-group.sh "$group" &
        names+=("$group") pids+=($!)
    done
else
    failed+=(compile)
fi
ended=()
for i in "${!pids[@]}"; do
    wait "${pids[$i]}" || ended+=("${names[$i]}")
done
for name in "${ended[@]}"; do
    case "$name" in
        clippy | binary) failed+=("$name") ;;
        *) again "$name" || failed+=("$name") ;;
    esac
done

if ((${#failed[@]})); then
    echo "::error::Failed: ${failed[*]}"
    grep -hE '^test .* FAILED$|^error' "$logs"/* | sort -u | head -n 50
    exit 1
fi
