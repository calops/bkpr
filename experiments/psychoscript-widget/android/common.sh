# Sourced by the host build and its artifact check.
export LC_ALL=C
host=experiments/psychoscript-widget
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd -P)
cd -- "$root"

# Set what to build for ABI and PROFILE.
host_build() {
    abi=${1:-} profile=${2:-}
    case "$abi" in
        x86_64) triple=x86_64-linux-android; machine='Advanced Micro Devices X86-64' ;;
        arm64-v8a) triple=aarch64-linux-android; machine=AArch64 ;;
        *) printf 'Expected x86_64 or arm64-v8a, got %s\n' "$abi" >&2; exit 2 ;;
    esac
    case "$profile" in
        debug|release) ;;
        *) printf 'Expected debug or release, got %s\n' "$profile" >&2; exit 2 ;;
    esac
    parent="$root/target/widget-host-android"
    out="$parent/$abi-$profile"
    library=libbkpr_widget_host.so
}

source_hash() {
    find -L "$host/src" "$host/android" "$host/Cargo.toml" "$host/Cargo.lock" "$host/build.rs" \
        flake.nix flake.lock nix/mobile-android.nix nix/mobile-ndk.json LICENSE \
        licenses/{about.toml,check.py,collect.py,components.toml,crates.toml,table.py,texts} \
        -type f -print0 | sort -z | xargs -0 sha256sum --zero | sha256sum | cut -d ' ' -f1
}

artifact_hashes() (
    cd -- "$1" || return
    find . -type f ! -path './SHA256SUMS' -print0 | sort -z | xargs -0 sha256sum
)
