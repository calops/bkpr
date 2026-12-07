#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo 'Usage: local-emulator.sh {PREVIEW_APK [FOREGROUND_APK] | --foreground-only FOREGROUND_APK} [-- COMMAND [ARG...]]' >&2
    exit 2
}
fail() { echo "local-emulator: $*" >&2; exit 1; }

(( $# )) || usage
preview= foreground=
if [[ $1 == --foreground-only ]]; then
    (( $# >= 2 )) || usage
    foreground=$2
    shift 2
else
    preview=$1
    shift
    if (( $# )) && [[ $1 != -- ]]; then
        foreground=$1
        shift
    fi
fi
if (( $# )); then
    [[ $1 == -- ]] && (( $# > 1 )) || usage
    shift
fi
[[ ! $preview || -f $preview ]] || fail "Preview APK not found: $preview"
[[ $preview || $foreground ]] || usage
[[ ! $foreground || -f $foreground ]] || fail "Foreground APK not found: $foreground"
keyboard=${BKPR_ANDROID_HARDWARE_KEYBOARD:-yes}
[[ $keyboard == yes || $keyboard == no ]] || fail 'BKPR_ANDROID_HARDWARE_KEYBOARD must be yes or no.'
[[ ${BKPR_ANDROID_EMULATOR_SDK:-} ]] || fail 'Enter .#mobile-android-emulator after explicitly accepting the Android SDK license.'
[[ -r /dev/kvm && -w /dev/kvm ]] || fail 'Read/write access to /dev/kvm is required.'
[[ ${DISPLAY:-} ]] || fail 'An X11 or Xwayland display is required for the visible emulator.'

export ANDROID_HOME="$BKPR_ANDROID_EMULATOR_SDK" ANDROID_SDK_ROOT="$BKPR_ANDROID_EMULATOR_SDK"
export PATH="$ANDROID_HOME/platform-tools:$PATH"
export ANDROID_ADB_SERVER_PORT=5038
console_port=5556
export ANDROID_SERIAL="emulator-$console_port"
avd=bkpr-local
adb="$ANDROID_HOME/platform-tools/adb"
emulator="$ANDROID_HOME/emulator/emulator"
image=system-images/android-35/default/x86_64
[[ -x $adb && -x $emulator && -s $ANDROID_HOME/$image/system.img ]] || fail 'The pinned runtime SDK is incomplete.'
for port in "$ANDROID_ADB_SERVER_PORT" "$console_port" "$((console_port + 1))"; do
    listeners=$(ss -H -ltn "sport = :$port")
    [[ ! $listeners ]] || fail "TCP port $port is already in use; nothing was stopped."
done

umask 077
root=$(mktemp -d "${TMPDIR:-/tmp}/bkpr-local-emulator.XXXXXXXX")
adb_pid= emulator_pid= command_pid=
cleanup() {
    status=$?
    trap - EXIT INT TERM
    for pid in "$command_pid" "$emulator_pid" "$adb_pid"; do
        [[ ! $pid ]] || kill -TERM "$pid" 2>/dev/null || true
    done
    for pid in "$command_pid" "$emulator_pid" "$adb_pid"; do
        [[ ! $pid ]] || wait "$pid" 2>/dev/null || true
    done
    if (( status != 0 && status != 130 && status != 143 )); then
        for log in "$root/adb.log" "$root/emulator.log"; do
            [[ ! -s $log ]] || tail -n 60 -- "$log" >&2
        done
    fi
    rm -rf -- "$root"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Preserve only the display authorization needed for the visible Qt window.
export XAUTHORITY="${XAUTHORITY:-$HOME/.Xauthority}" QT_QPA_PLATFORM=xcb
unset ADBHOST ADB_SERVER_SOCKET ADB_VENDOR_KEYS ADB_EMU_REMOTE_SOCKET ANDROID_ADB_SERVER_ADDRESS
unset ANDROID_EMULATOR_HOME ANDROID_SDK_HOME ANDROID_PREFS_ROOT
# The launched emulator registers itself; do not scan physical or virtual devices.
export ADB_USB=0 ADB_MDNS=0 ADB_EMU=0
export HOME="$root/home" ANDROID_USER_HOME="$root/home" ANDROID_AVD_HOME="$root/avd"
export XDG_CONFIG_HOME="$root/config" XDG_CACHE_HOME="$root/cache" XDG_DATA_HOME="$root/data"
export XDG_STATE_HOME="$root/state" XDG_RUNTIME_DIR="$root/runtime"
mkdir -p "$HOME" "$ANDROID_AVD_HOME/$avd.avd" "$XDG_RUNTIME_DIR"
cat > "$ANDROID_AVD_HOME/$avd.ini" <<EOF
avd.ini.encoding=UTF-8
path=$ANDROID_AVD_HOME/$avd.avd
target=android-35
EOF
cat > "$ANDROID_AVD_HOME/$avd.avd/config.ini" <<EOF
AvdId=$avd
avd.ini.displayname=Bkpr Android Lab
abi.type=x86_64
hw.cpu.arch=x86_64
hw.keyboard=$keyboard
hw.mainKeys=no
hw.lcd.width=1080
hw.lcd.height=2160
hw.lcd.density=420
image.sysdir.1=$image/
tag.id=default
tag.display=Default Android System Image
EOF

# Keep the server as an owned child; never ask an existing server to shut down.
"$adb" -L "tcp:$ANDROID_ADB_SERVER_PORT" --one-device "$ANDROID_SERIAL" server nodaemon \
    > "$root/adb.log" 2>&1 &
adb_pid=$!
for ((i=0; i<50; i++)); do
    kill -0 "$adb_pid" 2>/dev/null || fail 'The private ADB server exited.'
    listener=$(ss -H -ltnp "sport = :$ANDROID_ADB_SERVER_PORT")
    [[ $listener == *"127.0.0.1:$ANDROID_ADB_SERVER_PORT "* && $listener == *"pid=$adb_pid,"* ]] && break
    sleep 0.1
done
[[ $listener == *"127.0.0.1:$ANDROID_ADB_SERVER_PORT "* && $listener == *"pid=$adb_pid,"* ]] \
    || fail 'The private ADB server did not bind its loopback port.'

# Nixpkgs' wrapper prepends pinned paths but would retain incompatible host libraries.
env -u LD_LIBRARY_PATH -u LD_PRELOAD -u LD_AUDIT \
    "$emulator" -avd "$avd" -port "$console_port" -accel on -gpu swiftshader \
    -noaudio -no-boot-anim -no-snapshot -cores 2 -memory 2048 > "$root/emulator.log" 2>&1 &
emulator_pid=$!
device() { "$adb" -P "$ANDROID_ADB_SERVER_PORT" -s "$ANDROID_SERIAL" "$@"; }
echo 'Booting the private Android emulator…' >&2
ready=
for ((i=0; i<180; i++)); do
    kill -0 "$emulator_pid" 2>/dev/null || fail 'The emulator exited before boot.'
    kill -0 "$adb_pid" 2>/dev/null || fail 'The private ADB server exited during boot.'
    if [[ $(timeout 3 "$adb" -P "$ANDROID_ADB_SERVER_PORT" -s "$ANDROID_SERIAL" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r') == 1 ]]; then
        ready=1
        break
    fi
    sleep 1
done
[[ $ready ]] || fail 'Timed out waiting for Android to boot.'
[[ $(device emu avd name | tr -d '\r' | head -n 1) == "$avd" ]] || fail 'The selected emulator is not the private AVD.'
# shellcheck source=gui/android/smoke/avd-keyboard.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/avd-keyboard.sh"
configure_avd_keyboard "$keyboard" "$adb" "$ANDROID_ADB_SERVER_PORT" "$ANDROID_SERIAL" "$avd"
device shell input keyevent KEYCODE_WAKEUP
device shell wm dismiss-keyguard
if [[ $preview ]]; then device install "$preview"; fi
app=dev.bkpr.preview
if [[ $foreground ]]; then
    device install "$foreground"
    app=dev.bkpr.foreground
fi
launch=$(device shell am start -W -n "$app/dev.bkpr.android.BkprActivity")
printf '%s\n' "$launch"
[[ $launch == *'Status: ok'* ]] || fail "Could not launch $app."
echo "Private ADB: adb -P $ANDROID_ADB_SERVER_PORT -s $ANDROID_SERIAL (keep this launcher running)." >&2
echo 'Close the emulator window or press Ctrl+C here to shut down and discard the private device.' >&2

if (( $# )); then
    # Keep terminal stdin available to a synchronous prompt in the callback.
    exec 3<&0
    (exec "$@") <&3 3<&- &
    command_pid=$!
    exec 3<&-
    if wait -n -p finished "$command_pid" "$emulator_pid"; then
        if [[ $finished == "$emulator_pid" ]]; then exit 0; fi
        command_pid=
    else
        exit "$?"
    fi
fi
wait "$emulator_pid"
emulator_pid=
