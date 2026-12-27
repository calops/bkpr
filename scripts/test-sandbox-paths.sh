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
has "$out" "PATH=$envdir/private/bin:$envdir/bin:$envdir/private/tools" "a private sandbox ignores the caller's PATH"
has "$out" "SHELL=$envdir/private/tools/bash" "a private sandbox has its own shell"
has "$out" TERM=xterm "a private sandbox keeps the terminal type"
has "$out" "args=a b c" "a private sandbox forwards arguments"
lacks "$out" '^SECRET_TOKEN=\|^BKPR_SOCKET=' "a private sandbox drops other variables"

# A harness that only the caller's PATH has must never run, even through a shell
# whose startup files would add it back.
mkdir "$root/host"
printf '#!%s\n: > %s/host-ran\n' "$bash_bin" "$root" > "$root/host/claude"
chmod +x "$root/host/claude"
printf '#!%s\nclaude; "$SHELL" -c claude; "$SHELL" -ic claude; "$SHELL" -lc claude; true\n' "$bash_bin" > "$envdir/bin/bkpr"
for file in .bashrc .bash_profile .profile; do
    printf 'export PATH="%s:$PATH"\n' "$root/host" > "$envdir/private/home/$file"
done
mv "$envdir/private/tools" "$root/first-tools"
PATH="$root/host:$PATH" run_env >/dev/null 2>&1
PATH="$root/host:$PATH" run_env >/dev/null 2>&1
if [[ ! -e $root/host-ran ]]; then ok "a missing fake never falls back to the caller's command"; else fail "a missing fake never falls back to the caller's command"; fi
printf '#!%s\n: > %s/fake-ran\n' "$bash_bin" "$root" > "$envdir/private/bin/claude"
chmod +x "$envdir/private/bin/claude"
PATH="$root/host:$PATH" run_env >/dev/null 2>&1
if [[ -e $root/fake-ran && ! -e $root/host-ran ]]; then ok "a staged fake runs instead"; else fail "a staged fake runs instead"; fi

if command -v just >/dev/null 2>&1; then
    mkdir "$root/pair"
    install_pair() { just --justfile "$repo/justfile" sandbox-install "$envdir" debug "$root/pair"; }
    expect_status 2 "an incomplete pair is refused" install_pair
    if [[ -x $envdir/bin/bkpr ]]; then ok "a refused pair keeps the installed one"; else fail "a refused pair keeps the installed one"; fi
    for file in bkpr bkprd; do printf 'new\n' > "$root/pair/$file"; chmod +x "$root/pair/$file"; done
    expect_status 0 "a complete pair is installed" install_pair
    check_eq "new new" "$(cat "$envdir/bin/bkpr" "$envdir/bin/bkprd" | paste -sd' ')" "the installed pair is the given one"

    # Widget programs come and go with the source, also when bkpr itself didn't change.
    printf 'widget\n' > "$root/pair/bkpr-widget-host"; chmod +x "$root/pair/bkpr-widget-host"
    install_pair >/dev/null 2>&1
    if [[ -x $envdir/bin/bkpr-widget-host ]]; then ok "an added widget program is installed"; else fail "an added widget program is installed"; fi
    rm "$root/pair/bkpr-widget-host"
    install_pair >/dev/null 2>&1
    if [[ -x $envdir/bin/bkpr && ! -e $envdir/bin/bkpr-widget-host ]]; then ok "a dropped widget program is removed"; else fail "a dropped widget program is removed"; fi

    # A reader never sees a missing or mixed pair while pairs are swapped.
    pair_dir() { (cd "$envdir/bin" && pwd -P); }
    set_pair() { for file in bkpr bkprd; do printf '%s\n' "$1" > "$root/pair/$file"; done; }
    ( until [[ -e $root/swapped ]]; do
        if now=$(pair_dir) && cmp -s "$now/bkpr" "$now/bkprd"; then continue; fi
        : > "$root/torn"; break
    done ) & reader=$!
    for version in one two three four; do
        set_pair "$version"
        install_pair >/dev/null 2>&1 || fail "swapping in pair $version"
    done
    : > "$root/swapped"; wait "$reader"
    if [[ ! -e $root/torn ]]; then ok "the selected pair stays complete during swaps"; else fail "the selected pair stays complete during swaps"; fi

    # The running pair survives later installs, then goes once unused.
    cp "$(type -P sleep)" "$root/pair/bkpr"; cp "$bash_bin" "$root/pair/bkprd"
    install_pair >/dev/null 2>&1
    live=$(pair_dir)
    mkfifo "$root/hold"
    "$live/bkprd" -c 'read -r _ < "$1"; :' _ "$root/hold" & holder=$!
    for version in five six; do set_pair "$version"; install_pair >/dev/null 2>&1; done
    if [[ -x $live/bkprd ]]; then ok "a running pair is kept"; else fail "a running pair is kept"; fi
    echo > "$root/hold"; wait "$holder"
    if [[ -d /proc/self ]]; then
        for version in seven eight; do set_pair "$version"; install_pair >/dev/null 2>&1; done
        if [[ ! -e $live ]]; then ok "an unused pair is removed"; else fail "an unused pair is removed"; fi
    fi

    # An interrupted copy leaves the selected pair alone.
    before=$(pair_dir)
    mkdir "$envdir/pairs/.staged.killed"; printf 'half' > "$envdir/pairs/.staged.killed/bkpr"
    check_eq "$before" "$(pair_dir)" "an interrupted copy keeps the selected pair"
    set_pair nine; install_pair >/dev/null 2>&1
    if [[ ! -e $envdir/pairs/.staged.killed ]]; then ok "an interrupted copy is cleaned up"; else fail "an interrupted copy is cleaned up"; fi
