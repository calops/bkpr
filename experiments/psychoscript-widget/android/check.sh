#!/usr/bin/env bash
# Check that a previously built host still matches both its receipt and the checkout.
# Usage: check.sh x86_64|arm64-v8a debug|release [DIRECTORY]
set -euo pipefail
source "$(dirname -- "$0")/common.sh"
host_build "${1:-}" "${2:-}"
out=$(realpath -sm -- "${3:-$out}")

if [[ -L $out ]] || [[ -d $out && $(realpath -e -- "$out") != "$out" ]]; then
    printf 'Android widget host path must not use symlinks: %s\n' "$out" >&2
    exit 1
fi
if [[ ! -d $out ]]; then
    printf 'Missing Android widget host for %s %s; run build.sh first\n' "$abi" "$profile" >&2
    exit 1
fi
if ! nonregular=$(find "$out" ! \( -type f -o -type d \) -print -quit); then
    printf 'Cannot traverse Android widget host: %s\n' "$out" >&2
    exit 1
fi
if [[ -n $nonregular ]]; then
    printf 'Android widget host contains a nonregular entry: %s\n' "$nonregular" >&2
    exit 1
fi
if [[ ! -s $out/$library || ! -s $out/SOURCE || ! -s $out/SHA256SUMS \
    || ! -s $out/licenses/THIRD-PARTY-NOTICES.txt || ! -s $out/licenses/inventory.json ]]; then
    printf 'Missing Android widget host for %s %s; run build.sh first\n' "$abi" "$profile" >&2
    exit 1
fi
if ! artifact_hashes "$out" | cmp -s -- "$out/SHA256SUMS" -; then
    printf 'Android widget host files differ from SHA256SUMS: %s\n' "$out" >&2
    exit 1
fi
{
    IFS= read -r source
    IFS= read -r target
    IFS= read -r built
} < "$out/SOURCE"
if [[ $target != "target $triple" || $built != "profile $profile" ]]; then
    printf 'Android widget host receipt is not for %s %s: %s\n' "$abi" "$profile" "$out" >&2
    exit 1
fi
src=$(source_hash)
if [[ $source != "host-inputs-sha256 $src" ]]; then
    printf 'Android widget host source changed; rebuild %s %s\n' "$abi" "$profile" >&2
    exit 1
fi
printf '%s\n' "$out"
