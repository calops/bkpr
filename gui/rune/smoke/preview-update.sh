#!/usr/bin/env bash
# Usage: bash gui/rune/smoke/preview-update.sh PREVIOUS.apk DEBUG.apk
# Run inside .#mobile-rune after building the unsigned ARM64 release preview.
set -euo pipefail
(( $# == 2 )) || { sed -n 's/^# Usage: /Usage: /p' "$0" >&2; exit 2; }
previous=$(realpath -e -- "$1")
debug=$(realpath -e -- "$2")
host_dir=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
android_dir=$host_dir/../android
source "$android_dir/apk.sh"
use_sdk
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo_dir/target/gui-rune}
release=$(cd -- "$host_dir" && realpath -e -- "$CARGO_TARGET_DIR/android/bkpr-rune-local-arm64-v8a-release-unsigned.apk")
sign=$host_dir/sign-preview.sh

umask 077
work=$(realpath -e -- "$(mktemp -d)")
trap 'rm -rf -- "$work"' EXIT
cd -- "$work"
keytool -genkeypair -keystore disposable.p12 -storetype PKCS12 -alias preview \
    -storepass android -keypass android -keyalg RSA -keysize 2048 -validity 1 -dname 'CN=Preview test'
"$build_tools/apksigner" sign --ks disposable.p12 --ks-pass pass:android --key-pass pass:android \
    --v4-signing-enabled false --out previous.apk "$previous"
# Exercise a relative output through a symlink outside the checkout.
mkdir updates
ln -s updates link
"$sign" previous.apk "$release" disposable.p12 preview link/update.apk <<<android
"$build_tools/apksigner" verify updates/update.apk

for library in libbkpr_mobile_rune.so libbkpr_widget_host.so; do
    entry=lib/arm64-v8a/$library
    unzip -q "$debug" "$entry"
    cp -- "$release" raw.apk
    zip -qX -0 raw.apk "$entry"
    "$build_tools/zipalign" -P 16 -f 4 raw.apk mixed.apk
    if "$sign" previous.apk mixed.apk disposable.p12 preview mixed-signed.apk <<<android > result 2>&1 \
        || [[ -e mixed-signed.apk ]] || ! grep -Fq "$library differs from the ARM64 release build" result; then
        cat result >&2
        echo "FAIL expected rejection of debug $library" >&2
        exit 1
    fi
    echo "ok   rejected debug $library without signing"
done
