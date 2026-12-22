#!/usr/bin/env bash
set -euo pipefail

runtime=${XDG_RUNTIME_DIR:-$(cd /tmp && pwd -P)}
failed=0

clean() {
    local dir=$1 socket=$2
    local bin=$dir/bin/bkpr daemon=$dir/bin/bkprd
    if [[ -L $dir/bkpr || -L $socket ]]; then
        printf 'Preserved %s: unsafe socket path\n' "$dir" >&2
        return 1
    fi
    if [[ -S $socket ]]; then
        if [[ ! -x $bin ]] || ! "$bin" daemon --socket "$socket" stop; then
            printf 'Preserved %s: could not stop its daemon\n' "$dir" >&2
            return 1
        fi
    fi
    local processes
    processes=$(ps -u "$(id -u)" -o args=) || return 1
    if [[ -e $socket || $processes == "$daemon"* || $processes == *$'\n'"$daemon"* ||
        $'\n'$processes =~ $'\n'"$dir/pairs/"[^/]+/bkprd ]]; then
        printf 'Preserved %s: daemon has not exited\n' "$dir" >&2
        return 1
    fi
    rm -rf -- "$dir" || return 1
    printf 'Removed %s\n' "$dir"
}

# Reclaim space from inactive sandboxes before asking live ones to flush state.
for pass in inactive active; do
    for dir in "$runtime"/b-* "$runtime"/bks-*; do
        [[ -d $dir && ! -L $dir && -O $dir ]] || continue
        # bin may only be a link to one of the sandbox's own pairs.
        [[ ! -L $dir/bin || $(readlink "$dir/bin") =~ ^pairs/[A-Za-z0-9]+$ && ! -L $dir/pairs ]] || continue
        name=${dir##*/}
        case $name in
            bks-*) name=${name#bks-}; socket=$dir/c.sock ;;
            b-*) name=${name#b-}; socket=$dir/bkpr/d ;;
        esac
        if [[ ! $name =~ ^[A-Za-z0-9_-]{1,16}$ && ! $name =~ ^\.[0-9a-f]{7}$ ]]; then continue; fi
        # A failed binary copy can leave just one member of the pair.
        [[ -f $dir/bin/bkpr || -f $dir/bin/bkprd ]] || continue
        [[ ! -L $dir/bin/bkpr && ! -L $dir/bin/bkprd ]] || continue
        if [[ -S $socket ]]; then
            [[ $pass == active ]] || continue
        else
            [[ $pass == inactive ]] || continue
        fi
        clean "$dir" "$socket" || failed=1
    done
done
exit "$failed"
