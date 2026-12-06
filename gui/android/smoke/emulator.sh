#!/usr/bin/env bash
set -euo pipefail

# Own this hosted runner's emulator and adb server; never select a developer device.
[[ ${RUNNER_ENVIRONMENT:-} == github-hosted && ${RUNNER_OS:-} == Linux ]]
: "${ANDROID_HOME:?}" "${RUNNER_TEMP:?}"
if (( $# < 1 )); then echo 'Usage: emulator.sh COMMAND [ARG...]' >&2; exit 2; fi
keyboard=${BKPR_ANDROID_HARDWARE_KEYBOARD:-yes}
[[ $keyboard == yes || $keyboard == no ]]
root=$(mktemp -d "$RUNNER_TEMP/bkpr-emulator.XXXXXXXX")
export ANDROID_USER_HOME="$root/android" ANDROID_AVD_HOME="$root/avd"
export ANDROID_SERIAL=emulator-5556
export ANDROID_ADB_SERVER_PORT=5038
mkdir -m 700 "$ANDROID_USER_HOME" "$ANDROID_AVD_HOME"
mkdir -p target/smoke/android-emulator
adb="$ANDROID_HOME/platform-tools/adb"
log="target/smoke/android-emulator/hw-keyboard-$keyboard.log"
avdmanager="$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager"
pid=
cleanup() {
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" || true
    fi
    "$adb" -P "$ANDROID_ADB_SERVER_PORT" kill-server || true
    rm -rf -- "$root"
}
trap cleanup EXIT
image='system-images;android-35;default;x86_64'
unset ADBHOST ADB_SERVER_SOCKET ADB_VENDOR_KEYS ADB_EMU_REMOTE_SOCKET ANDROID_ADB_SERVER_ADDRESS
export ADB_USB=0 ADB_MDNS=0 ADB_EMU=0
[[ -x "$ANDROID_HOME/emulator/emulator" && -s "$ANDROID_HOME/system-images/android-35/default/x86_64/system.img" ]]
printf 'no\n' | "$avdmanager" create avd --name bkpr-ci --package "$image" --device pixel_6
config="$ANDROID_AVD_HOME/bkpr-ci.avd/config.ini"
{ grep -vE '^hw\.(keyboard|mainKeys)=' "$config"; printf 'hw.keyboard=%s\nhw.mainKeys=no\n' "$keyboard"; } > "$config.new"
mv -- "$config.new" "$config"
# adb emu reads this emulator's console token from HOME. Share only the
# disposable home with the test drivers, never the CI account's home.
export HOME="$ANDROID_USER_HOME"
"$adb" -P "$ANDROID_ADB_SERVER_PORT" start-server
[[ -z $("$adb" -P "$ANDROID_ADB_SERVER_PORT" devices | tail -n +2 | tr -d '[:space:]') ]]
"$ANDROID_HOME/emulator/emulator" -avd bkpr-ci -port 5556 -accel on -gpu swiftshader_indirect \
    -no-window -noaudio -no-boot-anim -no-snapshot -wipe-data -cores 2 -memory 2048 \
    > "$log" 2>&1 &
pid=$!
for ((i=0; i<180; i++)); do
    if ! kill -0 "$pid" 2>/dev/null; then tail -80 "$log"; exit 1; fi
    if [[ $(timeout 3 "$adb" -s "$ANDROID_SERIAL" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r') == 1 ]]; then break; fi
    sleep 1
done
[[ $(timeout 5 "$adb" -s "$ANDROID_SERIAL" shell getprop sys.boot_completed | tr -d '\r') == 1 ]]
"$adb" -s "$ANDROID_SERIAL" shell wm size 1080x2160
"$adb" -s "$ANDROID_SERIAL" shell wm density 420
"$adb" -s "$ANDROID_SERIAL" shell input keyevent KEYCODE_WAKEUP
"$adb" -s "$ANDROID_SERIAL" shell wm dismiss-keyguard
# shellcheck source=gui/android/smoke/avd-keyboard.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/avd-keyboard.sh"
configure_avd_keyboard "$keyboard" "$adb" "$ANDROID_ADB_SERVER_PORT" "$ANDROID_SERIAL" bkpr-ci
export PATH="$ANDROID_HOME/platform-tools:$PATH"
"$@"
