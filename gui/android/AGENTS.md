# Android preview host

Keep this standalone debug package offline and permission-free. Initialize Slint's pinned NativeActivity backend on `android_main` and delegate to `bkpr-mobile-preview`; the browser and Android hosts must not implement independent fixture actions, UI or terminal replay.

Use the SDK prerequisites and install procedure in [README.md](README.md). Keep generated artifacts and debug signing keys in `target/gui-android`, separate from browser and native Cargo output. Verify the launched APK and touch navigation on an owned device; package inspection does not prove that the UI ran.
