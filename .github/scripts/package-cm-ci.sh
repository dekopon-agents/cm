#!/usr/bin/env bash
# Packages a built cm-ci as cm-ci-<version>-<target>.tar.gz with its .sha256 file in the
# current directory, then checks the archive as a workflow fetching it would: the checksum
# passes, the binary inside reports the version, and a Linux build is static.
#   package-cm-ci.sh <target> <version>
# It reads target/<target>/release/cm-ci, from `cargo build --release -p cm-ci --target <target>`.
set -euo pipefail
target=$1
version=$2
archive="cm-ci-$version-$target"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

mkdir "$scratch/$archive"
cp "target/$target/release/cm-ci" LICENSE-APACHE LICENSE-MIT "$scratch/$archive/"
tar -C "$scratch" -czf "$archive.tar.gz" "$archive"
shasum -a 256 "$archive.tar.gz" > "$archive.tar.gz.sha256"

shasum -a 256 -c "$archive.tar.gz.sha256"
mkdir "$scratch/unpacked"
tar -C "$scratch/unpacked" -xzf "$archive.tar.gz"
binary="$scratch/unpacked/$archive/cm-ci"
reported=$("$binary" --version)
if [[ $reported != "cm-ci $version" ]]; then
    printf 'Expected cm-ci %s, got %s\n' "$version" "$reported" >&2
    exit 1
fi
if [[ $target == *-linux-musl ]]; then
    linkage=$(file -b "$binary")
    if [[ ! $linkage =~ static(ally|-pie)\ linked ]]; then
        printf 'Expected a static binary, got %s\n' "$linkage" >&2
        exit 1
    fi
fi
echo "$archive.tar.gz: checksum passes, reports $reported"
