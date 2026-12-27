#!/usr/bin/env bash
# Verify a Rune APK as build-apk.sh wrote it (inside `nix develop --impure .#mobile-rune`), given
# the same arguments. The first failed check, or tool that fails, ends it. A debug APK must be
# signed; a release APK must be unsigned, because signing comes after this.
# Usage: gui/rune/smoke/verify-apk.sh APK x86_64|arm64-v8a debug|release experiment|official local|ci
set -euo pipefail

(( $# == 5 )) || { sed -n 's/^# Usage: /Usage: /p' "$0" >&2; exit 2; }
abi=$2 profile=$3 variant=$4 origin=$5
host_dir=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
android_dir=$host_dir/../android
source "$host_dir/variant.sh"
source "$android_dir/apk.sh"
set_launcher_style
use_sdk
case "$abi" in
    arm64-v8a) triple=aarch64-linux-android machine=AArch64 ;;
    x86_64) triple=x86_64-linux-android machine='Advanced Micro Devices X86-64' ;;
    *) printf 'Unknown ABI: %s\n' "$abi" >&2; exit 2 ;;
esac
case "$profile" in debug) debuggable=true ;; release) debuggable=false ;; *) printf 'Unknown profile: %s\n' "$profile" >&2; exit 2 ;; esac
apk=$(realpath -e -- "$1")
library=lib/$abi/libbkpr_mobile_rune.so
host_library=lib/$abi/libbkpr_widget_host.so
libraries=("$library" "$host_library")
ndk_bin=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

expect() {
    if [[ $2 != "$3" ]]; then
        printf 'FAIL %s\n  expected: %s\n  found:    %s\n' "$1" "$2" "$3" >&2
        exit 1
    fi
    printf 'ok   %s\n' "$1"
}
# Print what PATTERN captures on each matching line of FILE, or nothing.
capture() { sed -nE "s/$1/\1/p" "$2"; }

sha256sum "$apk"

status=0
"$build_tools/apksigner" verify --verbose --print-certs "$apk" > "$work/signature" 2>&1 || status=$?
block=$(python3 - "$apk" <<'PY'
import re
import sys
import zipfile

path = sys.argv[1]
with zipfile.ZipFile(path) as apk:
    signed = [name for name in apk.namelist() if re.fullmatch(r"META-INF/[^/]*\.(MF|SF|RSA|DSA|EC)", name)]
    start = apk.start_dir
with open(path, "rb") as raw:
    raw.seek(max(start - 16, 0))
    print("present" if signed or raw.read(16) == b"APK Sig Block 42" else "absent")
PY
)
if [[ $profile == release ]]; then
    expect 'no signature' absent "$block"
    expect 'apksigner finds none' '1 DOES NOT VERIFY' "$status $(head -n 1 "$work/signature")"
else
    expect 'signature verifies' 0 "$status"
    expect 'one signer' 1 "$(capture '^Number of signers: (.*)$' "$work/signature")"
fi
"$build_tools/zipalign" -c -P 16 4 "$apk"
expect 'zip alignment' 0 $?

