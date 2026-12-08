#!/usr/bin/env bash
set -euo pipefail

fail() { echo "stream-emulator: $*" >&2; exit 1; }

(( $# )) || fail 'Usage: stream-emulator.sh PREVIEW_APK [FOREGROUND_APK] [-- COMMAND [ARG...]], or --test-lab FOREGROUND_APK BKPR_BIN_DIR'
[[ ${BKPR_ANDROID_EMULATOR_SDK:-} && ${BKPR_ANDROID_NOVNC_WEB_ROOT:-} ]] \
    || fail 'Enter .#mobile-android-stream after explicitly accepting the Android SDK license.'
[[ -f $BKPR_ANDROID_NOVNC_WEB_ROOT/vnc.html ]] || fail 'The noVNC web assets are incomplete.'
for tool in Xvnc vncpasswd xauth xdpyinfo xdotool xrandr cvt websockify ss; do
    command -v "$tool" >/dev/null || fail "$tool is missing from the emulator shell."
done
launcher="$(dirname -- "${BASH_SOURCE[0]}")/local-emulator.sh"
lab=
if [[ $1 == --test-lab ]]; then
    (( $# == 3 )) || fail 'Usage: stream-emulator.sh --test-lab FOREGROUND_APK BKPR_BIN_DIR'
    [[ -r ${BKPR_ANDROID_NTFY_APK:-} && -r ${BKPR_ANDROID_NTFY_SERVER:-} ]] \
        || fail 'Enter .#mobile-android-lab to run the test lab.'
    [[ -f $2 && -x $3/bkpr && -x $3/bkprd ]] || fail 'Expected a foreground APK and matching bkpr/bkprd binaries.'
    lab=1
    foreground=$(realpath -- "$2")
    pair=$(realpath -- "$3")
fi

umask 077
root=$(mktemp -d /tmp/bk.XXXXXXXX)
stream_dir=${BKPR_STREAM_DIR:-$root/share}
created_dir= claimed_dir= xvnc_pid= proxy_pid= launcher_pid=
cleanup() {
    status=$?
    trap - EXIT
    trap '' HUP INT TERM
    for pid in "$proxy_pid" "$launcher_pid"; do
        [[ ! $pid ]] || kill -TERM "$pid" 2>/dev/null || true
    done
    [[ ! $launcher_pid ]] || wait "$launcher_pid" 2>/dev/null || true
    [[ ! $xvnc_pid ]] || kill -TERM "$xvnc_pid" 2>/dev/null || true
    for pid in "$xvnc_pid" "$proxy_pid"; do
        [[ ! $pid ]] || wait "$pid" 2>/dev/null || true
    done
    if [[ $claimed_dir ]]; then
        rm -f -- "$stream_dir/url" "$stream_dir/password" "$stream_dir/.active/url" \
            "$stream_dir/.active/attention.sock" || true
        rmdir -- "$stream_dir/.active" || true
    fi
    if [[ $created_dir ]]; then
        rmdir -- "$stream_dir" 2>/dev/null || true
    fi
    if (( status != 0 && status != 129 && status != 130 && status != 143 )); then
        for log in "$root/xvnc.log" "$root/websockify.log"; do
            [[ ! -s $log ]] || tail -n 40 -- "$log" >&2
        done
    fi
    rm -rf -- "$root"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ $lab && ! ${BKPR_STREAM_DIR:-} ]]; then
    stream_dir=$(mktemp -d /tmp/bkpr-mobile-lab.XXXXXXXX)
    created_dir=1
fi

while [[ $stream_dir != / && $stream_dir == */ ]]; do stream_dir=${stream_dir%/}; done
if mkdir -m 700 -- "$stream_dir" 2>/dev/null; then
    created_dir=1
fi
[[ -d $stream_dir && ! -L $stream_dir && $(stat -c '%u:%a' -- "$stream_dir") == "$EUID:700" ]] \
    || fail 'BKPR_STREAM_DIR must be a new or empty directory owned by you with mode 0700.'
stream_dir=$(realpath -- "$stream_dir")
shopt -s dotglob nullglob
entries=("$stream_dir"/*)
shopt -u dotglob nullglob
(( ${#entries[@]} == 0 )) && mkdir -- "$stream_dir/.active" \
    || fail 'BKPR_STREAM_DIR is not empty or is already in use.'
claimed_dir=1

# Xorg loads server cookies without matching the display number. Add the actual
# display to the separate client authority only after -displayfd reports it.
cookie=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
touch "$root/server.auth" "$root/client.auth"
printf 'add :0 MIT-MAGIC-COOKIE-1 %s\n' "$cookie" | xauth -q -f "$root/server.auth"
password=$(head -c 6 /dev/urandom | base64 -w0 | tr '+/' '_-')
printf '%s\n' "$password" | vncpasswd -f > "$root/vnc.auth"

# Leave room for the 1080x2160 private AVD and its Qt toolbar without a WM.
Xvnc -displayfd 3 -auth "$root/server.auth" -nolisten tcp -noreset \
    -geometry 1180x2240 -depth 24 -dpi 96 -desktop 'Bkpr Android emulator' \
    -rfbport -1 -rfbunixpath "$root/rfb.sock" -rfbunixmode 0600 \
    -SecurityTypes VncAuth -PasswordFile "$root/vnc.auth" -AllowOverride= \
    -noclipboard -AcceptCutText=0 -SendCutText=0 -AcceptSetDesktopSize=0 \
    3> "$root/display" > "$root/xvnc.log" 2>&1 &
xvnc_pid=$!
for ((i=0; i<100; i++)); do
    [[ -s $root/display && -S $root/rfb.sock ]] && break
    kill -0 "$xvnc_pid" 2>/dev/null || fail 'The private Xvnc server exited.'
    sleep 0.1
done
[[ -S $root/rfb.sock ]] && read -r display < "$root/display" && [[ $display =~ ^[0-9]+$ ]] \
    || fail 'The private Xvnc server did not become ready.'
export DISPLAY=":$display" XAUTHORITY="$root/client.auth"
printf 'add %s MIT-MAGIC-COOKIE-1 %s\n' "$DISPLAY" "$cookie" | xauth -q -f "$XAUTHORITY"
unset cookie WAYLAND_DISPLAY WAYLAND_SOCKET SESSION_MANAGER
unset QT_AUTO_SCREEN_SCALE_FACTOR QT_SCREEN_SCALE_FACTORS
export QT_SCALE_FACTOR=1 DBUS_SESSION_BUS_ADDRESS="unix:path=$root/no-session-bus"
xdpyinfo >/dev/null || fail 'Could not open the authorized private display.'

# Ask the kernel for an unused port, then publish only our own loopback listener.
websockify --web "$BKPR_ANDROID_NOVNC_WEB_ROOT" --file-only --cert "$root/no-cert" \
    --unix-target "$root/rfb.sock" 127.0.0.1:0 > "$root/websockify.log" 2>&1 &
proxy_pid=$!
endpoint=
for ((i=0; i<100; i++)); do
    while read -r _ _ _ address _ process; do
        if [[ $address == 127.0.0.1:* && $process == *"pid=$proxy_pid,"* ]]; then
            endpoint=$address
            break
        fi
    done < <(ss -H -ltnp 'src 127.0.0.1')
    [[ $endpoint ]] && break
    kill -0 "$proxy_pid" 2>/dev/null || fail 'The private websockify server exited.'
    sleep 0.1
done
[[ $endpoint ]] || fail 'The private websockify listener did not become ready.'

printf '%s\n' "$password" > "$stream_dir/password"
unset password
printf '%s\n' "http://$endpoint/vnc.html?autoconnect=1&resize=scale" > "$stream_dir/.active/url"
mv -T -- "$stream_dir/.active/url" "$stream_dir/url"
printf 'Private noVNC URL and password files: %s/{url,password}\n' "$stream_dir" >&2

# Preserve terminal stdin for the optional local-emulator callback.
exec 3<&0
if [[ $lab ]]; then
    mkdir -- "$root/device" "$root/host"
    # Keep the host root short enough for native session sockets. X11 connects over its filesystem socket.
    BKPR_ANDROID_LAB_ROOT="$root/host" TMPDIR="$root/device" unshare \
        --map-current-user --keep-caps --mount --propagation private \
        --net --pid --fork --kill-child=TERM --mount-proc -- bash -eu -c '
            ip link set lo up
            exec bash "$@"
        ' lab "$launcher" --foreground-only "$foreground" -- \
        python3 -B "$PWD/gui/transport-smoke/interactive_lab.py" run "$pair" "$stream_dir" <&3 3<&- &
else
    bash "$launcher" "$@" <&3 3<&- &
fi
launcher_pid=$!
exec 3<&-

# Stream the device itself, not the host desktop or emulator tool windows.
# The guest resolution is not the size of its host window.
device_window=$(timeout 45 xdotool search --sync --onlyvisible --name '^Android Emulator - ') \
    || fail 'The emulator window did not appear on the private display.'
read -r width height < <(xdotool getwindowgeometry --shell "$device_window" |
    awk -F= '/^WIDTH=/ {w=$2} /^HEIGHT=/ {print w, $2}')
read -ra modeline <<< "$(cvt "$(( (width + 7) / 8 * 8 ))" "$height" | tail -n 1)"
xdotool windowmove "$device_window" 0 0
xrandr --newmode BkprGuest "${modeline[2]}" "$width" "${modeline[@]:4}"
xrandr --addmode VNC-0 BkprGuest
xrandr --output VNC-0 --mode BkprGuest

status=0
wait -n -p finished "$launcher_pid" "$xvnc_pid" "$proxy_pid" || status=$?
if [[ ${finished:-} == "$launcher_pid" ]]; then
    launcher_pid=
    exit "$status"
fi
[[ ${finished:-} != "$xvnc_pid" ]] || xvnc_pid=
[[ ${finished:-} != "$proxy_pid" ]] || proxy_pid=
fail 'The private display stream exited.'
