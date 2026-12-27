# bkpr-widget-client

Runs posted PsychoScript widgets for a client: starts the sandboxed programs, asks for frames, paces them and checks every reply. It knows no UI framework. `bkpr-client` uses it for the TUI; it is separate so the Rune app can use the same code.

## Ownership

- `posted.rs` decides which attachments are widgets and compares the fetched file with the posted one. The caller verifies the bytes against the fetched descriptor first; `source` alone doesn't hash them.
- `process.rs` starts a program only through `trusted`, by the descriptor it checked. Every exit path kills and reaps the process, and only then frees its place in `Limits`. The GPU program gets scenes, never the script.
- `worker.rs` has one thread that asks for frames and one that encodes them. Out of sight means no requests, and the script is told how long it was away. `Worker` is the only owner: dropping it ends the threads and processes.
- `area.rs` works in pixels. `cell` is the client's smallest unit, so a surface rounded up to it still fits.

The client keeps everything about its own surface: offering Run, finding the programs, access to the file, placement, visibility, theme colors, how many run at once, the pixel budget and the `Encoder`. Don't add terminal cells, tiles or Rune types here.

The sandbox is in the widget programs, not here. Limits on replies must match `experiments/psychoscript-widget/src/wire.rs`; the tests compare them. A client may offer Run only where those programs have a sandbox, which today is Linux.

The `testing` feature is for the tests of clients. It gives them widgets without a process and starts nothing. Tests that start a program belong here, not in a client.

## Verification

`cargo test -p bkpr-widget-client -j 8`, the `inline_widget` tests of `bkpr-client`, and `cargo clippy --all-targets -j 8 -- -D warnings` for both. The tests use shell scripts as widget programs. For changes to requests or replies, also draw a real widget in the TUI.
