# Android preview host

Keep `dev.bkpr.preview` offline and permission-free. Both flavors launch the same `BkprActivity` NativeActivity subclass. Initialize Slint's pinned Android backend on `android_main` and delegate to `bkpr-mobile-preview`; the browser and Android hosts must not implement independent fixture actions, UI or terminal replay.

The separately feature-gated `dev.bkpr` app uses `INTERNET` for foreground SSH, `POST_NOTIFICATIONS` for opt-in presentation and the UnifiedPush library's `WAKE_LOCK` permission. It owns Android lifecycle and AndroidKeyStore access, not retry policy or scene projection. UI callbacks must not block on JNI key operations or network teardown. SSH discovery needs a resumed, focused activity with a surface and a verified local identity. Background or surface loss cancels work but retains key-authenticated UI caches in the same activity. Never automatically reopen a pane or resend input. Never stage a client private key or use intent extras as trust.

Opening the selected live pane requests a separate input grant only while its activity is resumed, focused and has a surface. Revocation fences queued input before focus loss or suspension. Read the Android keyboard configuration at startup and on configuration changes: an exposed alphabetic keyboard uses direct key events without opening the IME. Otherwise use the shared composer in a footer. Back is pane navigation, not a host disconnect.

`ClipboardBridge` uses `ClipboardManager` only after explicit foreground consent. Preserve exact UTF-8 plain text and HTML; HTML writes require accompanying plain text. Read one immutable `ClipData` snapshot, bound representation count and bytes, and never coerce a URI or fabricate empty content. Unsupported selections and representations return `Unsupported`. Recheck the shared source/request lifetime before and after JNI access; canceled work must not publish data later.

`BkprActivity` registers default-priority platform Back only while the resumed, focused Slint window owns an inner route and the IME is hidden. Android 14+ provides gesture phase and progress; Android 13 provides only invoke; older builds use Slint's legacy key path. The APK builder uses the narrowly patched, pinned Slint Android backend to remove its unconditional competing callback. At the root and while the IME is visible, Android retains Back. Only an invoke reaches existing route navigation and its teardown. Cancel does not change focus, draft, SSH work, or pane authority.

On Android 15+, fullscreen app Back progress comes from `DecorView`, after the native input queue. Keep touchscreen moves eligible for that dispatcher even when Slint processes them. Only an actual platform touch Back start cancels the existing Slint touch stream; terminal, editor and scroll controls must not receive that gesture's release as a tap.

Verify held Back on the live Workspaces screen through the emulator window, not only with `adb shell input touchscreen`. A finger on its virtual digitizer reports `TOUCHSCREEN | STYLUS`; injected events may report only `TOUCHSCREEN`. Android input sources are masks.

Device identity is shared across saved remotes; server pins and foreground visits are not. Disconnecting or deleting one remote must not revoke the device key, affect another remote's selected sessions, or close any server-side session. Password-only visits are retired on backgrounding.

Channel **Save file** gives an Android worker a duplicate descriptor for one verified private download. Use scoped `MediaStore.Downloads` on Android 10+, publishing only after the copy completes. An explicit Settings action grants a persistent document tree for a custom destination or for older Android versions. Keep the grant scoped to that folder, create a fresh document for each copy, and never open attachments automatically.

Android Parley does not automatically search Slint's bundled terminal font for private-use file glyphs in `StyledText`. After the component registers that existing font, put it after Android's normal sans-serif faces in Slint's shared collection. Do not select the terminal font for a whole Markdown block or restrict fallback to Latin: the itemizer can assign a caption glyph the script of the preceding text. Check actual Android frames when updating the pinned Fontique API.

The official, hash-pinned UnifiedPush connector alone handles Android distribution and Web Push decryption. Keep its cold-process receiver separate from NativeActivity/SSH. Drop plaintext fallbacks and never expose provider capability URLs, authentication keys or nonces in UI, intents or logs. Persist only bounded, app-private proof and tap data. An exact encrypted challenge and foreground host confirmation are required before presenting; a changed subscription invalidates local proof and presentation state. The tap intent carries only an opaque one-shot reference to a private Android activity; destination metadata (chat/workspace, workspace/channel/message identity) is resolved from the app-private alert record created from the verified push payload. It is not a command, transport endpoint or terminal identity grant. Chat-message payloads may include bounded sanitized text and display labels; dedicated attachment contents, attachment lists, credentials and arbitrary fields are rejected (message text and labels can still contain sensitive author content). `NotificationMarkdown` projects the chat body, not labels, to readable text plus typeface spans before bounding it. The host has already flattened line breaks and may have cut the body, so parse only inline CommonMark and treat block markers conservatively. Keep decoded entities behind the same character filter as raw text, never attach URL spans or colors, and keep the text readable if a shade drops every span (API 35 drops strikethrough in expanded alerts). The parser runs in the cold receiver without loading the native library; its entity table must stay in the APK.

Use the SDK prerequisites and install procedure in [README.md](README.md). Keep generated artifacts and debug signing keys in `target/gui-android`, separate from browser and native Cargo output. Verify the launched APK and touch navigation on an owned device; package inspection does not prove that the UI ran. Run the deterministic JVM payload, Markdown and alert tests with `bash gui/android/test-push-payload.sh` (inside `.#mobile-android`; no device required).

## Verification

Android UI, composer, touch, IME and picker changes must be exercised in the owned x86_64 emulator; a browser preview or APK build alone does not prove Android rendering or touch behavior. Build `x86_64` APKs with `nix develop .#mobile-android` (`bash gui/android/build-apk.sh x86_64 offline` and `foreground`), then launch with the explicit SDK license opt-in and a host `/dev/kvm` plus X11/Xwayland display:

```sh
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-emulator -c bash gui/android/smoke/local-emulator.sh \
  target/gui-android/bkpr-mobile-preview-x86_64-debug.apk \
  target/gui-android/bkpr-mobile-foreground-x86_64-debug.apk
```

Use `.#mobile-android-stream` with `gui/android/smoke/stream-emulator.sh` when the host has no usable X11 display. Run the touch-only check with `BKPR_ANDROID_HARDWARE_KEYBOARD=no` when software composition, keyboard insets or the terminal footer are in scope, and capture oracle screenshots from the emulated app rather than only the browser preview. When the user asks to watch the run, show the visible emulator rendered in a Bkpr graphical (Xvnc/RFB) pane, or open the existing `stream-emulator.sh` noVNC viewer in a pane (for example KittyBrowser), rather than running only headless.

Tagged official APKs use `gui/rune/build-apk.sh` with the `release` profile: optimized Rust, D8 release mode and `debuggable=false`. The builder returns an aligned unsigned APK; the tagged workflow alone signs with the retained phone-test keystore. Never publish a debug build as a tagged asset or replace a published asset in place. Local and PR builds remain debug-signed; do not rotate the tagged signing identity when changing build profiles.

`apk.sh` holds the packaging that the Slint and Rune apps share: the SDK and NDK pins (`use_sdk`), notices, resources, DEX and alignment. Its options (`offline_inputs`, `launcher_style`, `entry_time`) are off for the Slint app; leave them off unless its own output is meant to change.

The APK's `assets/licenses` comes from [`licenses/collect.py`](../../licenses/README.md). Anything new inside the APK that Cargo cannot see, such as a font, icon, Java archive or prebuilt library, needs an entry in `licenses/components.toml` with the notice of its exact version.
