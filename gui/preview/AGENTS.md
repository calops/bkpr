# Mobile design preview

This crate owns Slint mobile models and scene projection in the separate `gui` Cargo workspace. The Wasm entrypoint serves the loopback browser comparison; the offline Android flavor calls the same application from NativeActivity. Keep the screen in `../ui/mobile.slint` and shared appearance and interaction components in `../ui/components`. Neither offline host establishes a daemon connection. The Linux `../foreground` and Android foreground labs use `../foreground-runtime` for live panes. Keep the hardware key target separate from the software composer so selecting the pane does not summon the IME.

Distinguish first load from refresh in every data-backed view. If the selected resource already has an authorized result, keep its content, selection, expansion and reading position visible while fetching. Reconcile by stable identity when the result arrives. An empty result is still a result; do not show another resource’s cached data or label retained data fresh when refresh fails. Revocation clears protected content.

The connected and offline labs use one full-height `WorkspaceChat` timeline. Messages scroll behind floating navigation and the composer. Offline submissions change only fixture state; the connected composer submits to an authorized channel on the foreground host. Opening a new channel follows its tail. Scrolling up suspends following and reveals the jump-to-latest arrow above the composer. Upward travel near the top requests an older page; the measured prepend keeps visible posts anchored. A warm visit restores its own reading position while resync runs. Status and retry describe the actual connection, not whether retained messages exist.

Chat bodies use Slint `StyledText` for inline CommonMark and lists. Its parser does not expose headings, quotes, rules or fenced code as renderable blocks. Reuse the already-locked MIT `pulldown-cmark` parser (also used by Slint and the TUI) for block ranges and blank-line spacing. Preview and live posts use the same projection. Markdown cannot fetch images or launch URLs.

GFM tables retain inline styles and column alignment. Measure columns from their widest cell and leave them at natural width; only the table's full-bleed viewport scrolls horizontally. The left chat inset sets the initial table position, not the clip. Keep the parent transcript vertical and use Slint's nested flick gesture handling.

[`ai-ui-markdown-slint` 0.1.0](https://docs.rs/crate/ai-ui-markdown-slint/0.1.0) is MIT and targets chat but pins Slint 1.18.1 and still requires host-generated components. [Slint #12675](https://github.com/slint-ui/slint/issues/12675) tracks full Markdown support. Keep the adapter small and prefer removing it as the built-in renderer fills the gaps. A full desktop editor or HTML rasterizer is not a suitable dependency for the mobile timeline.

Use the root `.#mobile` dev shell and the Trunk command in the root README. Keep the Rust `wasm-bindgen` version matched to the shell's CLI. Verify changes in the rendered browser at a narrow viewport and exercise navigation, not just compilation.

The offline host cards share the live foreground connection and session switches and the confirmed per-remote deletion flow. Preview changes are local fixture state; the comparison replays edits, connections, deletions, and session toggles in order into both frames. A connected fixture exposes only its own sample sessions and never opens SSH.

Use `Theme.curve` for UI transitions. `ActionSurface` owns hover and press interpolation; custom faces use its `interaction-color` rather than reading raw pointer state. Use `Theme.feedback` for controls and `Theme.navigation` for travel. Keep direct manipulation, text entry, terminal updates and disconnect revocation immediate; respect reduced motion.

The first terminal-rendering experiment uses a recorded canonical scene from an isolated fixture, not raw VT or a screenshot. Package a licensed monospace Nerd Font with the renderer; verify actual prompt and file icons, styles, combining marks, wide cells and cursor alignment without relying on host fonts. Respect backend cell spans at every viewport size; do not wrap locally.

Terminal defaults and ANSI16 follow the window's PaperColor scheme. Retain the canonical color source through projection: explicit RGB, extended colors, explicit cursors and Kitty image pixels are not theme swatches.

Replay tests use real engine scene deltas and independent full snapshots. Keep the current row model across incremental changes and reuse resident image generations on placement-only updates. Run `node gui/preview/verify/replay.mjs --build LABEL` against a running preview to compare the painted grid at 320, 393 and 480 px. Browser callback times measure neither phone latency nor time to physical presentation.

`usage.rs` formats the daemon's Summary and latest original Details in resident `UsageCard` models. The workspace overview has no focused harness; a publisher's active credential does not mute other rows. Preserve scope/model notes and independent `limited` facts. Quantity age uses the shared native window, source and account timestamp fallback; explicit zero stays unknown. Only the displayed mode's labels can advance while expanded and visible. A clock never changes the reported amount. Run `usage::tests` and check disclosure and scrolling at phone widths.

Version requirements have their own source rows, even without accounts. Only `UsageReport.version_requirement` creates upgrade advice. Launch retirement withdraws quota rows and warnings; observer failure can retain a cached visit.

`UsageUnit::Resets` uses the native remaining amount as banked inventory. Each window has exactly one clock: quota refill or banked expiry. Project `next_expiry_at_ms` with explicit unknown/elapsed labels; neither clock changes amounts. Include both clock kinds in the existing visible one-shot timer and preserve resident models. Independent-clock fixtures must use separate, protocol-valid quota and inventory rows.
