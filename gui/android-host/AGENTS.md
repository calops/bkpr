# bkpr-android-host

JNI side of the Android services in `gui/android/java`, for the Rune app. Everything goes through one `Bridge` to `dev.bkpr.android.ActivityBridge`. The crate has no UI toolkit; the app keeps its own Activity, event loop and presentation, and `bkpr-mobile-core` keeps the policy.

- `Bridge` holds the services of the current Activity. The app attaches a new one whenever Android recreates the Activity, then calls `Files::resume`.
- `DeviceKeys` is the AndroidKeyStore signer. Its alias and `device.pub` are the app's SSH identity: changing either locks users out of their hosts on upgrade.
- `Files` serves the document picker and the download folder, and exports finished downloads. Only the latest instance receives results.
- `Push` implements `bkpr_mobile_core::push::PushPlatform`. Its `changed` callback runs on an arbitrary thread.
- `Widgets` runs each chat widget in an isolated `WidgetService` process. `WidgetProcess.java` hands out the eight declared slots. Until `START` may have been sent, a launch can be abandoned, which frees its slot but proves nothing about its process: late callbacks are ignored. Each bind's action names its launch, so each gets its own binder. The process runs only its first `START`, and only that launch can end it. After that, only the binder's death frees the slot, never an unbind, a lost binding or a timeout. Either way the slot is only free once the unbind has returned too. `gui/android/test-widget-process.sh` covers the order of these callbacks. Rust owns the pipes, and Java owns the ends it was given. Nothing here runs in the app's process except the binding. The host library locks itself in before it reads a script, on top of Android's isolation. Neither stops Binder calls, which Android's runtime needs.
- `ClipboardPlatform for Bridge` performs one approved request and checks its access again on the UI thread.

Every call can block on JNI or the UI thread, so call from a worker, never while holding a lock the UI thread needs. `Bridge::paper_bars` does not wait on another thread. Exact poses on the UI thread update attached views before traversal; first and cross-thread updates post. Class and method names here must match the Java sources; nothing checks them before run time, so a change needs a real emulator run.

An error the user can see goes through `reason`, as `jni` puts the Java stack trace in its message.
