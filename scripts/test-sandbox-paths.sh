#!/usr/bin/env bash
# Exercise sandbox paths, environment, installation and bulk cleanup without daemons.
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

envdir="$root/env"
mkdir -p "$envdir/bin"
printf '#!%s\nenv; printf "args=%%s\\n" "$*"\n' "$bash_bin" > "$envdir/bin/bkpr"
chmod +x "$envdir/bin/bkpr"
run_env() { HOME=/user-home SECRET_TOKEN=x BKPR_SOCKET=/live TERM=xterm bash "$repo/scripts/sandbox-exec.sh" "$envdir" a 'b c'; }
has() { if grep -qxF -- "$2" <<< "$1"; then ok "$3"; else fail "$3"; fi; }
lacks() { if grep -q -- "$2" <<< "$1"; then fail "$3"; else ok "$3"; fi; }
out=$(run_env)
has "$out" HOME=/user-home "a normal sandbox keeps HOME"
has "$out" "XDG_STATE_HOME=$envdir/state-home" "a normal sandbox has its own state"
lacks "$out" '^BKPR_SOCKET=' "a sandbox never inherits the live socket"
mkdir "$envdir/private"
out=$(run_env)
has "$out" "HOME=$envdir/private/home" "a private sandbox has its own HOME"
has "$out" "XDG_CONFIG_HOME=$envdir/private/config" "a private sandbox has its own config"
has "$out" "PATH=$envdir/private/bin:$envdir/bin:$PATH" "a private sandbox finds its own commands first"
has "$out" TERM=xterm "a private sandbox keeps the terminal type"
has "$out" "args=a b c" "a private sandbox forwards arguments"
lacks "$out" '^SECRET_TOKEN=\|^BKPR_SOCKET=' "a private sandbox drops other variables"

if command -v just >/dev/null 2>&1; then
    mkdir "$root/pair"
    install_pair() { just --justfile "$repo/justfile" sandbox-install "$envdir" debug "$root/pair"; }
    expect_status 2 "an incomplete pair is refused" install_pair
    if [[ -x $envdir/bin/bkpr ]]; then ok "a refused pair keeps the installed one"; else fail "a refused pair keeps the installed one"; fi
    for file in bkpr bkprd; do printf 'new\n' > "$root/pair/$file"; chmod +x "$root/pair/$file"; done
    expect_status 0 "a complete pair is installed" install_pair
    check_eq "new new" "$(cat "$envdir/bin/bkpr" "$envdir/bin/bkprd" | paste -sd' ')" "the installed pair is the given one"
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
