#!/usr/bin/env bash
# Run a command while holding a sandbox's setup lock: sandbox-lock.sh DIR CMD...
# The lock is a symlink naming the holder's PID, so a killed holder is detected.
set -euo pipefail

lock=${1:?}/.setup-lock
shift
announced=0
until ln -s "$$" "$lock" 2>/dev/null; do
    holder=$(readlink "$lock" || true)
    if [[ -n $holder ]] && ! kill -0 "$holder" 2>/dev/null; then
        # Move it aside first: only one waiter wins, and a newer lock is put back.
        if mv "$lock" "$lock.$$" 2>/dev/null; then
            if [[ $(readlink "$lock.$$") != "$holder" ]]; then ln -s "$(readlink "$lock.$$")" "$lock" 2>/dev/null || true; fi
            unlink "$lock.$$"
        fi
        continue
    fi
    if (( ! announced )); then
        echo "Waiting for another setup of this sandbox (PID ${holder:-unknown})." >&2
        announced=1
    fi
    sleep 0.2
done
trap '[[ $(readlink "$lock" || true) != "$$" ]] || unlink "$lock"' EXIT
"$@"
