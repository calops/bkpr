#!/usr/bin/env bash
# Reconstruct the vendored decoder in a new directory without compiling it.
set -euo pipefail
if [[ $# != 1 ]]; then printf 'Usage: %s OUTPUT_DIRECTORY\n' "$0" >&2; exit 1; fi
version=0.6.1
source_sha=0a6306bed7ebbdcc80c44c838a1c0496b589e496bb3b3750a1ed97d4eb26f4cf
patch_sha=c0e212663242bce62df9dd74efcdffff6705d959bf3f5aa03ca85aac2b3589a5
wire_patch_sha=625466ea103b85ab45ef956b150ae71a8682f7a2c5ec1ede4addb2b3d2800590
auth_patch_sha=a42dfc31c11366990cc32e7cf19c709a409bc9f2473ab22b1376031724fbbe79
tight_patch_sha=251107e2df109319f184f86c5005d4c4776ba456b1842bb8e9d04e7908352296
repo=$(realpath "$(dirname "${BASH_SOURCE[0]}")/..")
cache=${CARGO_TARGET_DIR:-"$repo/target"}
mkdir -p "$cache"
cache=$(realpath "$cache")
output=$(realpath -m "$1")
if [[ -e "$output" ]]; then printf 'Refusing existing output: %s\n' "$output" >&2; exit 1; fi
archive="$cache/vnc-rs-$version.crate"
if [[ ! -f "$archive" ]]; then
    curl --fail --location --retry 2 "https://static.crates.io/crates/vnc-rs/vnc-rs-$version.crate" -o "$archive"
fi
printf '%s  %s\n' "$source_sha" "$archive" | sha256sum --check --status
wire_patch_path="$repo/vendor/vnc-rs/patches/wire-compatibility.patch"
printf '%s  %s\n' "$wire_patch_sha" "$wire_patch_path" | sha256sum --check --status
patch_path="$repo/vendor/vnc-rs/patches/update-boundary.patch"
printf '%s  %s\n' "$patch_sha" "$patch_path" | sha256sum --check --status
auth_patch_path="$repo/vendor/vnc-rs/patches/authenticated-stream.patch"
printf '%s  %s\n' "$auth_patch_sha" "$auth_patch_path" | sha256sum --check --status
tight_patch_path="$repo/vendor/vnc-rs/patches/lossless-tight.patch"
printf '%s  %s\n' "$tight_patch_sha" "$tight_patch_path" | sha256sum --check --status
scratch=$(mktemp -d "$cache/vnc-rs.XXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
tar -xzf "$archive" -C "$scratch"
source_dir="$scratch/vnc-rs-$version"
patch --batch --fuzz=0 --forward -p1 -d "$source_dir" -i "$patch_path" < /dev/null
patch --batch --fuzz=0 --forward -p1 -d "$source_dir" -i "$auth_patch_path" < /dev/null
patch --batch --fuzz=0 --forward -p1 -d "$source_dir" -i "$tight_patch_path" < /dev/null
mkdir -p "$output"
patch --batch --fuzz=0 --forward -p1 -d "$source_dir" -i "$wire_patch_path" < /dev/null
cp -a "$source_dir"/{Cargo.toml,LICENSE-APACHE,LICENSE-MIT,README.md,src,tests} "$output/"
printf '%s\n' "$output"
