#!/usr/bin/env bash
# Run a sandbox's bkpr: sandbox-exec.sh DIR [BKPR ARGS...].
#
# Runtime and state always live in the sandbox. When DIR/private exists, HOME,
# config, cache and data live there too, and only the variables listed below
# are passed on, so logins, tokens and agent sockets stay out. Commands in
# DIR/private/bin come first in PATH on every run, including after an upgrade.
set -euo pipefail

dir=$1
shift
bin="$dir/bin/bkpr"
unset BKPR_SOCKET
if [[ ! -d "$dir/private" ]]; then
    exec env XDG_RUNTIME_DIR="$dir" XDG_STATE_HOME="$dir/state-home" "$bin" "$@"
fi

kept=()
for name in TERM COLORTERM TERMINFO TERMINFO_DIRS KITTY_WINDOW_ID LANG LC_ALL LC_CTYPE LOCALE_ARCHIVE \
    TZ USER LOGNAME SHELL DISPLAY XAUTHORITY LIBGL_ALWAYS_SOFTWARE; do
    if [[ -n ${!name+set} ]]; then kept+=("$name=${!name}"); fi
done
mkdir -p "$dir/private/"{bin,home,config,cache,data}
cd "$dir/private/home"
exec env -i "${kept[@]}" PATH="$dir/private/bin:$dir/bin:$PATH" HOME="$dir/private/home" \
    XDG_CONFIG_HOME="$dir/private/config" XDG_CACHE_HOME="$dir/private/cache" \
    XDG_DATA_HOME="$dir/private/data" \
    XDG_RUNTIME_DIR="$dir" XDG_STATE_HOME="$dir/state-home" "$bin" "$@"
