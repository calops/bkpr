#!/usr/bin/env bash
# Run inside nix develop --impure .#mobile-widget-host. This is the networked step.
set -euo pipefail
source "$(dirname -- "$0")/common.sh"
cargo fetch --locked --manifest-path "$host/Cargo.toml" \
    --target x86_64-linux-android --target aarch64-linux-android
