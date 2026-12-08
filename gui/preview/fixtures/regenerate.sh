#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.."
fixture="$PWD/gui/preview/fixtures"
# Reuse the checkout's pinned native engine without writing a product binary.
export BKPR_GHOSTTY_VT_DIR
BKPR_GHOSTTY_VT_DIR=$(CARGO_TARGET_DIR="$PWD/target" bash scripts/prepare-ghostty-vt.sh --print-prefix)
export GHOSTTY_INSTALL_DIR="$BKPR_GHOSTTY_VT_DIR"
if [[ ! -f "$BKPR_GHOSTTY_VT_DIR/lib/libghostty-vt.a" ]]; then
    printf '%s\n' 'Prepare the pinned native engine first: CARGO_TARGET_DIR="$PWD/target" bash scripts/prepare-ghostty-vt.sh' >&2
    exit 1
fi

output=$(mktemp -d "$fixture/.capture.XXXXXXXX")
trap 'rm -f -- "$output/terminal-frame.bin" "$output/replay.steps"; rmdir -- "$output"' EXIT
cargo run --locked --quiet --jobs 8 --manifest-path "$fixture/Cargo.toml" \
    --target-dir "$PWD/target/mobile-preview-capture" -- "$output"
chmod 644 "$output/terminal-frame.bin" "$output/replay.steps"
mv -f -- "$output/terminal-frame.bin" "$output/replay.steps" "$fixture"
