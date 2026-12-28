#!/usr/bin/env bash
# Check the mobile app and the crates below it without a device: formatting, Clippy (also for
# Android) and tests, then Rune's own tests of the modules that Bkpr patches.
# Usage (inside `nix develop .#mobile-rune` with an Android SDK, after gui/rune/prepare.sh): gui/check.sh
# BKPR_BUILD_JOBS limits the parallel compilers, which take up to 2 GB each.
set -euo pipefail

gui=$(cd -- "$(dirname -- "$0")" && pwd -P)
rune_host=$gui/rune android_dir=$gui/android
source "$android_dir/apk.sh"
use_sdk
source "$rune_host/rune-sdk/source.sh"
check_rune

processors=$(nproc)
export CARGO_BUILD_JOBS=${BKPR_BUILD_JOBS:-$((processors < 8 ? processors : 8))}
export CARGO_TARGET_DIR=$gui/../target/gui-rune
# The tests draw with a software renderer, so that they see the same pixels everywhere.
export VK_DRIVER_FILES=${BKPR_SOFTWARE_VULKAN:?run this in nix develop .#mobile-rune}
android=(cargo ndk --target x86_64 --platform 26)

bash "$android_dir/test-push-payload.sh"
bash "$android_dir/test-widget-process.sh"

cd "$gui"
shared=(-p bkpr-mobile-core -p bkpr-android-host -p bkpr-foreground-transport)
cargo fmt "${shared[@]}" --check
cargo clippy --locked --all-targets --all-features "${shared[@]}" -- -D warnings
"${android[@]}" clippy --locked --lib -p bkpr-android-host -- -D warnings
cargo test --locked --no-fail-fast --all-features "${shared[@]}"

cd "$rune_host"
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
"${android[@]}" clippy --locked --lib -- -D warnings
cargo test --locked --no-fail-fast

cargo test --locked --manifest-path rune-sdk/tests/Cargo.toml -- --test-threads 1
check_rune
