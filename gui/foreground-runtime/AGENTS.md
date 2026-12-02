# Foreground pane runtime

`ForegroundRuntime` connects one Slint `Recording` global to `bkpr-foreground-transport` for Android and the Linux presentation lab. The host chooses whether it may attach; this crate never reconnects. `pause` on the event thread immediately invalidates the generation, drops pending projection and clears the terminal. The worker serializes teardown and the latest explicit replacement off-thread. Only successful current-generation projection can acknowledge an image or frame. Keep terminal input, size ownership, and platform-specific key operations out of this observer.

`PaneBrowser` owns UI navigation across bounded live catalogs. Freeze the endpoint, pin and user identity at Connect, use opaque row IDs, and qualify a discovered pane with the native session instance. Navigating Back only restores cached choices during the same foreground visit. Disconnect/background clears all choices. A catalog query never attaches a pane, grants size/input, or initiates a second query without user selection.

`SavedHost` binds the same host editor on Linux and Android. A profile stores destination and independently verified host public key together, never client credentials. Only the displayed snapshot can be replaced, forgotten, or used to connect. Disk operations run off-thread. Save, edit, load, and forget do not contact any host.

Use the root `.#mobile` dev shell. Run the package tests with `--manifest-path gui/Cargo.toml -p bkpr-foreground-runtime` and the real SSH fixture described in `../foreground/AGENTS.md`; Linux does not verify Android lifecycle callbacks.
