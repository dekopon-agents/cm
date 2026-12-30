#!/usr/bin/env bash
# Run one Linux CI group. Pass --list to compare all four with
# cargo test --workspace --locked -- --list without running the tests.
set -euo pipefail
group=$1
shift

if [[ $group == checks ]]; then
    # Take both binaries and every integration target without a job of its own.
    targets=$(cargo metadata --locked --no-deps --format-version 1 |
        jq -r '[.packages[].targets[] | select(.kind == ["test"]) | .name] | unique[]')
    args=(--no-fail-fast --bins)
    while read -r target; do
        case "$target" in
            work|run|chat_cases|run_loop) continue ;;
        esac
        args+=(--test "$target")
    done <<< "$targets"
    exec cargo test --workspace --locked "${args[@]}" -- "$@"
fi

# libtest matches substrings. Give release priority if a nested module matches
# both lists, then skip the union to pick up root tests and new modules.
release=release::
selected=(adjudicate:: named:: operator:: refresh:: setup:: trace::)
case "$group" in
    work) filters=("$release") ;;
    run) filters=(--skip "$release" "${selected[@]}") ;;
    chat_cases)
        filters=(--skip "$release")
        for module in "${selected[@]}"; do
            filters+=(--skip "$module")
        done
        ;;
    *) echo "Unknown test group: $group" >&2; exit 1 ;;
esac
# Run both even when the first fails, so one run names every failure.
code=0
cargo test --workspace --locked --test "$group" -- "$@" || code=$?
cargo test --workspace --locked --test run_loop -- "${filters[@]}" "$@" || code=$?
exit "$code"
