#!/usr/bin/env bash
# Exercise sandbox path resolution and bulk-cleanup recognition without daemons.
# Run directly or through `just test-sandbox-paths`.
set -euo pipefail

export LC_ALL=C
repo=$(cd -- "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
tool="$repo/scripts/sandbox-dir.sh"
root=$(mktemp -d /tmp/sp.XXXXXX)
bash_bin=$(type -P bash)
mb=/tmp/sbp-mb-aé
mb_owned=0
cleanup() {
    rm -rf -- "$root"
    (( mb_owned )) && rm -rf -- "$mb"
}
trap cleanup EXIT
failed=0

ok() { printf 'ok %s\n' "$1"; }
fail() { printf 'FAIL %s\n' "$1" >&2; failed=1; }
check_eq() {
    local want=$1 got=$2 label=$3
    if [[ $got == "$want" ]]; then ok "$label"; else fail "$label (wanted '$want', got '$got')"; fi
}
check_hashed() {
    local dir=$1 label=$2
    if [[ ${dir##*/} =~ ^b-\.[0-9a-f]{7}$ ]]; then ok "$label"; else fail "$label (unexpected name '${dir##*/}')"; fi
}
expect_status() {
    local want=$1 label=$2
    shift 2
    local rc=0 out
    out=$("$@" 2>&1) || rc=$?
    check_eq "$want" "$rc" "$label"
}

# Discover the physical runtime root and the longest literal name it still fits.
probe=$(XDG_RUNTIME_DIR=$root "$tool" x 2>/dev/null)
runtime=${probe%/b-x}
max_literal=$(( 22 - ${#runtime} ))
hashed_fits=$(( ${#runtime} + 11 + 78 < 104 ))
[[ $max_literal -le 16 ]] || max_literal=16

if (( max_literal >= 1 )); then
    printf -v literal '%*s' "$max_literal" ''
    literal=${literal// /n}
    check_eq "$runtime/b-$literal" "$(XDG_RUNTIME_DIR=$runtime "$tool" "$literal" 2>/dev/null)" \
        "a $max_literal-character name keeps its own directory"
    check_eq "$(XDG_RUNTIME_DIR=$runtime "$tool" "$literal" 2>/dev/null)" \
        "$(XDG_RUNTIME_DIR=$runtime/ "$tool" "$literal" 2>/dev/null)" \
        "a trailing slash resolves to the same directory"
fi

if (( hashed_fits && max_literal >= 1 && max_literal < 16 )); then
    long=${literal}n
    long=${long:0:16}
    dir=$(XDG_RUNTIME_DIR=$runtime "$tool" "$long" 2>/dev/null)
    check_hashed "$dir" "a name one character past the literal limit is shortened"
    check_eq "$(( ${#runtime} + 89 ))" "$(( ${#dir} + 78 ))" "the shortened path uses the full socket budget"
    dir=$(XDG_RUNTIME_DIR=$runtime "$tool" abcdefghijklmnop 2>/dev/null)
    check_hashed "$dir" "a 16-character name resolves and fits"
elif (( max_literal >= 16 )); then
    check_eq "$runtime/b-abcdefghijklmnop" \
        "$(XDG_RUNTIME_DIR=$runtime "$tool" abcdefghijklmnop 2>/dev/null)" \
        "a 16-character name keeps its own directory"
else
    expect_status 2 "an overlong path is still rejected" \
        env XDG_RUNTIME_DIR=$runtime "$tool" abcdefghijklmnop
fi

expect_status 2 "an unsafe name is rejected" env "$tool" 'bad!'
expect_status 2 "an empty name is rejected" env "$tool" ''
expect_status 2 "a name longer than 16 characters is rejected" env "$tool" abcdefghijklmnopq

if [[ ! -e $mb ]]; then
    mkdir -- "$mb"
    mb_owned=1
    expect_status 2 "a multibyte runtime root is measured in bytes" \
        env XDG_RUNTIME_DIR="$mb" "$tool" chat-polish
fi

shim="$root/shim"
mkdir "$shim"
ln -s "$bash_bin" "$shim/bash"
expect_status 2 "a missing SHA-256 tool is reported" \
    env PATH="$shim" XDG_RUNTIME_DIR=$runtime "$tool" chat-polish

shasum_bin=$(type -P shasum || true)
if [[ -n $shasum_bin && -x $shasum_bin ]] && (( hashed_fits )); then
    shim2="$root/shim2"
    mkdir "$shim2"
    ln -s "$bash_bin" "$shim2/bash"
    ln -s "$shasum_bin" "$shim2/shasum"
    check_eq "$(XDG_RUNTIME_DIR=$runtime "$tool" chat-polish 2>/dev/null)" \
        "$(PATH=$shim2 XDG_RUNTIME_DIR=$runtime "$tool" chat-polish 2>/dev/null)" \
        "the shasum fallback resolves the same directory"
fi

if command -v just >/dev/null 2>&1; then
    mkdir -p "$root/verify/b-.0123456" "$root/verify/b-chat-polish"
    printf 'other\n' > "$root/verify/b-.0123456/.sandbox-name"
    expect_status 2 "a foreign name marker is refused" \
        just --justfile "$repo/justfile" sandbox-verify chat-polish "$root/verify/b-.0123456"
    printf 'chat-polish\n' > "$root/verify/b-.0123456/.sandbox-name"
    expect_status 0 "a matching name marker is accepted" \
        just --justfile "$repo/justfile" sandbox-verify chat-polish "$root/verify/b-.0123456"
    rm -rf "$root/verify/b-.0123456"
    mkdir "$root/verify/b-.0123456"
    expect_status 2 "an unmarked shortened directory is refused" \
        just --justfile "$repo/justfile" sandbox-verify chat-polish "$root/verify/b-.0123456"
    expect_status 0 "an unmarked literal directory is accepted" \
        just --justfile "$repo/justfile" sandbox-verify chat-polish "$root/verify/b-chat-polish"
fi

cleanrt="$root/clean"
mkdir -p "$cleanrt/b-.abcdef1/bin" "$cleanrt/b-ok/bin" "$cleanrt/b-bad.name/bin"
touch "$cleanrt/b-.abcdef1/bin/bkpr" "$cleanrt/b-ok/bin/bkpr" "$cleanrt/b-bad.name/bin/bkpr"
XDG_RUNTIME_DIR=$cleanrt bash "$repo/scripts/clean-sandboxes.sh" >/dev/null
if [[ ! -e $cleanrt/b-.abcdef1 ]]; then ok "sandbox-clean recognizes a shortened directory"; else fail "sandbox-clean recognizes a shortened directory"; fi
if [[ ! -e $cleanrt/b-ok ]]; then ok "sandbox-clean still recognizes a literal directory"; else fail "sandbox-clean still recognizes a literal directory"; fi
if [[ -e $cleanrt/b-bad.name ]]; then ok "sandbox-clean skips an unknown directory"; else fail "sandbox-clean skips an unknown directory"; fi

if (( failed )); then
    printf 'sandbox path tests failed\n' >&2
    exit 1
fi
printf 'sandbox path tests passed\n'