"$build_tools/aapt2" dump badging "$apk" > "$work/badging"
expect 'package' "$package" "$(capture "^package: name='([^']*)'.*" "$work/badging")"
expect 'version code' "$version_code" "$(capture "^package: .* versionCode='([^']*)'.*" "$work/badging")"
expect 'version name' "$version_name" "$(capture "^package: .* versionName='([^']*)'.*" "$work/badging")"
expect 'label' "$label" "$(capture "^application-label:'(.*)'$" "$work/badging")"
expect 'minimum SDK' 26 "$(capture "^minSdkVersion:'(.*)'$" "$work/badging")"
expect 'target SDK' 34 "$(capture "^targetSdkVersion:'(.*)'$" "$work/badging")"
expect 'declared ABI' "'$abi'" "$(capture '^native-code: (.*)$' "$work/badging")"
expect 'launcher activity' dev.bkpr.android.BkprActivity "$(capture "^launchable-activity: name='([^']*)'.*" "$work/badging")"
"$build_tools/aapt2" dump xmltree --file AndroidManifest.xml "$apk" > "$work/manifest"
expect 'debuggable' "$debuggable" "$(capture '.*:debuggable\(0x[0-9a-f]+\)=(.*)$' "$work/manifest")"
expect 'no backup of app data' false "$(capture '.*:allowBackup\(0x[0-9a-f]+\)=(.*)$' "$work/manifest")"
# The only provider lends copied pictures out by URI grant and is closed otherwise.
awk '/ E: /{inside = / E: provider /} inside' "$work/manifest" > "$work/provider"
expect 'one provider, by grant only' \
    "$(printf '%s\n' authorities="$package.rune.clipboard" exported=false grantUriPermissions=true name=dev.rune.RuneClipboardProvider)" \
    "$(sed -nE 's/^ *A: .*:([A-Za-z]+)\(0x[0-9a-f]+\)="?([^" ]*).*/\1=\2/p' "$work/provider" | LC_ALL=C sort)"
# Widget scripts run only in isolated processes, and nothing outside can reach those.
awk '/ E: /{inside = / E: service /; if (inside) print "service"} inside' "$work/manifest" > "$work/services"
expect 'services' "$(
    # The push connector's own, which a distributor binds to.
    echo 'exported=true name=org.unifiedpush.android.connector.internal.RaiseToForegroundService'
    echo 'exported=false name=dev.bkpr.android.BkprPushService'
    for slot in {0..7}; do
        printf 'exported=false isolatedProcess=true name=dev.bkpr.android.WidgetService$Slot%s process=:widget%s\n' "$slot" "$slot"
    done
)" "$(python3 - "$work/services" <<'PY'
import re
import sys

for service in open(sys.argv[1], encoding="utf-8").read().split("service\n")[1:]:
    found = re.findall(r'^ *A: .*:([A-Za-z]+)\(0x[0-9a-f]+\)="?([^"\s]*)', service, re.M)
    print(*sorted(f"{name}={value}" for name, value in found))
PY
)"
"$build_tools/aapt2" dump permissions "$apk" > "$work/permissions"
expect 'permissions' \
    "$(printf "uses-permission: name='android.permission.%s'\n" INTERNET POST_NOTIFICATIONS WAKE_LOCK)" \
    "$(sed -nE 's/^[[:space:]]*((uses-)?permission[^:]*: .*)$/\1/p' "$work/permissions" | LC_ALL=C sort)"

# The icon must be exactly what this checkout draws. aapt2 rewrites PNG files, so it converts the
# expected drawing too.
mkdir -p "$work/res/drawable-nodpi"
render_launcher "$work/res/drawable-nodpi/launcher_bee.png"
"$build_tools/aapt2" compile --dir "$work/res" -o "$work/expected.zip"
printf '<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="dev.bkpr.expected"/>' > "$work/expected.xml"
"$build_tools/aapt2" link -I "$ANDROID_JAR" --manifest "$work/expected.xml" --min-sdk-version 26 \
    -o "$work/expected.apk" "$work/expected.zip"
bee=res/drawable-nodpi-v4/launcher_bee.png
expect "launcher bee ($origin)" "$(unzip -p "$work/expected.apk" "$bee" | sha256sum)" "$(unzip -p "$apk" "$bee" | sha256sum)"
launcher=res/mipmap-anydpi-v26/launcher.xml
expect 'launcher icon' "$launcher" "$(capture "^application-icon-[0-9]+:'(.*)'$" "$work/badging" | sort -u)"
"$build_tools/aapt2" dump resources "$apk" > "$work/resources"
expect 'one launcher bee' 1 "$(grep -c 'launcher_bee\.png' "$work/resources")"
bee_id=$(capture '^ *resource (0x[0-9a-f]+) drawable\/launcher_bee$' "$work/resources")
"$build_tools/aapt2" dump xmltree --file "$launcher" "$apk" > "$work/launcher"
# 0x0106000b is @android:color/white.
expect 'launcher layers' "@0x0106000b @$bee_id" \
    "$(capture '.*:drawable\(0x[0-9a-f]+\)=(@0x[0-9a-f]+).*' "$work/launcher" | xargs)"

python3 - "$apk" "${libraries[*]}" "$work" "$HOME" "${CARGO_HOME:-$HOME/.cargo}" "$repo_dir" <<'PY'
import os
import sys
import zipfile

path, expected, output, *private = sys.argv[1:]
expected = expected.split()
with zipfile.ZipFile(path) as apk:
    names = apk.namelist()
    if (broken := apk.testzip()) or len(names) != len(set(names)):
        sys.exit(f"FAIL damaged or repeated entry: {broken or 'repeated'}")
    libraries = [name for name in names if name.startswith("lib/") or name.endswith(".so")]
    if libraries != expected or any(
            apk.getinfo(name).compress_type != zipfile.ZIP_STORED for name in expected):
        sys.exit(f"FAIL expected only {expected}, stored uncompressed; found {libraries}")
    for name in names:
        data = apk.read(name)
        if name in expected:
            with open(os.path.join(output, os.path.basename(name)), "wb") as file:
                file.write(data)
        for directory in private:
            if directory.encode() + b"/" in data:
                sys.exit(f"FAIL {name} contains a path of the machine that built it: {directory}")
PY
printf 'ok   entries, %s stored, no build machine paths\n' "${libraries[*]##*/}"
for file in "${libraries[@]##*/}"; do
    "$ndk_bin/llvm-readelf" -h "$work/$file" > "$work/header"
    expect "$file machine" "$machine" "$(capture '^ *Machine: +(.*)$' "$work/header")"
    "$ndk_bin/llvm-readelf" -lW "$work/$file" > "$work/segments"
    expect "$file segments, 16 KiB" 0x4000 "$(awk '$1 == "LOAD" { print $NF }' "$work/segments" | sort -u)"
done
"$ndk_bin/llvm-nm" -D --defined-only "$work/${library##*/}" > "$work/symbols"
expect 'JNI_OnLoad exported' 1 "$(grep -c ' T JNI_OnLoad$' "$work/symbols")"
"$ndk_bin/llvm-nm" -D --defined-only "$work/${host_library##*/}" > "$work/symbols"
expect 'widget host exports' 'Java_dev_bkpr_android_WidgetNative_leave Java_dev_bkpr_android_WidgetNative_serve' \
    "$(awk '{ print $NF }' "$work/symbols" | LC_ALL=C sort | xargs)"
"$ndk_bin/llvm-readelf" -dW "$work/${host_library##*/}" > "$work/needed"
expect 'widget host needs only system libraries' '' \
    "$(capture '.*\(NEEDED\).*\[(.*)\]$' "$work/needed" | grep -vxE 'lib(c|m|dl|log|android)\.so' || true)"

python3 "$repo_dir/licenses/check.py" --output-name android-rune --target "$triple" \
    --notices assets/licenses --binary "$library" "$apk"
python3 "$repo_dir/licenses/check.py" --output-name widgets-android --target "$triple" \
    --notices assets/licenses-widgets --binary "$host_library" "$apk"
echo 'ok   license notices'
