# APK assembly for gui/rune/build-apk.sh. Source it from a
# `set -euo pipefail` script after setting:
#   android_dir  this directory
#   stage        private staging directory of this build
#   manifest     the staged AndroidManifest.xml these functions extend
#   abi profile  target ABI (arm64-v8a or x86_64) and debug or release
#   entry_time   UTC time for every entry these functions add, so that equal contents make equal
#                archives
#   ANDROID_JAR ANDROID_D8_JAR build_tools  verified SDK inputs
# Callers may add to the `java_*` and `extra_link` arrays and set the options below. `use_sdk`
# sets the three SDK variables and may run before the others exist.

repo_dir=$(cd -- "$android_dir/../.." && pwd -P)
# Verified third-party inputs.
android_cache="$repo_dir/target/gui-android"
# Host classes; the caller adds its BkprActivity.
java_sources=("$android_dir"/java/dev/bkpr/android/{ActivityBridge,AttachmentDownloads,AttachmentPicker,AttachmentOpenActivity,BarPaper,ChatWebLink,ClipboardBridge}.java)
java_deps=()
extra_link=()
# Prebuilt native libraries that go beside the app's own.
extra_libraries=()
# A stylesheet that recolors the launcher icon: one rule whose selector is a [fill="…"] that
# the artwork uses exactly once.
launcher_style=

# Check and export the pinned Android SDK and NDK; see gui/android/README.md.
use_sdk() {
    local path ndk_version
    export ANDROID_HOME=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
    : "${ANDROID_HOME:?Set ANDROID_HOME to an existing Android SDK; see gui/android/README.md}"
    ndk_version=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["revision"])' "$repo_dir/nix/mobile-ndk.json")
    export ANDROID_NDK_HOME=${BKPR_ANDROID_NDK:-"$ANDROID_HOME/ndk/$ndk_version"}
    export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME" ANDROID_NDK="$ANDROID_NDK_HOME"
    export ANDROID_BUILD_TOOLS_VERSION=35.0.0
    # cargo-ndk sets ANDROID_PLATFORM to the native API floor, not the Java compile SDK.
    export ANDROID_JAR="$ANDROID_HOME/platforms/android-37.0/android.jar"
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
        printf 'The Android builds are pinned to NDK %s; got %s\n' "$ndk_version" "$ANDROID_NDK_HOME" >&2
        exit 1
    fi
}

# Stage SOURCE as the build's manifest, debuggable only in debug builds.
stage_manifest() {
    python3 - "$1" "$manifest" "$profile" <<'PY'
import sys
import xml.etree.ElementTree as ET

ns = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", ns)
tree = ET.parse(sys.argv[1])
tree.getroot().find("application").set(f"{{{ns}}}debuggable", str(sys.argv[3] == "debug").lower())
tree.write(sys.argv[2], encoding="utf-8", xml_declaration=True)
PY
}

# Add the UnifiedPush connector, notification service and connected permissions.
add_foreground() {
    local cache="$android_cache/unifiedpush" sha path file
    mkdir -p "$stage/connector" "$stage/generated" "$stage/res/drawable-nodpi"
    bash "$android_dir/fetch-maven.sh" --offline "$cache"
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
    done < "$android_dir/unifiedpush-maven.lock"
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
# into the app.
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
    android + "taskAffinity": "", android + "excludeFromRecents": "true",
    android + "theme": "@android:style/Theme.NoDisplay",
})
tree.write(sys.argv[1], encoding="utf-8", xml_declaration=True)
PY
    java_sources+=("$android_dir"/java/dev/bkpr/android/{BkprPushService,NotificationMarkdown,PushBridge,PushPayload,PushTapActivity}.java)
    extra_link+=(--java "$stage/generated" --extra-packages org.unifiedpush.android.connector)
    rsvg-convert --width=72 --height=72 \
        --output="$stage/res/drawable-nodpi/notification_bee.png" "$repo_dir/crates/bkpr-client/assets/bee.svg"
}

