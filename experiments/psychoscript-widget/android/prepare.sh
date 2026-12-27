#!/usr/bin/env bash
# Run inside nix develop --impure .#mobile-widget-host. This is the networked step.
set -euo pipefail
source "$(dirname -- "$0")/common.sh"
# Without --target it fetches every locked crate. Cargo also needs the ones that only Linux uses.
cargo fetch --locked --manifest-path "$host/Cargo.toml"
