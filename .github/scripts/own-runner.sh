#!/usr/bin/env bash
# Every Linux check in one job, on our own runner: it has the cores to compile once and
# run the four test groups side by side. It starts from an empty disk, with no sudo.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
# Nothing here is debugged or built twice, and without either it all compiles in half the time.
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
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
for i in "${!pids[@]}"; do
    wait "${pids[$i]}" || failed+=("${names[$i]}")
done

if ((${#failed[@]})); then
    echo "::error::Failed: ${failed[*]}"
    grep -hE '^test .* FAILED$|^error' "$logs"/* | sort -u | head -n 50
    exit 1
fi
