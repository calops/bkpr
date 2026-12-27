#!/usr/bin/env bash
# Runs cargo with rustc 1.99.1, which Rune's script engine needs. Bkpr pins 1.96.1. The
# repository's development shell provides both.
#   ./cargo.sh build | test | clippy ...
set -euo pipefail
if [[ "$(uname -s)" != Linux ]]; then
    echo "widget programs build only on Linux: other systems have no sandbox for them" >&2
    exit 2
fi
# A relative target means the caller's directory, not this one.
if [[ -n "${CARGO_TARGET_DIR:-}" && "$CARGO_TARGET_DIR" != /* ]]; then
    export CARGO_TARGET_DIR=$PWD/$CARGO_TARGET_DIR
fi
cd "$(dirname "$0")"
if [[ -z "${BKPR_WIDGET_RUST:-}" ]]; then
    exec nix develop "$(git rev-parse --show-toplevel)" --no-write-lock-file -c "$PWD/cargo.sh" "$@"
fi
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$(cd ../.. && pwd)/target}/widget-host
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-8}
exec env PATH="$BKPR_WIDGET_RUST:$PATH" cargo "$@"
