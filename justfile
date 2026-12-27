set positional-arguments

# List available development commands.
default:
    @just --list

# Prepare the pinned terminal engine and build the native executables (profile: debug or release).
build profile="debug":
    #!/usr/bin/env bash
    set -euo pipefail
    case "$1" in
        debug) release=() ;;
        release) release=(--release) ;;
        *) echo "unknown profile: $1 (expected debug or release)" >&2; exit 2 ;;
    esac
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
    [[ $CARGO_TARGET_DIR == /* ]] || CARGO_TARGET_DIR=$PWD/$CARGO_TARGET_DIR
    mkdir -p "$CARGO_TARGET_DIR"
    if ! bash scripts/prepare-ghostty-vt.sh --reuse >/dev/null 2>&1; then
        bash scripts/prepare-ghostty-vt.sh
    fi
    export BKPR_GHOSTTY_VT_DIR="$(bash scripts/prepare-ghostty-vt.sh --print-prefix)"
    export GHOSTTY_INSTALL_DIR="$BKPR_GHOSTTY_VT_DIR"
    cargo build --locked --workspace "${release[@]}"
    # Chat widgets run in programs next to bkpr, which only the Linux shell can build.
    if [[ -n "${BKPR_WIDGET_RUST:-}" ]]; then
        experiments/psychoscript-widget/cargo.sh build --locked --bins "${release[@]}"
        for program in bkpr-widget-host bkpr-widget-gpu; do
            built="$CARGO_TARGET_DIR/widget-host/$1/$program"
            # bkpr refuses programs that can be written to.
            cmp -s "$built" "$CARGO_TARGET_DIR/$1/$program" || install -m 555 "$built" "$CARGO_TARGET_DIR/$1/$program"
        done
    fi

# Build and run the native daemon, TUI or request client.
run *args: build
    #!/usr/bin/env bash
    set -euo pipefail
    exec "${CARGO_TARGET_DIR:-$PWD/target}/debug/bkpr" "$@"

# BKPR_SANDBOX_PROFILE=release uses a release build, and BKPR_SANDBOX_BIN=DIR an existing bkpr/bkprd pair.
# BKPR_SANDBOX_PRIVATE=1 gives a new sandbox its own HOME and config, without your logins.
# Open an isolated development instance: just sandbox NAME -- [BKPR ARGS...].
sandbox name="default" *args:
    #!/usr/bin/env bash
    set -euo pipefail
    name=$1
    shift
    if [[ ${1:-} == -- ]]; then shift; fi
    profile=${BKPR_SANDBOX_PROFILE:-debug}
    case "$profile" in debug|release) ;; *) echo "expected debug or release profile" >&2; exit 2 ;; esac
    dir=$(just sandbox-dir "$name")
    if [[ -e "${XDG_RUNTIME_DIR:-/tmp}/bks-$name" ]]; then
        echo "Sandbox '$name' uses the previous layout. Use another name to keep its data, or 'just sandbox-stop $name' to remove it." >&2
        exit 2
    fi
    if [[ ! -e "$dir" && ! -L "$dir" ]]; then
        mkdir -m 700 "$dir"
        printf '%s\n' "$name" > "$dir/.sandbox-name"
        if [[ ${BKPR_SANDBOX_PRIVATE:-} == 1 ]]; then mkdir "$dir/private"; fi
    fi
    if [[ ! -d "$dir" || -L "$dir" || ! -O "$dir" ]]; then
        echo "Sandbox directory must be owned by you and not a symlink: $dir" >&2
        exit 2
    fi
    just sandbox-verify "$name" "$dir"
    if [[ ${BKPR_SANDBOX_PRIVATE:-} == 1 && ! -d "$dir/private" ]]; then
        echo "Sandbox '$name' already exists without a private environment. Use a fresh name." >&2
        exit 2
    fi
    bin="$dir/bin/bkpr"
    bash scripts/sandbox-lock.sh "$dir" just sandbox-prepare "$name" "$dir" "$profile" "${BKPR_SANDBOX_BIN:-}"
    if [[ ${1:-} == run && ${2:-} != --help && ${2:-} != -h && $# -ge 2 ]]; then
        sessions="$dir/state-home/bkpr/sessions"
        if [[ -d "$sessions" ]] &&
            [[ -n $(find "$sessions" -mindepth 1 -maxdepth 1 -type d -print -quit) ]]; then
            echo "To run a harness in existing sandbox '$name', open it and run 'bkpr run' in a pane. Use a fresh sandbox name to launch directly." >&2
            exit 2
        fi
        set -- tui -- "$bin" "$@"
    fi
    exec bash scripts/sandbox-exec.sh "$dir" "$@"

# Uses this checkout's build, or the bkpr/bkprd pair in BIN_DIR.
# Replace a running sandbox's binaries and restart its daemon, keeping its sessions.
sandbox-upgrade name bin_dir="":
    #!/usr/bin/env bash
    set -euo pipefail
    dir=$(just sandbox-dir "$1")
    if [[ ! -d "$dir" || -L "$dir" || ! -O "$dir" ]]; then echo "no sandbox '$1'" >&2; exit 2; fi
    just sandbox-verify "$1" "$dir"
    if ! "$dir/bin/bkpr" daemon --socket "$dir/bkpr/d" info >/dev/null 2>&1; then
        echo "Sandbox '$1' isn't running. Open it first." >&2
        exit 2
    fi
    if [[ -n "${2:-}" ]] && ! "$2/bkpr" daemon restart --help >/dev/null 2>&1; then
        echo "The pair in $2 can't restart a daemon. Stop it with 'just sandbox $1 -- daemon stop', then reopen the sandbox with BKPR_SANDBOX_BIN." >&2
        exit 2
    fi
    exec bash scripts/sandbox-lock.sh "$dir" just sandbox-replace "$dir" "${BKPR_SANDBOX_PROFILE:-debug}" "${2:-}"

# Stop an isolated sandbox's daemon and all its sessions, then delete its directory.
sandbox-stop name="default":
    #!/usr/bin/env bash
    set -euo pipefail
    dir=$(just sandbox-dir "$1")
    legacy="${XDG_RUNTIME_DIR:-/tmp}/bks-$1"
    socket="$dir/bkpr/d"
    if [[ ! -e "$dir" && -d "$legacy" ]]; then
        dir="$legacy"
        socket="$dir/c.sock"
    fi
    if [[ ! -e "$dir" ]]; then echo "no sandbox '$1'" >&2; exit 0; fi
    if [[ ! -d "$dir" || -L "$dir" || ! -O "$dir" ]]; then
        echo "Sandbox directory must be owned by you and not a symlink: $dir" >&2
        exit 2
    fi
    just sandbox-verify "$1" "$dir"
    if [[ -x "$dir/bin/bkpr" ]] && "$dir/bin/bkpr" daemon --socket "$socket" info >/dev/null 2>&1; then
        "$dir/bin/bkpr" daemon --socket "$socket" stop
    fi
    rm -rf "$dir"

# Stop and delete all development sandboxes in the current runtime directory.
sandbox-clean:
    bash scripts/clean-sandboxes.sh

# Print a sandbox's private directory; see scripts/sandbox-dir.sh for the layout.
[private]
sandbox-dir name:
    #!/usr/bin/env bash
    exec bash scripts/sandbox-dir.sh "$1"

# Copy a matching pair into a sandbox, so later rebuilds never relink what it runs.
[private]
sandbox-install dir profile source:
    #!/usr/bin/env bash
    set -euo pipefail
    source=$3
    if [[ -z "$source" ]]; then
        export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}"
        just build "$2" 9>&-  # a compiler cache server must not keep the setup lock
        source="${CARGO_TARGET_DIR:-$PWD/target}/$2"
    fi
    exec bash scripts/sandbox-install.sh "$1" "$source"

# Install a pair unless the sandbox's daemon is running.
[private]
sandbox-prepare name dir profile source:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -x "$2/bin/bkpr" ]] && "$2/bin/bkpr" daemon --socket "$2/bkpr/d" info >/dev/null 2>&1; then
        echo "Using running sandbox '$1' and its original binaries." >&2
    else
        just sandbox-install "$2" "$3" "$4"
    fi

# Install a pair and restart the daemon with it.
[private]
sandbox-replace dir profile source:
    #!/usr/bin/env bash
    set -euo pipefail
    just sandbox-install "$1" "$2" "$3"
    bash scripts/sandbox-exec.sh "$1" daemon restart

# Refuse to reuse or delete a directory whose stored name marker disagrees.
[private]
sandbox-verify name dir:
    #!/usr/bin/env bash
    set -euo pipefail
    marker="$2/.sandbox-name"
    if [[ -e "$marker" ]]; then
        owner=$(<"$marker")
        if [[ $owner != "$1" ]]; then
            echo "Sandbox directory $2 belongs to sandbox '$owner', not '$1'; refusing to touch it." >&2
            exit 2
        fi
    elif [[ ${2##*/} != "b-$1" && ${2##*/} != "bks-$1" ]]; then
        echo "Sandbox directory $2 has no name marker; remove it manually if it is stale." >&2
        exit 2
    fi

# Exercise sandbox paths, environment, installation and bulk cleanup without a daemon.
test-sandbox-paths:
    bash scripts/test-sandbox-paths.sh

# Prepare the pinned engine and run the native tests, plus widget tests on Linux.
test:
    #!/usr/bin/env bash
    set -euo pipefail
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
    mkdir -p "$CARGO_TARGET_DIR"
    if ! bash scripts/prepare-ghostty-vt.sh --reuse >/dev/null 2>&1; then
        bash scripts/prepare-ghostty-vt.sh
    fi
    export BKPR_GHOSTTY_VT_DIR="$(bash scripts/prepare-ghostty-vt.sh --print-prefix)"
    export GHOSTTY_INSTALL_DIR="$BKPR_GHOSTTY_VT_DIR"
    cargo test --locked --workspace
    if [[ "$(uname -s)" == Linux ]]; then
        experiments/psychoscript-widget/cargo.sh test --locked
    fi

# Capture the isolated README demo using an existing matching native pair.
screenshot bkpr_bin="target/debug/bkpr" bkprd_bin="target/debug/bkprd" output="target/showcase/site/showcase.png" frontend_bin="":
    #!/usr/bin/env bash
    set -euo pipefail
    args=(--bkpr "$1" --bkprd "$2" --output "$3"
          --dummy-key-consent allow --security-notice-consent allow
          --fixture-project-trust allow --fixture-broker-tools allow)
    if [[ -n "$4" ]]; then args+=(--frontend "$4"); fi
    exec nix develop .#showcase --command python3 scripts/showcase/capture.py "${args[@]}"

# Send test attention to the running Android lab (or specify its stream directory).
android-notify *stream_dir:
    @python3 -B gui/transport-smoke/interactive_lab.py notify "$@"
