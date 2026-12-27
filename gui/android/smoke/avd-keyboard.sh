# Sourced by local-emulator.sh once its private API 35 x86_64 AVD has booted.
configure_avd_keyboard() (
    set -euo pipefail
    local mode=$1 adb=$2 port=$3 serial=$4 avd=$5 config
    device() { timeout 12 "$adb" -H 127.0.0.1 -P "$port" -s "$serial" "$@"; }
    [[ $(device emu avd name | tr -d '\r') == "$avd"$'\nOK' ]]
    [[ $(device shell getprop ro.kernel.qemu) == 1 || $(device shell getprop ro.boot.qemu) == 1 ]]
    [[ $(device shell getprop ro.build.version.sdk) == 35 && $(device shell id -u) == 2000 ]]
    config=$(device shell am get-config)
    if [[ $mode == no && $config == *-qwerty-* ]]; then
        # hw.keyboard=no disables qwerty2, but QEMU's x86 PS/2 keyboard still registers with Android.
        restore_adbd() {
            device unroot && device wait-for-device && [[ $(device shell id -u) == 2000 ]]
        }
        trap 'restore_adbd || exit 1' EXIT
        device root
        device wait-for-device
        [[ $(device shell id -u) == 0 ]]
        device shell 'echo serio0 > /sys/bus/serio/drivers/atkbd/unbind'
        restore_adbd
        trap - EXIT
    fi
    for ((i = 0; i < 50; i++)); do
        config=$(device shell am get-config)
        case "$mode:$config" in
            yes:*-keysexposed-qwerty-*|no:*-nokeys-*) return 0 ;;
        esac
        sleep 0.1
    done
    printf 'Unexpected Android keyboard configuration for hw.keyboard=%s: %s\n' "$mode" "$config" >&2
    return 1
)
