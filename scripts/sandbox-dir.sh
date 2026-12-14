#!/usr/bin/env bash
# Print the private runtime directory for one sandbox name.
#
# The typed name keeps "$XDG_RUNTIME_DIR/b-<name>" while that path fits the
# native socket limit. Otherwise the directory is "b-." plus seven hex digits
# of the name's SHA-256: the dot keeps shortened paths out of the literal-name
# namespace, and the sandbox marker written by `just sandbox` catches a
# truncated-hash collision instead of letting two names share a sandbox.
set -euo pipefail

# The native limit counts socket-path bytes, so length checks must not count
# locale characters.
export LC_ALL=C

name=${1:-}
case "$name" in *[!A-Za-z0-9_-]*|"") echo "sandbox name must be [A-Za-z0-9_-]+" >&2; exit 2 ;; esac
if (( ${#name} > 16 )); then echo "sandbox name must be at most 16 characters" >&2; exit 2; fi

# Resolve one spelling for trailing slashes and symlinked runtime directories,
# so `sandbox` and `sandbox-stop` choose the same layout for the same place.
runtime=${XDG_RUNTIME_DIR:-/tmp}
while [[ $runtime == */ ]]; do runtime=${runtime%/}; done
[[ -n $runtime ]] || runtime=/
if resolved=$(cd -- "$runtime" 2>/dev/null && pwd -P); then runtime=$resolved; fi

# A session's agent socket is <dir>/bkpr/<64-byte session id>/s.agent, i.e.
# 78 bytes more than the directory, and the native check requires < 104 bytes.
fits() { (( ${#1} + 78 < 104 )); }

dir="$runtime/b-$name"
if ! fits "$dir"; then
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(printf '%s' "$name" | sha256sum)
    elif command -v shasum >/dev/null 2>&1; then
        digest=$(printf '%s' "$name" | shasum -a 256)
    else
        echo "sandbox name '$name' does not fit the socket limit and needs a SHA-256 tool (sha256sum or shasum)" >&2
        exit 2
    fi
    dir="$runtime/b-.${digest:0:7}"
    if ! fits "$dir"; then
        echo "sandbox path $dir is too long for session sockets even when shortened; set a shorter XDG_RUNTIME_DIR" >&2
        exit 2
    fi
    echo "sandbox name '$name' does not fit the socket limit; using shortened directory $dir" >&2
fi
printf '%s\n' "$dir"