fi

lock="$repo/scripts/sandbox-lock.sh"
: > "$root/order"
bash "$lock" "$envdir" bash -c 'echo in >> "$1"; sleep 0.5; echo out >> "$1"' _ "$root/order" & first=$!
until [[ -s $root/order ]]; do sleep 0.02; done
bash "$lock" "$envdir" bash -c 'echo in >> "$1"; echo out >> "$1"' _ "$root/order" 2>/dev/null
wait "$first"
check_eq "in out in out" "$(paste -sd' ' "$root/order")" "competing setups run one at a time"
expect_status 3 "the lock keeps the command's status" bash "$lock" "$envdir" bash -c 'exit 3'

# Many waiters behind a killed holder: its running child keeps the lock, then
# exactly one waiter at a time gets in.
section='mkdir "$1/busy" 2>/dev/null || : > "$1/overlap"; echo x >> "$1/entered"; sleep 0.05; rmdir "$1/busy"'
bash "$lock" "$envdir" bash -c 'echo $$ > "$1"; exec sleep 60' _ "$root/child" & holder=$!
until [[ -s $root/child ]]; do sleep 0.02; done
waiters=()
for _ in 1 2 3 4 5 6 7 8; do bash "$lock" "$envdir" bash -c "$section" _ "$root" 2>/dev/null & waiters+=($!); done
sleep 0.3
kill -9 "$holder"; wait "$holder" 2>/dev/null || true
sleep 0.3
if [[ ! -e $root/entered ]]; then ok "a killed wrapper's running setup keeps the lock"; else fail "a killed wrapper's running setup keeps the lock"; fi
kill -9 "$(<"$root/child")"
wait "${waiters[@]}"
check_eq 8 "$(grep -c x "$root/entered")" "every waiter gets in after the holder dies"
if [[ ! -e $root/overlap ]]; then ok "waiters never overlap after a holder's death"; else fail "waiters never overlap after a holder's death"; fi

# What bkpr leaves running must not hold the lock.
mkdir -p "$root/leak/bin"
printf '#!%s\nsleep 60 >/dev/null 2>&1 &\necho $! > %s/daemon\n' "$bash_bin" "$root" > "$root/leak/bin/bkpr"
chmod +x "$root/leak/bin/bkpr"
bash "$lock" "$root/leak" bash "$repo/scripts/sandbox-exec.sh" "$root/leak" daemon restart
expect_status 0 "a background daemon doesn't keep the lock" flock -n "$root/leak/.setup.lock" true
if kill "$(<"$root/daemon")" 2>/dev/null; then ok "the background daemon was still running"; else fail "the background daemon was still running"; fi

cleanrt="$root/clean"
mkdir -p "$cleanrt/b-.abcdef1/bin" "$cleanrt/b-ok/bin" "$cleanrt/b-bad.name/bin"
mkdir -p "$cleanrt/b-pair/pairs/Ab1" "$cleanrt/b-away" "$root/elsewhere"
touch "$cleanrt/b-pair/pairs/Ab1/bkpr" "$root/elsewhere/bkpr"
ln -s pairs/Ab1 "$cleanrt/b-pair/bin"; ln -s "$root/elsewhere" "$cleanrt/b-away/bin"
touch "$cleanrt/b-.abcdef1/bin/bkpr" "$cleanrt/b-ok/bin/bkpr" "$cleanrt/b-bad.name/bin/bkpr"
XDG_RUNTIME_DIR=$cleanrt bash "$repo/scripts/clean-sandboxes.sh" >/dev/null
if [[ ! -e $cleanrt/b-.abcdef1 ]]; then ok "sandbox-clean recognizes a shortened directory"; else fail "sandbox-clean recognizes a shortened directory"; fi
if [[ ! -e $cleanrt/b-ok ]]; then ok "sandbox-clean still recognizes a literal directory"; else fail "sandbox-clean still recognizes a literal directory"; fi
if [[ ! -e $cleanrt/b-pair ]]; then ok "sandbox-clean recognizes a selected pair"; else fail "sandbox-clean recognizes a selected pair"; fi
if [[ -e $cleanrt/b-away ]]; then ok "sandbox-clean skips a bin link leading elsewhere"; else fail "sandbox-clean skips a bin link leading elsewhere"; fi
if [[ -e $cleanrt/b-bad.name ]]; then ok "sandbox-clean skips an unknown directory"; else fail "sandbox-clean skips an unknown directory"; fi

if (( failed )); then
    printf 'sandbox path tests failed\n' >&2
    exit 1
fi
printf 'sandbox path tests passed\n'
