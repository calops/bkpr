#!/usr/bin/env bash
set -euo pipefail

case "${1:-arm64-v8a}" in
    arm64-v8a|x86_64) abi=${1:-arm64-v8a} ;;
    *) printf 'Usage: bash %s [arm64-v8a|x86_64] [offline|foreground] [debug|release]\n' "$0" >&2; exit 2 ;;
esac
flavor=${2:-offline}
features=()
case "$flavor" in
    offline) name=preview ;;
    foreground) name=foreground; features=(--features foreground) ;;
    *) printf 'Unknown Android flavor: %s\n' "$flavor" >&2; exit 2 ;;
esac
profile=${3:-debug}
build_flags=()
case "$profile" in
    debug) ;;
    release) build_flags=(--release) ;;
    *) printf 'Unknown Android build profile: %s\n' "$profile" >&2; exit 2 ;;
esac

host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
cd -- "$host_dir"
export CARGO_TARGET_DIR="$host_dir/../../target/gui-android"

android_dir="$host_dir"
source "$android_dir/apk.sh"
use_sdk
case "$abi" in
    arm64-v8a) triple=aarch64-linux-android ;;
    x86_64) triple=x86_64-linux-android ;;
esac

umask 077
mkdir -p "$CARGO_TARGET_DIR"
stage=$(mktemp -d "$CARGO_TARGET_DIR/apk.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT

manifest="$stage/AndroidManifest.xml"
stage_manifest AndroidManifest.xml
java_sources+=(java/dev/bkpr/android/BkprActivity.java)
notices=android
if [[ $flavor == foreground ]]; then
    add_foreground
    notices=android-foreground
fi
collect_notices "$notices" "$triple" "${features[@]}"
link_resources
compile_java

# Apply the native Android Back patches to private copies of the pinned Slint crates.
# Cargo's paths override preserves the locked registry graph; never patch its cache.
slint_version=1.19.1
slint_crates=(i-slint-backend-android-activity i-slint-core)
slint_patches=("slint-android-$slint_version-back.patch" "slint-core-$slint_version-touch-cancel.patch")
manifests=$(
    cargo metadata --locked --format-version 1 --filter-platform "$triple" "${features[@]}" |
        python3 -c '
import json
import sys

version, *names = sys.argv[1:]
manifests = {
    package["name"]: package["manifest_path"]
    for package in json.load(sys.stdin)["packages"]
    if package["version"] == version
}
for name in names:
    if name not in manifests:
        sys.exit(f"Review the Android Back patch for the new {name} version")
    print(manifests[name])
' "$slint_version" "${slint_crates[@]}"
)
mapfile -t slint_manifests <<< "$manifests"
slint_overrides=()
for index in "${!slint_crates[@]}"; do
    slint_patch=${slint_patches[index]}
    read -r patch_hash _ < <(sha256sum "$slint_patch")
    slint_override="$CARGO_TARGET_DIR/${slint_crates[index]}-$slint_version-$patch_hash"
    if [[ ! -d $slint_override ]]; then
        mkdir "$stage/slint"
        cp -R -- "$(dirname "${slint_manifests[index]}")/." "$stage/slint"
        patch --directory "$stage/slint" --strip=1 --forward --fuzz=0 < "$slint_patch"
        mv -T -- "$stage/slint" "$slint_override"
    fi
    slint_overrides+=("$slint_override")
done
python3 -c 'import json, sys; print("paths=" + json.dumps(sys.argv[1:], ensure_ascii=False))' \
    "${slint_overrides[@]}" > "$stage/cargo.toml"
cargo ndk --target "$abi" --platform 26 rustc --config "$stage/cargo.toml" --locked --lib --jobs "${BKPR_BUILD_JOBS:-8}" \
    "${features[@]}" "${build_flags[@]}" -- -C link-arg=-Wl,-z,defs

package_apk "$CARGO_TARGET_DIR/$triple/$profile/libbkpr_mobile_android.so" "$CARGO_TARGET_DIR/bkpr-mobile-$name-$abi"
