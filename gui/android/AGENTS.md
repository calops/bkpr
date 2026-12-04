# Android preview host

Keep `dev.bkpr.preview` offline and permission-free. Initialize Slint's pinned NativeActivity backend on `android_main` and delegate to `bkpr-mobile-preview`; the browser and Android hosts must not implement independent fixture actions, UI or terminal replay.

The separately feature-gated `dev.bkpr.foreground` debug app requests only `INTERNET`. It owns Android lifecycle and AndroidKeyStore access, not SSH signing formats or scene projection. UI callbacks must not block on JNI key operations or network teardown. An activity must be resumed, focused and have a surface for explicit Connect. Transient focus loss on the same surface cancels I/O; only the same visibly selected chat may resync when focus returns. Activity pause, stop, destruction or surface loss revoke that intent, clear private cached views and require explicit Connect. Only app-private fixture metadata may select a lab target. Never stage a client private key or use intent extras as trust.

Opening the selected live pane requests a separate input grant only while its activity is resumed, focused and has a surface. Revocation fences queued input before focus loss or suspension. Read the Android keyboard configuration at startup and on configuration changes: an exposed alphabetic keyboard uses direct key events without opening the IME. Otherwise use the shared composer in a footer. Back is pane navigation, not a host disconnect.

Device identity is shared across saved remotes; server pins and foreground visits are not. Disconnecting or deleting one remote must not revoke the device key, affect another remote's selected sessions, or close any server-side session. Actual activity backgrounding revokes all visits.

Use the SDK prerequisites and install procedure in [README.md](README.md). Keep generated artifacts and debug signing keys in `target/gui-android`, separate from browser and native Cargo output. Verify the launched APK and touch navigation on an owned device; package inspection does not prove that the UI ran.
