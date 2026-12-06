# Android preview host

Keep `dev.bkpr.preview` offline and permission-free. Both flavors launch the same `BkprActivity` NativeActivity subclass. Initialize Slint's pinned Android backend on `android_main` and delegate to `bkpr-mobile-preview`; the browser and Android hosts must not implement independent fixture actions, UI or terminal replay.

The separately feature-gated `dev.bkpr.foreground` app requests only `INTERNET`. It owns Android lifecycle and AndroidKeyStore access, not retry policy or scene projection. UI callbacks must not block on JNI key operations or network teardown. SSH discovery needs a resumed, focused activity with a surface and a verified local identity. Actual background or surface loss cancels work and clears volatile visits; returning may rediscover enabled remotes, but never reopens a pane or resends input. Never stage a client private key or use intent extras as trust.

Opening the selected live pane requests a separate input grant only while its activity is resumed, focused and has a surface. Revocation fences queued input before focus loss or suspension. Read the Android keyboard configuration at startup and on configuration changes: an exposed alphabetic keyboard uses direct key events without opening the IME. Otherwise use the shared composer in a footer. Back is pane navigation, not a host disconnect.

`BkprActivity` registers default-priority platform Back only while the resumed, focused Slint window owns an inner route and the IME is hidden. Android 14+ provides gesture phase and progress; Android 13 provides only invoke; older builds use Slint's legacy key path. The APK builder uses the narrowly patched, pinned Slint Android backend to remove its unconditional competing callback. At the root and while the IME is visible, Android retains Back. Only an invoke reaches existing route navigation and its teardown. Cancel does not change focus, draft, SSH work, or pane authority.

On Android 15+, fullscreen app Back progress comes from `DecorView`, after the native input queue. Keep touchscreen moves eligible for that dispatcher even when Slint processes them. Only an actual platform touch Back start cancels the existing Slint touch stream; terminal, editor and scroll controls must not receive that gesture's release as a tap.

Verify held Back on the live Workspaces screen through the emulator window, not only with `adb shell input touchscreen`. A finger on its virtual digitizer reports `TOUCHSCREEN | STYLUS`; injected events may report only `TOUCHSCREEN`. Android input sources are masks.

Device identity is shared across saved remotes; server pins and foreground visits are not. Disconnecting or deleting one remote must not revoke the device key, affect another remote's selected sessions, or close any server-side session. Actual activity backgrounding revokes all visits.

Use the SDK prerequisites and install procedure in [README.md](README.md). Keep generated artifacts and debug signing keys in `target/gui-android`, separate from browser and native Cargo output. Verify the launched APK and touch navigation on an owned device; package inspection does not prove that the UI ran.
