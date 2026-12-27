#!/usr/bin/env bash
# Run a sandbox's bkpr: sandbox-exec.sh DIR [BKPR ARGS...].
#
# Runtime and state always live in the sandbox. When DIR/private exists, HOME,
# config, cache and data live there too, and only the variables listed below
# are passed on, so logins, tokens and agent sockets stay out.
#
# A private sandbox doesn't search the caller's PATH either. Commands come from
# DIR/private/bin (yours, such as fake harnesses), the sandbox's own pair, then
# DIR/private/tools: a fixed list resolved once through the caller's PATH, when
# the sandbox is first run. Those tools are trusted as they are, so check where
# the links lead if that PATH has wrappers. The shell is bash without startup
# files, which could replace PATH. This is not a sandbox for credentials or
# execution: any tool can still use absolute paths and the network.
set -euo pipefail

# The daemon must not keep the setup lock, see sandbox-lock.sh.
exec 9>&-
dir=${1:?}
shift
# The immutable pair, so an upgrade can't change it under this process.
bin="$(cd "$dir/bin" && pwd -P)/bkpr"
unset BKPR_SOCKET
if [[ ! -d "$dir/private" ]]; then
    exec env XDG_RUNTIME_DIR="$dir" XDG_STATE_HOME="$dir/state-home" "$bin" "$@"
fi

private="$dir/private"
mkdir -p "$private/"{bin,home,config,cache,data}
if [[ ! -d "$private/tools" ]]; then
    staged=$(mktemp -d "$private/.tools.XXXXXX")
    for name in sh env cat ls cp mv rm mkdir rmdir ln touch chmod pwd echo printf true false test head tail wc \
        sort uniq cut tr tee date sleep id uname basename dirname readlink realpath mktemp stat seq \
        grep sed awk find xargs ps kill git less tput stty clear; do
        path=$(type -P "$name") || continue
        ln -s "$(readlink -f "$path")" "$staged/$name"
    done
    shell=$(readlink -f "$(type -P bash)")
    printf '#!%s\nexec %s --noprofile --norc "$@"\n' "$shell" "$shell" > "$staged/bash"
    chmod 500 "$staged/bash"
    # Another client may have won: both lists are equivalent, so a leftover
    # staging directory inside it is harmless.
    mv "$staged" "$private/tools"
fi

kept=()
for name in TERM COLORTERM TERMINFO TERMINFO_DIRS KITTY_WINDOW_ID LANG LC_ALL LC_CTYPE LOCALE_ARCHIVE \
    TZ USER LOGNAME DISPLAY XAUTHORITY LIBGL_ALWAYS_SOFTWARE \
    BKPR_WIDGETS BKPR_WIDGET_HOST BKPR_WIDGET_GPU; do
    if [[ -n ${!name+set} ]]; then kept+=("$name=${!name}"); fi
done
cd "$private/home"
exec env -i "${kept[@]}" PATH="$private/bin:$dir/bin:$private/tools" SHELL="$private/tools/bash" \
    HOME="$private/home" XDG_CONFIG_HOME="$private/config" XDG_CACHE_HOME="$private/cache" \
    XDG_DATA_HOME="$private/data" \
    XDG_RUNTIME_DIR="$dir" XDG_STATE_HOME="$dir/state-home" "$bin" "$@"
