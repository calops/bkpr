#!/usr/bin/env bash
# Usage: build.sh x86_64|arm64-v8a debug|release
# Run inside nix develop --impure --offline .#mobile-widget-host, after prepare.sh.
set -euo pipefail
source "$(dirname -- "$0")/common.sh"
host_build "$@"

umask 077
mkdir -p -- "$parent"
# Keep the lock file: removing it could let two writers lock different inodes.
exec 9>> "$parent/.$abi.writer.lock"
if ! flock -n 9; then
    printf 'Cannot acquire the Android widget host build lock for %s\n' "$abi" >&2
    exit 1
fi

ndk_version=$(sed -n 's/.*"revision": "\([0-9.]*\)".*/\1/p' nix/mobile-ndk.json)
ndk=${BKPR_ANDROID_NDK:-${ANDROID_HOME:-${ANDROID_SDK_ROOT:?Use the pinned Android SDK}}/ndk/$ndk_version}
ndk_bin="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
compiler="$ndk_bin/${triple}26-clang"
if ! grep -Fxq "Pkg.Revision = $ndk_version" "$ndk/source.properties" || [[ ! -x $compiler ]]; then
    printf 'Expected Android NDK %s with %s\n' "$ndk_version" "${compiler##*/}" >&2
    exit 2
fi
if [[ $(rustc --version) != 'rustc 1.99.1 '* ]]; then
    printf 'The widget host needs rustc 1.99.1 from .#mobile-widget-host\n' >&2
    exit 2
fi
jobs=${BKPR_BUILD_JOBS:-4}
[[ $jobs =~ ^[1-8]$ ]] || { printf 'BKPR_BUILD_JOBS must be 1–8\n' >&2; exit 2; }

stage=$(mktemp -d "$parent/.build-$abi-$profile.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
src=$(source_hash)
printf 'host-inputs-sha256 %s\ntarget %s\nprofile %s\ncommit %s\ntree %s\n' "$src" "$triple" "$profile" \
    "$(git rev-parse HEAD)" "$(git rev-parse 'HEAD^{tree}')" > "$stage/SOURCE"

export CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="$root/target/widget-host-cross/$abi"
export ANDROID_NDK_HOME="$ndk" ANDROID_NDK_ROOT="$ndk" ANDROID_NDK="$ndk"
cargo_home=$(cd -- "${CARGO_HOME:-$HOME/.cargo}" && pwd -P)
export CARGO_ENCODED_RUSTFLAGS=
for remap in "$cargo_home=/cargo" "$root=/bkpr" "$CARGO_TARGET_DIR=/bkpr/target/widget-host"; do
    CARGO_ENCODED_RUSTFLAGS+=${CARGO_ENCODED_RUSTFLAGS:+$'\x1f'}--remap-path-prefix=$remap
done
suffix=${triple//-/_}
export "CARGO_TARGET_${suffix^^}_LINKER=$compiler" "CC_$suffix=$compiler" \
    "CXX_$suffix=$compiler++" "AR_$suffix=$ndk_bin/llvm-ar"

flags=()
if [[ $profile == release ]]; then flags=(--release); fi
# A separate crate type at the Android entrypoint leaves the Linux host and GPU build unchanged.
# A compiler cache daemon must not inherit the writer lock.
cargo rustc --manifest-path "$host/Cargo.toml" --offline --locked "${flags[@]}" --lib \
    --target "$triple" --jobs "$jobs" --crate-type cdylib -- \
    -C "link-arg=-Wl,-soname,$library" -C link-arg=-Wl,-z,max-page-size=16384 9>&-
so="$stage/$library"
"$ndk_bin/llvm-strip" --strip-debug -o "$so" "$CARGO_TARGET_DIR/$triple/$profile/$library"

elf=$("$ndk_bin/llvm-readelf" -h -l -d -n --wide "$so")
awk -v machine="$machine" -v so="[$library]" '
    $1 == "Machine:" { sub(/^[[:space:]]*Machine:[[:space:]]*/, ""); arch = ($0 == machine) }
    $1 == "Type:" { shared = ($2 == "DYN") }
    $1 == "LOAD" { loads++; if ($NF != "0x4000") invalid = 1 }
    $2 == "(SONAME)" { soname = ($NF == so) }
    $2 == "(RPATH)" || $2 == "(RUNPATH)" { invalid = 1 }
    $2 == "(NEEDED)" && $NF !~ /^\[lib(android|c|dl|log|m)\.so\]$/ { invalid = 1 }
    /NT_ANDROID_TYPE_IDENT/ { getline; sdk = ($3 == "1a" && $4 $5 $6 == "000000") }
    END { exit !(arch && shared && loads && soname && sdk && !invalid) }
' <<< "$elf" || { printf 'Invalid Android ELF metadata:\n%s\n' "$elf" >&2; exit 1; }
"$ndk_bin/llvm-nm" --dynamic --defined-only --format=posix "$so" \
    | awk '/^Java_/ { print $1 }' | sort \
    | cmp - <(printf '%s\n' Java_dev_bkpr_android_WidgetNative_{leave,serve})
if grep -aFq -e "$root/" -e "$cargo_home/" -e '/nix/store/' "$so"; then
    printf 'Build-machine paths in %s\n' "$library" >&2
    exit 1
fi

python3 -B licenses/collect.py --output-name widgets-android --target "$triple" \
    --manifest "$host/Cargo.toml" --root "rust=$(rustc --print sysroot)/share/doc/rust" \
    --root "ndk=$ndk" "$stage/licenses" 9>&-
python3 -B licenses/check.py --output-name widgets-android --target "$triple" \
    --notices licenses --binary "$library" "$stage"
[[ $(source_hash) == "$src" ]] || { printf 'Host inputs changed during the build\n' >&2; exit 1; }
artifact_hashes "$stage" > "$stage/SHA256SUMS"
if [[ -e $out ]]; then
    mv -T -- "$out" "$stage.previous"
    mv -T -- "$stage" "$out" || { mv -T -- "$stage.previous" "$out"; exit 1; }
    rm -rf -- "$stage.previous"
else
    mv -T -- "$stage" "$out"
fi
printf '%s\n' "$out"
