#!/usr/bin/env bash
# Build the document provider that android_fixes.py installs beside Bkpr, signed with a key made for this build.
# Usage (inside `nix develop --impure .#mobile-rune`): gui/transport-smoke/documents/build.sh OUT.apk
set -euo pipefail

out=$(realpath -- "${1:?Name the APK to write}")
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
android_dir=$(cd -- "$here/../../android" && pwd -P)
source "$android_dir/apk.sh"
use_sdk

stage=$(mktemp -d)
trap 'rm -rf -- "${stage:?}"' EXIT
sources=("$here"/java/dev/bkpr/fixture/*.java)
mkdir "$stage/classes"
javac --release 11 -Xlint:-options -classpath "$ANDROID_JAR" -d "$stage/classes" "${sources[@]}"
java -cp "$ANDROID_D8_JAR" com.android.tools.r8.D8 --min-api 26 --lib "$ANDROID_JAR" --output "$stage" \
    "$stage"/classes/dev/bkpr/fixture/*.class
"$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$here/AndroidManifest.xml" -o "$stage/raw.apk"
(cd "$stage" && zip -q raw.apk classes.dex)
"$build_tools/zipalign" 4 "$stage/raw.apk" "$stage/aligned.apk"
keytool -genkeypair -keystore "$stage/key" -storetype PKCS12 -storepass android -alias fixture \
    -dname 'CN=Bkpr fixture documents' -keyalg RSA -keysize 2048 -validity 30 2>/dev/null
"$build_tools/apksigner" sign --ks "$stage/key" --ks-pass pass:android --v4-signing-enabled false \
    --out "$out" "$stage/aligned.apk"
"$build_tools/apksigner" verify "$out"
