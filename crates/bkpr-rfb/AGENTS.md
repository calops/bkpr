# bkpr-rfb

Headless viewer over one already-connected Tokio byte stream. Owns RFB negotiation, one canonical RGBA8 framebuffer, server geometry/cursor, ordered update application, and key/pointer encoding. Socket discovery, source authentication/authority, lifecycle, screen fitting and input mapping belong to callers. Always share the source. Never negotiate client resize, enable clipboard extensions, or replay input on reconnect.

`authenticate_stream()` is the broker entry point. It negotiates security without sending `ClientInit` and returns the original stream, including its buffers. Both entry points require `VncAuth` with a password and `None` without one. Neither authenticates the remote endpoint or grants access to the display.

`Client::next_update()` publishes at an RFB message boundary, not a decoded tile. Canceling the wait keeps its pending request and partial state; the framebuffer is unavailable until a complete update. Drop the client to stop the decoder/network tasks. `Update` borrows pixels; a consumer retaining them across updates copies only what it needs. Keep lossless `ZRLE` (plus Raw and CopyRect), so no JPEG decoder, lossy screenshot path or extra decoded framebuffer is needed. The upstream cursor pseudo-encoding supplies shape and hotspot, not an absolute pointer position.

Use `CursorMode::ServerPainted` for consumers that only render framebuffer pixels. The shape option advertises viewer-side rendering, not coordinates, and can remove the pointer from the server framebuffer.

`vnc-rs` 0.6.1 is maintained, Tokio-native, MIT/Apache-2.0, and already validates the screen (8192 per axis, 8,294,400 pixels), rectangle bounds, compressed input (64 MiB per ZRLE rectangle), tile/RLE bounds and text lengths before allocations they govern. Its ZRLE reader inflates into tile-sized output rather than allocating an unbounded inflate buffer. Bkpr keeps one framebuffer, a temporary one-bit-per-pixel baseline map, one cursor and bounded damage metadata. The SDK's bounded rectangle queue and decoder scratch are additional allocations. The small patch in `vendor/vnc-rs` supplies the absent update boundary, smaller queues and flushes for buffered transports. No parallel codecs. See `UPSTREAM.toml` for archive, revision, licenses and reconstruction. Development and Nix both compile the same path dependency.

The dependency uses the workspace's `flate2`/`zlib-rs` backend, not a second inflater. Its legacy VNC/ARD support pulls the older `aes`, `cipher` and `inout` versions alongside the existing newer versions. Keep that small crypto closure rather than reimplementing negotiation or password authentication.

Run `cargo test -p bkpr-rfb -j 8` and `cargo clippy -p bkpr-rfb --all-targets -j 8 -- -D warnings`. Use a private TigerVNC socket and an independent X11 pixel reference for wire/codec changes; no live display/session or host profile changes.
