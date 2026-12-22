#!/usr/bin/env bash
# Select a bkpr/bkprd pair for a sandbox: sandbox-install.sh DIR SOURCE.
# Call it through sandbox-lock.sh.
#
# Each pair is an immutable directory under DIR/pairs, and DIR/bin is a symlink
# to the selected one. A pair is copied completely, then selected with one
# rename, so DIR/bin always resolves to a complete pair. The previous pair and
# any pair that a process still runs are kept.
set -euo pipefail

dir=$(cd "${1:?}" && pwd -P)
source=$2
for file in bkpr bkprd; do
    if [[ ! -f "$source/$file" || ! -x "$source/$file" ]]; then echo "no executable $source/$file" >&2; exit 2; fi
done

# Sandboxes from the older recipe have a real bin directory, which a rename
# can't replace.
if [[ -d "$dir/bin" && ! -L "$dir/bin" ]]; then
    if [[ -S "$dir/bkpr/d" ]] && "$dir/bin/bkpr" daemon --socket "$dir/bkpr/d" info >/dev/null 2>&1; then
        echo "This running sandbox was created by an older recipe. Stop its daemon and open it again." >&2
        exit 2
    fi
    rm -rf "${dir:?}/bin"
fi

mkdir -p "$dir/pairs"
previous=$(readlink "$dir/bin" 2>/dev/null || true)
if [[ -n $previous ]] && cmp -s "$source/bkpr" "$dir/bin/bkpr" && cmp -s "$source/bkprd" "$dir/bin/bkprd"; then
    selected=$previous
else
    rm -rf "${dir:?}/pairs/".staged.*
    staged=$(mktemp -d "$dir/pairs/.staged.XXXXXX")
    cp -L "$source/bkpr" "$source/bkprd" "$staged/"
    chmod 500 "$staged/bkpr" "$staged/bkprd"
    selected=pairs/${staged##*.staged.}
    mv "$staged" "$dir/$selected"
    ln -sfn "$selected" "$dir/.bin.next"
    # Without the flag, mv would move the link into the directory it points to.
    mv -fT "$dir/.bin.next" "$dir/bin" 2>/dev/null || mv -fh "$dir/.bin.next" "$dir/bin"
fi

if [[ -d /proc/self ]]; then
    running=$(ps -u "$(id -u)" -o args= || true; for exe in /proc/[0-9]*/exe; do readlink "$exe" 2>/dev/null || true; done)
    for pair in "$dir"/pairs/*/; do
        name=$(basename "$pair")
        [[ pairs/$name != "$selected" && pairs/$name != "$previous" && $running != *"$dir/pairs/$name/"* ]] || continue
        rm -rf "${dir:?}/pairs/${name:?}"
    done
fi
if command -v sha256sum >/dev/null 2>&1; then (cd "$dir/bin" && sha256sum bkpr bkprd >&2); fi
