# bkpr-widget-client

Runs posted PsychoScript widgets for a client: starts the sandboxed programs, asks for frames, paces them and checks every reply. It knows no UI framework. `bkpr-client` uses it for the TUI and `gui/rune` for the app.

## Ownership

- `posted.rs` decides which attachments are widgets and compares the fetched file with the posted one. The caller verifies the bytes against the fetched descriptor first; `source` alone doesn't hash them.
- `process.rs` starts a program only through `trusted`, by the descriptor it checked. Every exit path kills and reaps the host process, and only then frees its place in `Limits`. GPU processes don't count in `Limits`. One that draws belongs to the thread that asks for frames, which kills and reaps it. One that is still starting belongs to a thread of its own, which may do that shortly after the widget has ended. The GPU program gets scenes, never the script. The run that fills its driver's cache gets no widget data. It isn't killed, so it can outlive the widget.
- A `Launcher` replaces the host program where a client can't start one, such as in an Android service. It gets the pipe ends and answers for what it runs: `trusted` doesn't apply, so its code must ship inside the client and lock itself in before it reads. `Launched::end` takes the place of kill and reap, and no launcher is used unless the client passes one.
- `programs.rs` finds the programs next to the client and says whether this computer can run them. `Programs::script` checks the host before it reads the script.
- `worker.rs` has one thread that asks for frames and one that encodes them. Out of sight means no requests, and the script is told how long it was away. `Worker` is the only owner: dropping it tells the threads to end and doesn't wait for them. When one thread fails or panics, it has to stop the other, which may be waiting.
- `area.rs` works in pixels. `cell` is the client's smallest unit, so a surface rounded up to it still fits.

The client keeps everything about its own surface: offering Run, asking `probe` once and off its interface's thread, the cache directory, access to the file, placement, visibility, theme colors, how many run at once, the pixel budget and the `Encoder`. Don't add terminal cells, tiles or Rune types here.

The sandbox is in the widget programs, not here. Limits on replies must allow at least what `experiments/psychoscript-widget/src/wire.rs` does; the tests compare them. A client may offer Run only where those programs have a sandbox, which today is Linux, and the isolated services of the Android app.

The `testing` feature is for the tests of clients. It gives them widgets without a process and starts nothing. Tests that start a program belong here, not in a client. The exception is `matched_frames` in each client, which is ignored by default: only there the client's own area, `Encoder` and pointer mapping meet the real host. `matched.rs` has the widget, the presses and the expected result for both.

## Verification

`cargo test -p bkpr-widget-client -j 8`, the `inline_widget` tests of `bkpr-client`, and `cargo clippy --all-targets -j 8 -- -D warnings` for both. The tests use shell scripts as widget programs. For changes to requests or replies, also draw a real widget in the TUI. For changes to an area, an `Encoder` or the pointer mapping, run both `matched_frames` tests (`--ignored`, with `BKPR_WIDGET_HOST` naming a host and `BKPR_MATCHED_FRAMES` a new directory) and compare the saved files with `cmp`.
