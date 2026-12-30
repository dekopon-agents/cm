#!/usr/bin/env bash
# Checks a built cm with the commands that need no API: its version, a signing key, and
# tokens minted and renewed from it. CI runs it on every pull request, and the release
# workflow on each archive's binary before it publishes.
#   check-binary.sh <path to cm> <the version it must report>
set -euo pipefail
cm=$1
version=$2
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export CM_TOKEN_DIR="$scratch/tokens"

reported=$("$cm" --version)
revision='(commit ([0-9a-f]{40}|[0-9a-f]{64})|no commit)'
if [[ ! $reported =~ ^"cm $version ("$revision")"$ ]]; then
    printf 'Expected cm %s with a build revision, got %s\n' "$version" "$reported" >&2
    exit 1
fi
public=$("$cm" key new --out "$scratch/key.pem")
test "${#public}" -eq 43
"$cm" --epoch demo token mint --key "$scratch/key.pem" --template reader --for -1h > /dev/null
"$cm" --epoch demo token mint --key "$scratch/key.pem" --template builder --lane lane-a --for 30d > /dev/null
renewed=$("$cm" --epoch demo --json token renew --key "$scratch/key.pem" --within 6h)
test "$renewed" = "{\"renewed\":[\"$CM_TOKEN_DIR/demo/@read.jwt\"]}"
test "$(stat -c %a "$CM_TOKEN_DIR/demo/@read.jwt" 2> /dev/null || stat -f %Lp "$CM_TOKEN_DIR/demo/@read.jwt")" = 600
"$cm" --help | grep -q 'epoch'
echo "cm $version: key, mint and renew work"
