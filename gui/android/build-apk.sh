#!/usr/bin/env bash
set -euo pipefail

case "${1:-arm64-v8a}" in
    arm64-v8a|x86_64) abi=${1:-arm64-v8a} ;;
    *) printf 'Usage: bash %s [arm64-v8a|x86_64] [offline|foreground]\n' "$0" >&2; exit 2 ;;
esac
flavor=${2:-offline}
features=()
case "$flavor" in
    offline) name=preview ;;
    foreground) name=foreground; features=(--features foreground) ;;
    *) printf 'Unknown Android flavor: %s\n' "$flavor" >&2; exit 2 ;;
esac

host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
cd -- "$host_dir"
export CARGO_TARGET_DIR="$host_dir/../../target/gui-android"

export ANDROID_HOME=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
: "${ANDROID_HOME:?Set ANDROID_HOME to an existing Android SDK; see gui/android/README.md}"
ndk_version=$(python3 -c 'import json; print(json.load(open("../../nix/mobile-ndk.json"))["revision"])')
export ANDROID_NDK_HOME=${BKPR_ANDROID_NDK:-"$ANDROID_HOME/ndk/$ndk_version"}
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME" ANDROID_NDK="$ANDROID_NDK_HOME"
export ANDROID_BUILD_TOOLS_VERSION=35.0.0
# cargo-ndk sets ANDROID_PLATFORM to the native API floor, not the Java compile SDK.
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export ANDROID_D8_JAR="$ANDROID_HOME/build-tools/$ANDROID_BUILD_TOOLS_VERSION/lib/d8.jar"
build_tools="$ANDROID_HOME/build-tools/$ANDROID_BUILD_TOOLS_VERSION"
for path in "$ANDROID_JAR" "$ANDROID_D8_JAR" "$ANDROID_NDK_HOME/source.properties" \
    "$build_tools/aapt2" "$build_tools/zipalign" "$build_tools/apksigner"; do
    if [[ ! -f "$path" ]]; then
        printf 'Missing Android SDK or NDK file: %s\n' "$path" >&2
        exit 1
    fi
done

if ! grep -Fxq "Pkg.Revision = $ndk_version" "$ANDROID_NDK_HOME/source.properties"; then
    printf 'The pinned Skia Android binaries require NDK %s; got %s\n' "$ndk_version" "$ANDROID_NDK_HOME" >&2
    exit 1
fi
cargo ndk --target "$abi" --platform 26 rustc --locked --lib --jobs 8 "${features[@]}" -- -C link-arg=-Wl,-z,defs
case "$abi" in
    arm64-v8a) triple=aarch64-linux-android ;;
    x86_64) triple=x86_64-linux-android ;;
esac

umask 077
stage=$(mktemp -d "$CARGO_TARGET_DIR/apk.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$stage/assets/licenses"
cp ../preview/JetBrainsMono-NerdFont-{OFL.txt,NOTICE} \
    ../../crates/bkpr-client/assets/{NOTICE,MaterialDesign-LICENSE,Apache-2.0.txt} \
    "$stage/assets/licenses/"
manifest=AndroidManifest.xml
if [[ $flavor == foreground ]]; then
    manifest="$stage/AndroidManifest.xml"
    python3 - "$manifest" <<'PY'
import sys
import xml.etree.ElementTree as ET

ns = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", ns)
tree = ET.parse("AndroidManifest.xml")
root = tree.getroot()
root.set("package", "dev.bkpr.foreground")
app = root.find("application")
app.set(f"{{{ns}}}label", "Bkpr Foreground Lab")
root.insert(1, ET.Element("uses-permission", {f"{{{ns}}}name": "android.permission.INTERNET"}))
tree.write(sys.argv[1], encoding="utf-8", xml_declaration=True)
PY
fi
cp -R res "$stage/res"
mkdir -p "$stage/res/drawable-nodpi"
# Keep the canonical bee inside an adaptive icon's 66dp safe zone on its 108dp canvas.
rsvg-convert --width=248 --height=248 --page-width=432 --page-height=432 \
    --left=92 --top=92 --output="$stage/res/drawable-nodpi/launcher_bee.png" \
    ../../crates/bkpr-client/assets/bee.svg
"$build_tools/aapt2" compile --dir "$stage/res" -o "$stage/resources.zip"
"$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$manifest" \
    -A "$stage/assets" -o "$stage/unaligned.apk" "$stage/resources.zip"
library="lib/$abi/libbkpr_mobile_android.so"
mkdir -p "$stage/$(dirname "$library")"
ln -s "$CARGO_TARGET_DIR/$triple/debug/libbkpr_mobile_android.so" "$stage/$library"
(cd "$stage" && zip -q -0 unaligned.apk "$library")
"$build_tools/zipalign" -P 16 -f 4 "$stage/unaligned.apk" "$stage/preview.apk"

keystore="$CARGO_TARGET_DIR/debug.keystore"
if [[ ! -f "$keystore" ]]; then
    keytool -genkeypair -keystore "$keystore" -storetype PKCS12 \
        -storepass android -keypass android -alias androiddebugkey \
        -dname 'CN=Bkpr Android Preview Debug' -keyalg RSA -keysize 2048 -validity 10000
fi
"$build_tools/apksigner" sign --ks "$keystore" --ks-key-alias androiddebugkey \
    --ks-pass pass:android --v4-signing-enabled false "$stage/preview.apk"
"$build_tools/apksigner" verify "$stage/preview.apk"
"$build_tools/zipalign" -c -P 16 4 "$stage/preview.apk"
apk="$CARGO_TARGET_DIR/bkpr-mobile-$name-$abi-debug.apk"
mv -f -- "$stage/preview.apk" "$apk"
printf 'Debug APK: %s\n' "$apk"
