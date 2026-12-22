#!/usr/bin/env bash
# Run a command while holding a sandbox's setup lock: sandbox-lock.sh DIR CMD...
#
# This is a kernel lock on descriptor 9, which the command and its children
# share: it's released once all of them have exited, however they end. Close
# descriptor 9 for anything that outlives the setup, as sandbox-exec.sh does.
set -euo pipefail

if ! command -v flock >/dev/null 2>&1; then
    echo "flock is required. Run this inside 'nix develop'." >&2
    exit 2
fi
# The file stays: removing it would let two holders lock different files.
exec 9>>"${1:?}/.setup.lock"
shift
if ! flock -n 9; then
    echo "Waiting for another setup of this sandbox." >&2
    flock 9
fi
"$@"
