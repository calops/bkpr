#!/usr/bin/env bash
# Build the isolated App Links receiver (not part of Bkpr) in the .#mobile-rune shell.
set -euo pipefail
umask 077

out=$(realpath -m -- "${1:?Name an output APK}")
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
android_dir=$(cd -- "$here/../../android" && pwd -P)
source "$android_dir/apk.sh"
use_sdk

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
profile=debug
java_sources=("$here/LinkActivity.java")
compile_java
"$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$here/AndroidManifest.xml" -o "$stage/raw.apk"
(cd "$stage" && zip -q raw.apk classes.dex)
"$build_tools/zipalign" -f 4 "$stage/raw.apk" "$stage/aligned.apk"
keytool -genkeypair -keystore "$stage/key" -storetype PKCS12 -storepass android -alias fixture \
    -dname 'CN=Bkpr App Links fixture' -keyalg RSA -keysize 2048 -validity 30
"$build_tools/apksigner" sign --ks "$stage/key" --ks-pass pass:android --v4-signing-enabled false \
    --out "$out" "$stage/aligned.apk"
"$build_tools/apksigner" verify "$out"
