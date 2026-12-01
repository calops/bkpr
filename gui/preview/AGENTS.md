# Mobile design preview

This standalone Rust/Wasm crate hosts the Slint mobile design on loopback. Keep the screen in `../ui/mobile.slint` and shared appearance and interaction components in `../ui/components`. The browser host is not an Android package or the desktop/web product. Design data must not imply a live daemon connection or working terminal input.

Use the root `.#mobile` dev shell and the Trunk command in the root README. Keep the Rust `wasm-bindgen` version matched to the shell's CLI. Verify changes in the rendered browser at a narrow viewport and exercise navigation, not just compilation.
