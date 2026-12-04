# Android preview host

Keep `dev.bkpr.preview` offline and permission-free. Initialize Slint's pinned NativeActivity backend on `android_main` and delegate to `bkpr-mobile-preview`; the browser and Android hosts must not implement independent fixture actions, UI or terminal replay.

The separately feature-gated `dev.bkpr.foreground` debug app requests only `INTERNET`. It owns Android lifecycle and AndroidKeyStore access, not SSH signing formats or scene projection. UI callbacks must not block on JNI key operations or network teardown. An activity must be resumed, focused and have a surface for explicit Connect. Transient focus loss on the same surface cancels I/O; only the same visibly selected chat may resync when focus returns. Activity pause, stop, destruction or surface loss revoke that intent, clear private cached views and require explicit Connect. Only app-private fixture metadata may select a lab target. Never stage a client private key or use intent extras as trust.

Terminal input also requires that same resumed, focused surface and an explicit Enable input on its selected live pane. Revoke input before handling focus loss or suspension. Android focus recovery does not regain a terminal grant.

Use the SDK prerequisites and install procedure in [README.md](README.md). Keep generated artifacts and debug signing keys in `target/gui-android`, separate from browser and native Cargo output. Verify the launched APK and touch navigation on an owned device; package inspection does not prove that the UI ran.
