#!/usr/bin/env bash
# Download the pinned foreground dependencies whose path matches PATTERN and verify every hash.
set -euo pipefail
(( $# == 1 || $# == 2 )) || { printf 'Usage: %s CACHE_DIR [PATTERN]\n' "$0" >&2; exit 2; }
cache=$1
pattern=${2:-*}
lock="$(dirname -- "$0")/unifiedpush-maven.lock"
mkdir -p "$cache"
partial=$(mktemp "$cache/.download.XXXXXXXX")
trap 'rm -f -- "$partial"' EXIT
while read -r sha path; do
    [[ $sha && $sha != \#* && $path == $pattern ]] || continue
    case "$path" in
        https://dl.google.com/dl/android/maven2/com/android/tools/r8/*) url=$path ;;
        *) url="https://repo.maven.apache.org/maven2/$path" ;;
    esac
    file=${path##*/}
    if [[ ! -f $cache/$file ]] || ! printf '%s  %s\n' "$sha" "$cache/$file" | sha256sum --status -c; then
        curl --fail --silent --show-error --proto '=https' --retry 3 --retry-max-time 90 \
            --output "$partial" "$url"
        printf '%s  %s\n' "$sha" "$partial" | sha256sum --quiet -c
        cp -- "$partial" "$cache/$file.new"
        mv -f -- "$cache/$file.new" "$cache/$file"
    fi
done < "$lock"
