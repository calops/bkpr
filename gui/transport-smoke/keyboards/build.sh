#!/usr/bin/env bash
# Build both private smoke-test keyboard apps in .#mobile-rune; neither ships in Bkpr.
# Usage: bash gui/transport-smoke/keyboards/build.sh OUT_DIR
set -euo pipefail
umask 077

out=$(realpath -m -- "${1:?Name an output directory for the two keyboard APKs}")
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
android_dir=$(cd -- "$here/../../android" && pwd -P)
source "$android_dir/apk.sh"
use_sdk

stage=$(mktemp -d)
trap 'rm -rf -- "${stage:?}"' EXIT
profile=debug
java_sources=("$here/Keys.java")
compile_java
"$build_tools/aapt2" compile --dir "$here/res" -o "$stage/resources.zip"
keytool -genkeypair -keystore "$stage/key" -storetype PKCS12 -storepass android -alias fixture \
    -dname 'CN=Bkpr fixture keyboards' -keyalg RSA -keysize 2048 -validity 30

mkdir -p -- "$out"
for variant in a b; do
    sed "s/@variant@/${variant^^}/g" "$here/AndroidManifest.xml" > "$stage/AndroidManifest.xml"
    "$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$stage/AndroidManifest.xml" \
        --rename-manifest-package "dev.bkpr.fixture.ime.$variant" -o "$stage/raw.apk" "$stage/resources.zip"
    (cd "$stage" && zip -q raw.apk classes.dex)
    "$build_tools/zipalign" -f 4 "$stage/raw.apk" "$stage/aligned.apk"
    apk="$out/keyboard-$variant.apk"
    "$build_tools/apksigner" sign --ks "$stage/key" --ks-pass pass:android --v4-signing-enabled false \
        --out "$apk" "$stage/aligned.apk"
    "$build_tools/apksigner" verify "$apk"
done
