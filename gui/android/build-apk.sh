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
dex_flags=()
case "$profile" in
    debug) ;;
    release) build_flags=(--release); dex_flags=(--release) ;;
    *) printf 'Unknown Android build profile: %s\n' "$profile" >&2; exit 2 ;;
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
case "$abi" in
    arm64-v8a) triple=aarch64-linux-android ;;
    x86_64) triple=x86_64-linux-android ;;
esac

umask 077
mkdir -p "$CARGO_TARGET_DIR"
stage=$(mktemp -d "$CARGO_TARGET_DIR/apk.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT

mkdir -p "$stage/classes" "$stage/assets" "$stage/res/drawable-nodpi"
cp -R res/. "$stage/res/"
manifest="$stage/AndroidManifest.xml"
python3 - "$manifest" "$profile" <<'PY'
import sys
import xml.etree.ElementTree as ET

ns = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", ns)
tree = ET.parse("AndroidManifest.xml")
tree.getroot().find("application").set(f"{{{ns}}}debuggable", str(sys.argv[2] == "debug").lower())
tree.write(sys.argv[1], encoding="utf-8", xml_declaration=True)
PY
java_sources=(java/dev/bkpr/android/{BkprActivity,AttachmentDownloads,AttachmentPicker,AttachmentOpenActivity,ClipboardBridge,ExternalLinkPolicy}.java)
java_deps=()
extra_link=()
if [[ $flavor == foreground ]]; then
    cache="$CARGO_TARGET_DIR/unifiedpush"
    mkdir -p "$stage/connector" "$stage/generated"
    bash fetch-maven.sh "$cache"
    while read -r sha path; do
        [[ $sha && $sha != \#* ]] || continue
        file=${path##*/}
        case "$file" in
            *.aar)
                unzip -q "$cache/$file" 'classes.jar' 'AndroidManifest.xml' 'res/*' -d "$stage/connector"
                java_deps+=("$stage/connector/classes.jar")
                cp -R "$stage/connector/res/." "$stage/res/"
                ;;
            r8-*.jar) ANDROID_D8_JAR="$cache/$file" ;;
            *.jar)
                java_deps+=("$cache/$file")
                # D8 drops resources; the parser reads its entity table from the APK root.
                if [[ $file == commonmark-[0-9]* ]]; then
                    unzip -q "$cache/$file" org/commonmark/internal/util/entities.txt -d "$stage/java-resources"
                fi
                ;;
        esac
    done < unifiedpush-maven.lock
    python3 - "$manifest" "$stage/connector/AndroidManifest.xml" <<'PY'
import sys
import xml.etree.ElementTree as ET

ns = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", ns)
ET.register_namespace("tools", "http://schemas.android.com/tools")
android = "{" + ns + "}"
tree = ET.parse(sys.argv[1])
root = tree.getroot()
root.set("package", "dev.bkpr")
app = root.find("application")
app.set(android + "label", "bkpr")
for permission in ("INTERNET", "POST_NOTIFICATIONS"):
    root.insert(1, ET.Element("uses-permission", {android + "name": "android.permission." + permission}))

# Carry the verified AAR's receiver, package-visibility queries and library permissions
# into the foreground flavor. The offline flavor never downloads or links the AAR.
connector = ET.parse(sys.argv[2]).getroot()
for node in connector:
    if node.tag in ("uses-permission", "queries"):
        root.insert(1, node)
    elif node.tag == "application":
        for component in node:
            app.append(component)
    elif node.tag != "uses-sdk":
        sys.exit(f"Review new UnifiedPush manifest entry: {node.tag}")
service = ET.SubElement(app, "service", {
    android + "name": "dev.bkpr.android.BkprPushService", android + "exported": "false",
})
intent = ET.SubElement(service, "intent-filter")
ET.SubElement(intent, "action", {android + "name": "org.unifiedpush.android.connector.PUSH_EVENT"})
ET.SubElement(app, "activity", {
    android + "name": "dev.bkpr.android.PushTapActivity", android + "exported": "false",
    android + "excludeFromRecents": "true", android + "theme": "@android:style/Theme.NoDisplay",
})
ET.SubElement(app, "activity", {
    android + "name": "dev.bkpr.android.AttachmentOpenActivity", android + "exported": "false",
    android + "excludeFromRecents": "true", android + "theme": "@android:style/Theme.NoDisplay",
})
tree.write(sys.argv[1], encoding="utf-8", xml_declaration=True)
PY
    java_sources+=(java/dev/bkpr/android/{BkprPushService,NotificationMarkdown,PushBridge,PushPayload,PushTapActivity}.java)
    extra_link=(--java "$stage/generated" --extra-packages org.unifiedpush.android.connector)
    rsvg-convert --width=72 --height=72 \
        --output="$stage/res/drawable-nodpi/notification_bee.png" ../../crates/bkpr-client/assets/bee.svg
fi

# D8 can add its own support methods to the app, so ship the notice of the one in use.
unzip -q "$ANDROID_D8_JAR" LICENSE -d "$stage/d8"
notices=android
if [[ $flavor == foreground ]]; then notices=android-foreground; fi
cargo fetch --locked  # collect.py reads the crates offline
python3 ../../licenses/collect.py --output-name "$notices" --target "$triple" \
    --manifest Cargo.toml "${features[@]}" --root d8="$stage/d8" --root ndk="$ANDROID_NDK_HOME" \
    --root rust="$(rustc --print sysroot)/share/doc/rust" "$stage/assets/licenses"

# Keep the canonical bee inside an adaptive icon's 66dp safe zone on its 108dp canvas.
rsvg-convert --width=248 --height=248 --page-width=432 --page-height=432 \
    --left=92 --top=92 --output="$stage/res/drawable-nodpi/launcher_bee.png" \
    ../../assets/logo/bkpr-notification.svg
"$build_tools/aapt2" compile --dir "$stage/res" -o "$stage/resources.zip"
"$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$manifest" "${extra_link[@]}" \
    -A "$stage/assets" -o "$stage/unaligned.apk" "$stage/resources.zip"
if [[ $flavor == foreground ]]; then
    java_sources+=("$stage/generated/"{dev/bkpr,org/unifiedpush/android/connector}/R.java)
fi
classpath=$(IFS=:; printf '%s' "$ANDROID_JAR${java_deps[*]:+:}${java_deps[*]}")
javac --release 8 -classpath "$classpath" -d "$stage/classes" "${java_sources[@]}"
jar --create --file "$stage/classes.jar" -C "$stage/classes" .
java -cp "$ANDROID_D8_JAR" com.android.tools.r8.D8 "${dex_flags[@]}" --min-api 26 --lib "$ANDROID_JAR" \
    --output "$stage" "$stage/classes.jar" "${java_deps[@]}"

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
cargo ndk --target "$abi" --platform 26 rustc --config "$stage/cargo.toml" --locked --lib --jobs 8 \
    "${features[@]}" "${build_flags[@]}" -- -C link-arg=-Wl,-z,defs

library="lib/$abi/libbkpr_mobile_android.so"
mkdir -p "$stage/$(dirname "$library")"
ln -s "$CARGO_TARGET_DIR/$triple/$profile/libbkpr_mobile_android.so" "$stage/$library"
(
    cd "$stage"
    zip -q unaligned.apk classes*.dex
    zip -q -0 unaligned.apk "$library"
    if [[ -d java-resources ]]; then (cd java-resources && zip -q -r ../unaligned.apk .); fi
)
"$build_tools/zipalign" -P 16 -f 4 "$stage/unaligned.apk" "$stage/preview.apk"

if [[ $profile == release ]]; then
    "$build_tools/zipalign" -c -P 16 4 "$stage/preview.apk"
    apk="$CARGO_TARGET_DIR/bkpr-mobile-$name-$abi-release-unsigned.apk"
    mv -f -- "$stage/preview.apk" "$apk"
    printf 'Unsigned release APK: %s\n' "$apk"
    exit 0
fi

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
