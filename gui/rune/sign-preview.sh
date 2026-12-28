#!/usr/bin/env bash
# Sign a local ARM64 update to an existing green preview, inside .#mobile-rune.
# Usage: gui/rune/sign-preview.sh PREVIOUS.apk UNSIGNED.apk KEYSTORE ALIAS OUT.apk
set -euo pipefail
(( $# == 5 )) || { sed -n 's/^# Usage: /Usage: /p' "$0" >&2; exit 2; }
previous=$1 unsigned=$2 keystore=$3 alias=$4 out=$5 variant=experiment origin=local
host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
android_dir=$host_dir/../android
source "$host_dir/variant.sh"
source "$android_dir/apk.sh"
fail() { printf 'Cannot sign preview: %s\n' "$1" >&2; exit 1; }
[[ $package == dev.bkpr.rune.experiment ]] || fail 'not an experiment build'
[[ ! -e $out && ! -L $out ]] || fail "$out already exists"
[[ -f $keystore ]] || fail 'missing preview keystore; do not generate a replacement'
use_sdk

umask 077
work=$(mktemp -d -- "$(dirname -- "$out")/.preview.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
# Inspect and sign the same bytes even if another build replaces either input.
cp -- "$previous" "$work/previous.apk"
cp -- "$unsigned" "$work/unsigned.apk"
report=$("$build_tools/apksigner" verify --verbose --print-certs "$work/previous.apk")
grep -Fxq 'Number of signers: 1' <<< "$report" || fail 'expected one previous signer'
certificate=$(sed -n 's/^Signer #1 certificate SHA-256 digest: //p' <<< "$report")
[[ $certificate =~ ^[0-9a-f]{64}$ ]] || fail 'missing previous signing certificate'
badging=$("$build_tools/aapt2" dump badging "$work/previous.apk")
old_package=$(sed -nE "s/^package: name='([^']*)'.*/\1/p" <<< "$badging")
old_code=$(sed -nE "s/^package: .* versionCode='([0-9]+)'.*/\1/p" <<< "$badging")
[[ $old_package == "$package" ]] || fail "previous app is not $package"
[[ $old_code =~ ^[0-9]+$ ]] && (( version_code > 10#$old_code )) || fail "version code must increase from $old_code"
"$host_dir/smoke/verify-apk.sh" "$work/unsigned.apk" arm64-v8a release "$variant" local

# Android's debuggable flag says nothing about Rust optimizations.
target=$(cd -- "$host_dir" && cd -- "${CARGO_TARGET_DIR:-$repo_dir/target/gui-rune}" && pwd -P)
ndk_bin=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin)
"$ndk_bin/llvm-strip" --strip-debug -o "$work/libbkpr_mobile_rune.so" \
    "$target/aarch64-linux-android/release/libbkpr_mobile_rune.so"
cp -RPT -- "$repo_dir/target/widget-host-android/arm64-v8a-release" "$work/widgets"
bash "$repo_dir/experiments/psychoscript-widget/android/check.sh" arm64-v8a release "$work/widgets"
for library in "$work/libbkpr_mobile_rune.so" "$work/widgets/libbkpr_widget_host.so"; do
    unzip -p "$work/unsigned.apk" "lib/arm64-v8a/${library##*/}" | cmp -s "$library" - \
        || fail "${library##*/} differs from the ARM64 release build"
done

IFS= read -rs -p 'Preview keystore password: ' password || fail 'expected a password on stdin'
if [[ -t 0 ]]; then echo >&2; fi
found=$(STORE_PASS=$password keytool -exportcert -keystore "$keystore" -alias "$alias" \
    -storepass:env STORE_PASS | sha256sum | cut -d' ' -f1)
[[ $found == "$certificate" ]] || fail 'key does not match the previous APK'
STORE_PASS=$password "$build_tools/apksigner" sign --ks "$keystore" --ks-key-alias "$alias" \
    --ks-pass env:STORE_PASS --key-pass env:STORE_PASS --v1-signing-enabled false \
    --v2-signing-enabled true --v3-signing-enabled true --v4-signing-enabled false \
    --out "$work/signed.apk" "$work/unsigned.apk"
unset password
"$host_dir/smoke/verify-signed.sh" "$work/signed.apk" "$work/unsigned.apk" "$certificate"
ln -T -- "$work/signed.apk" "$out"
printf '%s version code %s -> %s, certificate SHA-256 %s\n' "$package" "$old_code" "$version_code" "$certificate"
sha256sum -- "$out"
