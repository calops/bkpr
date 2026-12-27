#!/usr/bin/env bash
# Fetch what gui/rune needs, so that Cargo commands and build-apk.sh then work offline: the
# modified Rune source, the locked crates and the pinned Android archives.
# Usage (inside `nix develop --impure .#mobile-rune`): gui/rune/prepare.sh [RUNE_REPOSITORY]
# RUNE_REPOSITORY is another place to fetch Rune's pinned commit from, such as a local clone.
set -euo pipefail

rune_host=$(cd -- "$(dirname -- "$0")" && pwd -P)
source "$rune_host/rune-sdk/source.sh"
repository=${1:-$rune_repository}

if [[ ! -d $rune_source ]]; then
    mkdir -p "$rune_cache"
    stage=$(mktemp -d "$rune_cache/prepare.XXXXXXXX")
    trap 'rm -rf -- "$stage"' EXIT
    git init --quiet --bare "$stage/git"
    # Git checks that the content it receives has this commit's hash.
    git --git-dir="$stage/git" fetch --quiet --depth=1 "$repository" "$rune_revision"
    mkdir "$stage/source"
    git --git-dir="$stage/git" archive "$rune_revision" | tar -x -C "$stage/source"
    for patch in "${rune_patches[@]}"; do
        patch --directory="$stage/source" --strip=1 --forward --fuzz=0 --batch --silent \
            --no-backup-if-mismatch < "$rune_host/rune-sdk/$patch"
    done
    # Publish only the reviewed result.
    destination=$rune_source
    rune_source=$stage/source check_rune
    mv -T -- "$stage/source" "$destination"
fi
check_rune
printf 'Rune source ready: %s\n' "$rune_source"

bash "$rune_host/../android/fetch-maven.sh" "$rune_host/../../target/gui-android/unifiedpush"
for manifest in "$rune_host/../Cargo.toml" "$rune_host/Cargo.toml" "$rune_host/rune-sdk/tests/Cargo.toml"; do
    cargo fetch --locked --manifest-path "$manifest"
done
