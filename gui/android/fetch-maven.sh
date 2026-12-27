#!/usr/bin/env bash
# Download the pinned foreground dependencies whose path matches PATTERN and verify every hash.
# With --offline, only verify: a missing or altered file fails.
set -euo pipefail
offline=
if [[ ${1:-} == --offline ]]; then offline=1; shift; fi
(( $# == 1 || $# == 2 )) || { printf 'Usage: %s [--offline] CACHE_DIR [PATTERN]\n' "$0" >&2; exit 2; }
cache=$1
pattern=${2:-*}
lock="$(dirname -- "$0")/unifiedpush-maven.lock"
mkdir -p "$cache"
partial=
trap '[[ -z $partial ]] || rm -f -- "$partial"' EXIT
while read -r sha path; do
    [[ $sha && $sha != \#* && $path == $pattern ]] || continue
    case "$path" in
        https://dl.google.com/dl/android/maven2/com/android/tools/r8/*) url=$path ;;
        *) url="https://repo.maven.apache.org/maven2/$path" ;;
    esac
    file=${path##*/}
    if [[ ! -f $cache/$file ]] || ! printf '%s  %s\n' "$sha" "$cache/$file" | sha256sum --status -c; then
        if [[ $offline ]]; then
            printf 'Missing or altered: %s\n' "$cache/$file" >&2
            exit 1
        fi
        # Builds may share a cold cache: publish only a private, verified file, by rename.
        partial=$(mktemp "$cache/.download.XXXXXXXX")
        curl --fail --silent --show-error --proto '=https' --retry 3 --retry-max-time 90 \
            --output "$partial" "$url"
        printf '%s  %s\n' "$sha" "$partial" | sha256sum --quiet -c
        mv -f -- "$partial" "$cache/$file"
        partial=
    fi
done < "$lock"
