# Mobile design preview

This standalone Rust/Wasm crate hosts the Slint mobile design on loopback. Keep the screen in `../ui/mobile.slint` and shared appearance and interaction components in `../ui/components`. The browser host is not an Android package or the desktop/web product. Design data must not imply a live daemon connection or working terminal input.

Use the root `.#mobile` dev shell and the Trunk command in the root README. Keep the Rust `wasm-bindgen` version matched to the shell's CLI. Verify changes in the rendered browser at a narrow viewport and exercise navigation, not just compilation.

The first terminal-rendering experiment uses a recorded canonical scene from an isolated fixture, not raw VT or a screenshot. Package a licensed monospace Nerd Font with the renderer; verify actual prompt and file icons, styles, combining marks, wide cells and cursor alignment without relying on host fonts. Respect backend cell spans at every viewport size; do not wrap locally.

Kitty graphics are required for terminal fidelity. Consume the backend's image resources and placements, not Kitty escape sequences. Image painting can be a second iteration, but include a text-plus-image fixture from the start and distinguish text-only acceptance from graphics acceptance (placement, cropping, layering, replacement and removal).
