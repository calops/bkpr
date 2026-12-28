#!/usr/bin/env bash
# Build the Rune client's APK without Gradle or network access, from what prepare.sh fetched.
# Usage (inside `nix develop --impure .#mobile-rune`):
#   gui/rune/build-apk.sh [x86_64|arm64-v8a] [debug|release] [experiment|official] [local|ci]
# `official` is the released app, `dev.bkpr`; `experiment` installs beside it.
# Both contain the library that runs chat widgets, which has its own shell and is built before:
#   experiments/psychoscript-widget/android/{prepare.sh,build.sh ABI PROFILE}
# `local` has a green launcher bee, `ci` the usual yellow one; the build is otherwise the same.
# Debug APKs are signed with this checkout's throwaway key; release APKs are left unsigned.
set -euo pipefail

host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
abi=${1:-x86_64}
profile=${2:-debug}
variant=${3:-experiment}
origin=${4:-local}
build_flags=()
case "$abi" in
    x86_64) triple=x86_64-linux-android ;;
    arm64-v8a) triple=aarch64-linux-android ;;
    *) printf 'Unsupported ABI: %s (x86_64 or arm64-v8a)\n' "$abi" >&2; exit 2 ;;
esac
case "$profile" in
    debug) ;;
    release) build_flags=(--release) ;;
    *) printf 'Unknown profile: %s (debug or release)\n' "$profile" >&2; exit 2 ;;
esac
source "$host_dir/variant.sh"
name+=-$origin

# File order, javac's encoding and entry times must not depend on the machine. Cargo's symbol names
# still depend on the checkout's path.
export LC_ALL=C.UTF-8
android_dir="$host_dir/../android"
source "$android_dir/apk.sh"
entry_time=1980-01-01T00:00:00Z
set_launcher_style
use_sdk
rune_host=$host_dir
source "$host_dir/rune-sdk/source.sh"
check_rune

cd -- "$host_dir"
export CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo_dir/target/gui-rune}"
umask 077
mkdir -p "$CARGO_TARGET_DIR/android"
CARGO_TARGET_DIR=$(cd -- "$CARGO_TARGET_DIR" && pwd -P)
# Keep this machine's directories out of the library; the last match wins. licenses/check.py
# reads the crates from the rest of each path.
cargo_home=$(cd -- "${CARGO_HOME:-$HOME/.cargo}" && pwd -P)
remaps=("$cargo_home=/cargo" "$repo_dir=/bkpr" "$CARGO_TARGET_DIR=/bkpr/target/gui-rune")
export CARGO_ENCODED_RUSTFLAGS=
for remap in "${remaps[@]}"; do
    CARGO_ENCODED_RUSTFLAGS+=${CARGO_ENCODED_RUSTFLAGS:+$'\x1f'}--remap-path-prefix=$remap
done
# Rune would otherwise record the commit of the Git checkout around it, which is Bkpr's.
export RUNE_BUILD_REV=$rune_revision

stage=$(mktemp -d "$CARGO_TARGET_DIR/android/apk.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
manifest="$stage/AndroidManifest.xml"

kotlin_home=$(cd -- "$(dirname -- "$(readlink -f "$(command -v kotlinc)")")/.." && pwd)
stdlib=$(find "$kotlin_home" -name kotlin-stdlib.jar -print -quit)

stage_manifest android/AndroidManifest.xml
# This and collect_notices refuse missing archives and crates, so both run before any compiler.
add_foreground
# After the shared step, which writes the production identity.
python3 - "$manifest" "$package" "$label" "$version_code" "$version_name" <<'PY'
import pathlib
import sys

path, package, label, version_code, version_name = sys.argv[1:]
manifest = pathlib.Path(path)
text = manifest.read_text(encoding="utf-8").replace("${applicationId}", package)
for old, new in (('android:label="bkpr"', f'android:label="{label}"'),
                 ('android:versionCode="1"', f'android:versionCode="{version_code}"'),
                 ('android:versionName="0.1.0"', f'android:versionName="{version_name}"')):
    if text.count(old) != 1:
        sys.exit(f"The staged manifest does not contain {old} exactly once")
    text = text.replace(old, new)
manifest.write_text(text, encoding="utf-8")
PY
extra_link+=(--rename-manifest-package "$package" --custom-package dev.bkpr)
java_sources+=(android/java/dev/bkpr/android/BkprActivity.java)
add_widgets
# The connector already brings a Kotlin standard library; two copies would not link.
java_deps+=("$stage/rune.jar")
if [[ ! ${java_deps[*]} == *kotlin-stdlib* ]]; then java_deps+=("$stdlib"); fi

collect_notices android-rune "$triple" --root rune="$rune_source"
link_resources
# The connector's Kotlin standard library and this D8 both stop at Kotlin 2.2.
kotlinc -language-version 2.2 -api-version 2.2 -cp "$ANDROID_JAR" -jvm-target 11 -d "$stage/rune.jar" "$rune_source"/crates/rune/android/src/main/java/dev/rune/*.kt
compile_java

cargo ndk --target "$abi" --platform 26 build --locked --lib --jobs "${BKPR_BUILD_JOBS:-4}" "${build_flags[@]}"
so="$stage/libbkpr_mobile_rune.so"
ndk_bin=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin)
"$ndk_bin/llvm-strip" --strip-debug -o "$so" "$CARGO_TARGET_DIR/$triple/$profile/libbkpr_mobile_rune.so"
package_apk "$so" "$CARGO_TARGET_DIR/android/$name-$abi"
