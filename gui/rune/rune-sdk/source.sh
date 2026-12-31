# The modified Rune every Rune build uses. Source it from a `set -euo pipefail` script after
# setting `rune_host` to the gui/rune directory. RUNE-MODIFICATIONS.txt is its shipped notice.

rune_repository=https://github.com/anomalyco/rune
rune_revision=5de132dcdcbfde5220b676dc88312c1f6c92bc75
# In the order they apply.
rune_patches=(rune-android-composing-region-v4.patch rune-android-keyboard-v15.patch rune-exit-fill-1.patch
    rune-android-legacy-keyboard-2.patch rune-android-ime-lifecycle-1.patch
    rune-consent-contact-time-1.patch rune-android-ime-close-1.patch rune-contact-time-mouse-1.patch
    rune-android-pre-view-hook-1.patch rune-android-ime-action-1.patch
    rune-wrapping-line-1.patch rune-android-system-blur-1.patch
    rune-android-ime-selection-1.patch)
# Git tree of the modified source. `rune_tree DIRECTORY` prints it for a new set of patches.
rune_expected_tree=9962d183258533734d385e8d7c531ce79efe03aa
# gui/rune/Cargo.toml patches Rune to this directory, whatever CARGO_TARGET_DIR says.
rune_cache=$(cd -- "$rune_host/../.." && pwd -P)/target/rune-sdk
rune_source=$rune_cache/source

# Print the Git tree of the files on disk in DIRECTORY, with ignored files and exact bytes.
rune_tree() (
    # Git never records a `.git`, so it would hide whatever is inside.
    hidden=$(find "$1" -name .git -print -quit) || exit 1
    if [[ $hidden ]]; then
        printf 'Unexpected %s\n' "$hidden" >&2
        exit 1
    fi
    index=$(mktemp -d "${TMPDIR:-/tmp}/rune-tree.XXXXXXXX") || exit 1
    trap 'rm -rf -- "$index"' EXIT
    unset "${!GIT_@}"
    export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_DIR="$index/git"
    git init --quiet --bare "$GIT_DIR" && mkdir -p "$GIT_DIR/info" || exit 1
    # Outranks the source's own .gitattributes, so nothing converts line endings or content.
    printf '* -text -eol -ident -filter -working-tree-encoding\n' > "$GIT_DIR/info/attributes" || exit 1
    cd -- "$1" && git -c core.fileMode=true -c core.looseCompression=0 --work-tree=. add --all --force . || exit 1
    git write-tree
)

# Fail unless the prepared source is exactly the reviewed one.
check_rune() {
    local patch digest found notice=$rune_host/rune-sdk/RUNE-MODIFICATIONS.txt
    for patch in "${rune_patches[@]}"; do
        digest=$(sha256sum < "$rune_host/rune-sdk/$patch") || return 1
        digest=${digest%% *}
        if [[ ! $digest =~ ^[0-9a-f]{64}$ ]]; then
            printf 'Could not hash %s\n' "$patch" >&2
            return 1
        fi
        # The notice gives each patch's name, then its hash on the next line.
        if ! grep -Fx -A1 -- "  $patch" "$notice" | grep -Fxq -- "    SHA-256 $digest"; then
            printf 'RUNE-MODIFICATIONS.txt does not describe %s\n' "$patch" >&2
            return 1
        fi
    done
    if [[ ! -d $rune_source ]]; then
        printf 'The modified Rune source is missing; run gui/rune/prepare.sh\n' >&2
        return 1
    fi
    found=$(rune_tree "$rune_source") || return 1
    if [[ $found != "$rune_expected_tree" ]]; then
        printf '%s is not the reviewed Rune source (tree %s, expected %s)\n' \
            "$rune_source" "$found" "$rune_expected_tree" >&2
        printf 'Move it away and run gui/rune/prepare.sh to restore it.\n' >&2
        return 1
    fi
}