# Use the same stripped bytes when packaging the app and checking a preview before signing.
stage_rune_library() {
    local ndk_bin=("$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin)
    "${ndk_bin[0]}/llvm-strip" --strip-debug -o "$stage/libbkpr_mobile_rune.so" \
        "$CARGO_TARGET_DIR/$triple/$profile/libbkpr_mobile_rune.so"
}

# Check the copy, as another build may replace the original meanwhile. Preserve links for rejection.
stage_widget_host() {
    cp -RPT -- "$repo_dir/target/widget-host-android/$abi-$profile" "$stage/widgets"
    bash "$repo_dir/experiments/psychoscript-widget/android/check.sh" "$abi" "$profile" "$stage/widgets"
}

# Let the app run chat widgets: add the isolated services, their Java side, and the host library
# with its notices, which experiments/psychoscript-widget/android/build.sh made before.
add_widgets() {
    stage_widget_host
    mkdir -p "$stage/assets"
    mv -T -- "$stage/widgets/licenses" "$stage/assets/licenses-widgets"
    extra_libraries+=("$stage/widgets/libbkpr_widget_host.so")
    java_sources+=("$android_dir"/java/dev/bkpr/android/{WidgetNative,WidgetProcess,WidgetService}.java)
    python3 - "$manifest" <<'PY'
import sys
import xml.etree.ElementTree as ET

ns = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", ns)
android = "{" + ns + "}"
tree = ET.parse(sys.argv[1])
app = tree.getroot().find("application")
# WidgetProcess.SLOTS lists the same ones.
for slot in range(8):
    ET.SubElement(app, "service", {
        android + "name": f"dev.bkpr.android.WidgetService$Slot{slot}",
        android + "exported": "false", android + "isolatedProcess": "true",
        android + "process": f":widget{slot}",
    })
tree.write(sys.argv[1], encoding="utf-8", xml_declaration=True)
PY
}

# Collect the notices NAME of the crate in the current directory; extra arguments go to collect.py.
collect_notices() {
    local name=$1 triple=$2
    shift 2
    # D8 can add its own support methods to the app, so ship the notice of the one in use.
    unzip -q "$ANDROID_D8_JAR" LICENSE -d "$stage/d8"
    cargo fetch --locked  # collect.py reads the crates offline
    python3 "$repo_dir/licenses/collect.py" --output-name "$name" --target "$triple" \
        --manifest Cargo.toml "$@" --root d8="$stage/d8" --root ndk="$ANDROID_NDK_HOME" \
        --root rust="$(rustc --print sysroot)/share/doc/rust" "$stage/assets/licenses"
}

# Draw the launcher icon's foreground as PNG file OUTPUT.
render_launcher() {
    local artwork="$repo_dir/assets/logo/bkpr-notification.svg" style=() fill
    if [[ $launcher_style ]]; then
        fill=$(grep -o 'fill="[^"]*"' "$launcher_style") || fill=
        if [[ ! $fill || $(grep -oF -- "$fill" "$artwork" | wc -l) != 1 ]]; then
            printf '%s does not select exactly one shape of %s\n' "$launcher_style" "$artwork" >&2
            return 1
        fi
        style=(--stylesheet "$launcher_style")
    fi
    # Keep the canonical bee inside an adaptive icon's 66dp safe zone on its 108dp canvas.
    rsvg-convert --width=248 --height=248 --page-width=432 --page-height=432 \
        --left=92 --top=92 "${style[@]}" --output="$1" "$artwork"
}

# Link resources, assets and the manifest into the unaligned APK.
link_resources() {
    mkdir -p "$stage/assets" "$stage/res/drawable-nodpi"
    cp -R "$android_dir/res/." "$stage/res/"
    render_launcher "$stage/res/drawable-nodpi/launcher_bee.png"
    "$build_tools/aapt2" compile --dir "$stage/res" -o "$stage/resources.zip"
    "$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$manifest" "${extra_link[@]}" \
        -A "$stage/assets" -o "$stage/unaligned.apk" "$stage/resources.zip"
    if [[ -d $stage/generated ]]; then
        java_sources+=("$stage/generated/"{dev/bkpr,org/unifiedpush/android/connector}/R.java)
    fi
}

# Compile the Java host and convert it and its dependencies to DEX.
compile_java() {
    local flags=() classpath
    if [[ $profile == release ]]; then flags=(--release); fi
    classpath=$(IFS=:; printf '%s' "$ANDROID_JAR${java_deps[*]:+:}${java_deps[*]}")
    mkdir -p "$stage/classes"
    javac --release 8 -classpath "$classpath" -d "$stage/classes" "${java_sources[@]}"
    jar --create --file "$stage/classes.jar" -C "$stage/classes" .
    java -cp "$ANDROID_D8_JAR" com.android.tools.r8.D8 "${flags[@]}" --min-api 26 --lib "$ANDROID_JAR" \
        --output "$stage" "$stage/classes.jar" "${java_deps[@]}"
}

# Add the code and native library SO, align, sign debug builds, and publish as OUTPUT-<profile>.apk.
package_apk() {
    local so=$1 output=$2 file libraries=() apk keystore added
    : "${entry_time:?Set entry_time before packaging}"
    mkdir -p "$stage/lib/$abi"
    for file in "$so" "${extra_libraries[@]}"; do
        libraries+=("lib/$abi/$(basename "$file")")
        ln -s "$file" "$stage/${libraries[-1]}"
    done
    (
        cd "$stage"
        # ZIP stores local time; -X leaves out the access times and owner.
        export TZ=UTC
        added=(classes*.dex "${libraries[@]}")
        if [[ -d java-resources ]]; then added+=(java-resources); fi
        find -L "${added[@]}" -exec touch -d "$entry_time" {} +
        zip -qX unaligned.apk classes*.dex
        zip -qX -0 unaligned.apk "${libraries[@]}"
        if [[ -d java-resources ]]; then (cd java-resources && zip -qX -r ../unaligned.apk .); fi
    )
    "$build_tools/zipalign" -P 16 -f 4 "$stage/unaligned.apk" "$stage/aligned.apk"
    if [[ $profile == release ]]; then
        "$build_tools/zipalign" -c -P 16 4 "$stage/aligned.apk"
        apk="$output-release-unsigned.apk"
        mv -f -- "$stage/aligned.apk" "$apk"
        printf 'Unsigned release APK: %s\n' "$apk"
        return
    fi
    # One throwaway key per checkout, so a rebuilt debug APK installs over the last and keeps its data.
    keystore="$android_cache/debug.keystore"
    if [[ ! -f "$keystore" ]]; then
        mkdir -p "$android_cache"
        keytool -genkeypair -keystore "$keystore" -storetype PKCS12 \
            -storepass android -keypass android -alias androiddebugkey \
            -dname 'CN=Bkpr Android Preview Debug' -keyalg RSA -keysize 2048 -validity 10000
    fi
    "$build_tools/apksigner" sign --ks "$keystore" --ks-key-alias androiddebugkey \
        --ks-pass pass:android --v4-signing-enabled false "$stage/aligned.apk"
    "$build_tools/apksigner" verify "$stage/aligned.apk"
    "$build_tools/zipalign" -c -P 16 4 "$stage/aligned.apk"
    apk="$output-debug.apk"
    mv -f -- "$stage/aligned.apk" "$apk"
    printf 'Debug APK: %s\n' "$apk"
}
