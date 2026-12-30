# Android host

Java, resources and packaging of the official app, `dev.bkpr`, whose UI is `gui/rune`. `BkprActivity` belongs to that crate (`gui/rune/android`); the shared services it attaches live here in `java/`, with their JNI in `gui/android-host`.

The app uses `INTERNET` for foreground SSH, `POST_NOTIFICATIONS` for opt-in presentation and the UnifiedPush library's `WAKE_LOCK` permission. It owns Android lifecycle and AndroidKeyStore access, not retry policy or scene projection. UI callbacks must not block on JNI key operations or network teardown. SSH discovery needs a resumed activity and a verified local identity. Pausing the activity cancels work but retains key-authenticated UI caches in the same activity. A paused pane is watched again on return, unless something was left unconfirmed or the visit used a password. Never resend input. Never stage a client private key or use intent extras as trust.

Opening the selected live pane requests a separate input grant, and only while its activity is resumed. Pausing the activity ends the watch and its input, and the model fences unsent input before the worker hears of it. Losing the window focus alone, as to the notification shade, changes neither. Read the Android keyboard configuration at startup and on configuration changes: an exposed alphabetic keyboard uses direct key events without opening the IME. Otherwise use the shared composer in a footer. Back is pane navigation, not a host disconnect.

`ClipboardBridge` uses `ClipboardManager` only after explicit foreground consent. Preserve exact UTF-8 plain text and HTML; HTML writes require accompanying plain text. Read one immutable `ClipData` snapshot, bound representation count and bytes, and never coerce a URI or fabricate empty content. Unsupported selections and representations return `Unsupported`. Recheck the shared source/request lifetime before and after JNI access; canceled work must not publish data later.

At the root and while the IME is visible, Android retains Back. Android 14+ provides gesture phase and progress; Android 13 provides only invoke. Only an invoke reaches route navigation and its teardown. Cancel does not change focus, draft, SSH work, or pane authority. `gui/rune/AGENTS.md` describes how the app handles the gesture.

Verify held Back on the live Workspaces screen through the emulator window, not only with `adb shell input touchscreen`. A finger on its virtual digitizer reports `TOUCHSCREEN | STYLUS`; injected events may report only `TOUCHSCREEN`. Android input sources are masks.

Device identity is shared across saved remotes; server pins and foreground visits are not. Disconnecting or deleting one remote must not revoke the device key, affect another remote's selected sessions, or close any server-side session. Password-only visits are retired on backgrounding.

Channel **Save file** gives an Android worker a duplicate descriptor for one verified private download. Use scoped `MediaStore.Downloads` on Android 10+, publishing only after the copy completes. An explicit Settings action grants a persistent document tree for a custom destination or for older Android versions. Keep the grant scoped to that folder, create a fresh document for each copy, and never open attachments automatically.

`ChatWebLink` leaves chat and attachments in the existing Activity. Android resolves a single eligible non-browser app first; older Android requires a concrete default that is not a general browser. The fallback uses Android's system WebView in an Activity-owned dialog, not a second Activity, SDK patch or external browser dependency. The dialog owns its Back and focus while present; Rune dismisses it for app-owned consent or navigation. It doesn't save the page or history across dismissal. Use the private web links smoke to check direct and in-page handoff, Back and consent.

The official, hash-pinned UnifiedPush connector alone handles Android distribution and Web Push decryption. Keep its cold-process receiver separate from the app's activity and its SSH connections. Drop plaintext fallbacks and never expose provider capability URLs, authentication keys or nonces in UI, intents or logs. Persist only bounded, app-private proof and tap data. An exact encrypted challenge and foreground host confirmation are required before presenting; a changed subscription invalidates local proof and presentation state. The tap intent carries only an opaque one-shot reference to a private Android activity; destination metadata (chat/workspace, workspace/channel/message identity) is resolved from the app-private alert record created from the verified push payload. It is not a command, transport endpoint or terminal identity grant. Chat-message payloads may include bounded sanitized text and display labels; dedicated attachment contents, attachment lists, credentials and arbitrary fields are rejected (message text and labels can still contain sensitive author content). `NotificationMarkdown` projects the chat body, not labels, to readable text plus typeface spans before bounding it. The host has already flattened line breaks and may have cut the body, so parse only inline CommonMark and treat block markers conservatively. Keep decoded entities behind the same character filter as raw text, never attach URL spans or colors, and keep the text readable if a shade drops every span (API 35 drops strikethrough in expanded alerts). The parser runs in the cold receiver without loading the native library; its entity table must stay in the APK.

Use the SDK prerequisites and install procedure in [README.md](README.md). The debug signing key and fetched Java archives stay in `target/gui-android`; APKs go to `target/gui-rune/android`. Verify the launched APK and touch navigation on an owned device; package inspection does not prove that the UI ran. Run the deterministic JVM payload, Markdown and alert tests with `bash gui/android/test-push-payload.sh` (inside `.#mobile-rune`; no device required), and `gui/android/test-widget-process.sh` for how widget processes start and end.

## Verification

Android UI, composer, touch, IME and picker changes must be exercised in the owned x86_64 emulator; an APK build alone does not prove Android rendering or touch behavior. Build the widget library and an `x86_64` debug APK with `gui/rune/build-apk.sh x86_64 debug official`, then launch with the explicit SDK license opt-in and a host `/dev/kvm` plus X11/Xwayland display:

```sh
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-emulator -c bash gui/android/smoke/local-emulator.sh \
  target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk
```

Use `.#mobile-android-stream` with `gui/android/smoke/stream-emulator.sh` when the host has no usable X11 display. Run the touch-only check with `BKPR_ANDROID_HARDWARE_KEYBOARD=no` when software composition, keyboard insets or the terminal footer are in scope, and capture oracle screenshots from the emulated app. When the user asks to watch the run, show the visible emulator rendered in a Bkpr graphical (Xvnc/RFB) pane, or open the existing `stream-emulator.sh` noVNC viewer in a pane (for example KittyBrowser), rather than running only headless.

Tagged official APKs use `gui/rune/build-apk.sh` with the `release` profile: optimized Rust, D8 release mode and `debuggable=false`. The builder returns an aligned unsigned APK; the tagged workflow alone signs with the retained phone-test keystore. Never publish a debug build as a tagged asset or replace a published asset in place. Local and PR builds remain debug-signed; do not rotate the tagged signing identity when changing build profiles.

`apk.sh` holds the packaging that `gui/rune/build-apk.sh` sources: the SDK and NDK pins (`use_sdk`), notices, resources, DEX and alignment.

The APK's `assets/licenses` comes from [`licenses/collect.py`](../../licenses/README.md). Anything new inside the APK that Cargo cannot see, such as a font, icon, Java archive or prebuilt library, needs an entry in `licenses/components.toml` with the notice of its exact version.
