# bkpr-android-host

JNI side of the Android services in `gui/android/java`, shared by the Slint and Rune hosts. Everything goes through one `Bridge` to `dev.bkpr.android.ActivityBridge`. The crate has no UI toolkit; each host keeps its own Activity, event loop and presentation, and `bkpr-mobile-core` keeps the policy.

- `Bridge` holds the services of the current Activity. A host attaches a new one whenever Android recreates the Activity, then calls `Files::resume`.
- `DeviceKeys` is the AndroidKeyStore signer. Its alias and `device.pub` are the app's SSH identity: changing either locks users out of their hosts on upgrade.
- `Files` serves the document picker and the download folder, and exports finished downloads. Only the latest instance receives results.
- `Push` implements `bkpr_mobile_core::push::PushPlatform`. Its `changed` callback runs on an arbitrary thread.
- `ClipboardPlatform for Bridge` performs one approved request and checks its access again on the UI thread.

Every call can block on JNI or the UI thread, so call from a worker, never while holding a lock the UI thread needs. Class and method names here must match the Java sources; nothing checks them before run time, so a change needs a real emulator run.

An error the user can see goes through `reason`, as `jni` puts the Java stack trace in its message.

Feature `foreground` adds everything that needs the transport. The offline Slint preview uses only `Bridge`.
