# Native foreground presentation lab

This Linux binary joins the shared Slint terminal component to the embedded `bkpr-foreground-transport` subscriber. It is not the desktop UX or a backend for the browser. The native window owns the foreground lifetime; closing it signals cancellation and joins its transport worker. Decode off the Slint thread, project on it, bound the handoff, and never retry ambiguous operations. The lab grants no input, sizing or clipboard rights. Keep fixture keys, hosts, and terminal contents out of persisted configuration and logs.

Supply `--profile PATH --private-key PATH` to enter the shared on-device host editor and session/pane chooser. The profile belongs in a pre-existing private directory. Supplying both `--session` and `--pane` explicitly follows that session name and pane using a previously saved profile. The Xvfb smoke fills and replaces a public host pin in the actual editor, opens a live pane, then compares projected Kitty pixels, pane process identity and dimensions before and after detaching.

The chooser preserves session → workspace → pane ownership. **Workspace chat** lists the selected workspace's channels without attaching a pane. History is read-only and manually paged; never mark read on display. Back from history restores the selected workspace's channel list.

Use the root `.#mobile` dev shell. Build with `CARGO_TARGET_DIR="$PWD/target/mobile-preview" cargo build --locked --manifest-path gui/Cargo.toml -p bkpr-foreground-pane`. For a private Linux OpenSSH and Xvfb workload, run `python3 -I gui/transport-smoke/run.py --pair target/debug --client target/mobile-preview/debug/bkpr-foreground-pane --watch --out target/smoke/foreground-view-fresh` from the repository root as the host user with a new output directory.
