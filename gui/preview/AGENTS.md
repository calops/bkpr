# Mobile design preview

This crate owns Slint mobile models and scene projection in the separate `gui` Cargo workspace. The Wasm entrypoint serves the loopback browser comparison; the offline Android flavor calls the same application from NativeActivity. Keep the screen in `../ui/mobile.slint` and shared appearance and interaction components in `../ui/components`. Neither offline host establishes a daemon connection. The Linux `../foreground` and separate Android foreground labs use `../foreground-runtime` to connect the shared terminal surface to one real read-only SSH pane.

The connected labs use the shared `WorkspaceChat` layout in read-only mode. Upward scrolling near the top requests an older page; the measured prepend keeps the visible posts anchored. The status shows progress, offers Retry only after a retryable error and exposes Newer when the reader falls behind its bounded window. Live tail updates mutate existing row models; only a reader already at the bottom follows newly appended posts. Cached models and their scroll anchor are restored separately from foreground resync. Offline preview posts and composer remain local fixture state.

Use the root `.#mobile` dev shell and the Trunk command in the root README. Keep the Rust `wasm-bindgen` version matched to the shell's CLI. Verify changes in the rendered browser at a narrow viewport and exercise navigation, not just compilation.

Use `Theme.curve` for UI transitions. `ActionSurface` owns hover and press interpolation; custom faces use its `interaction-color` rather than reading raw pointer state. Use `Theme.feedback` for controls and `Theme.navigation` for travel. Keep direct manipulation, text entry, terminal updates and disconnect revocation immediate; respect reduced motion.

The first terminal-rendering experiment uses a recorded canonical scene from an isolated fixture, not raw VT or a screenshot. Package a licensed monospace Nerd Font with the renderer; verify actual prompt and file icons, styles, combining marks, wide cells and cursor alignment without relying on host fonts. Respect backend cell spans at every viewport size; do not wrap locally.

Terminal defaults and ANSI16 follow the window's PaperColor scheme. Retain the canonical color source through projection: explicit RGB, extended colors, explicit cursors and Kitty image pixels are not theme swatches.

Replay tests use real engine scene deltas and independent full snapshots. Keep the current row model across incremental changes and reuse resident image generations on placement-only updates. Run `node gui/preview/verify/replay.mjs --build LABEL` against a running preview to compare the painted grid at 320, 393 and 480 px. Browser callback times measure neither phone latency nor time to physical presentation.
