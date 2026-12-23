# Native Android design preview

This debug-only APK starts the same Slint screens and recorded terminal replay as the browser. The preview has no Android network permission, daemon connection or live terminal input. Session, host and workspace changes are in-memory fixtures.

## Build on x86-64 Linux

Use an existing, licensed Android SDK with platform **35**, build-tools **35.0.0**, and the exact NDK in [`nix/mobile-ndk.json`](../../nix/mobile-ndk.json). Set `ANDROID_HOME` to its root. If that NDK is installed elsewhere, set `BKPR_ANDROID_NDK` to its directory. The prebuilt Skia C++ objects use the r30 libc++ ABI; mixing r29 can produce an installable APK that crashes before `android_main`. The final native link rejects unresolved symbols. The `mobile-android` shell supplies the Android Rust targets, cargo-ndk, JDK 17, adb and fonts. It does not accept or install the SDK by default.

From the repository root:

```sh
export ANDROID_HOME=/absolute/path/to/your/existing/sdk
nix develop .#mobile-android
bash gui/android/build-apk.sh arm64-v8a
```

If you have already accepted Google's SDK terms and prefer the pinned Nix SDK, enter the shell with this explicit per-invocation opt-in instead:

```sh
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 nix develop --impure .#mobile-android
```

Build `x86_64` instead for an existing x86-64 emulator. The APK and its private debug keystore go under `target/gui-android/`. Keep the keystore to reinstall with `adb install -r`; do not share it. The build does not install or launch the app. It can fetch developer dependencies on a cold build; the installed APK runs offline.

The optional third builder argument selects `debug` (the default) or `release`.
For example, `bash gui/android/build-apk.sh arm64-v8a foreground release`
uses Cargo's optimized release profile, D8 release mode and a non-debuggable
manifest. It produces `target/gui-android/bkpr-mobile-foreground-arm64-v8a-release-unsigned.apk`;
sign that APK separately before installing. Debug builds retain the private
local debug keystore. The foreground app's launcher name is `bkpr` in both modes.

Both flavors launch `dev.bkpr.android.BkprActivity`, a small `NativeActivity` subclass, and still render with Slint. The APK builder applies the [Slint Android Back patch](slint-android-1.19.1-back.patch) and [touch cancellation fix](slint-core-1.19.1-touch-cancel.patch) to private copies of the locked Slint 1.19.1 sources. The native patch leaves Android in charge at the app root and lets touchscreen moves reach `DecorView`, where Android 15+ generates gesture progress. Once Android starts Back, Slint yields its touch stream; the core patch ensures a cancelled touch never acts like a tap, including when Android dismisses or restores the IME. Slint still handles keyboard input, IME composition and insets. Use the APK builder rather than invoking Cargo directly for Android.

The **Android preview** GitHub Actions workflow builds the offline and foreground ARM64 debug APKs, verifies the NativeActivity entrypoint, signatures and permissions, and retains both APKs for three days. It does not run an emulator or upload to Play.

Ordinary PRs and pushes to `main` call the Android workflow from **Build, cache and publish**. **Android preview** also supports manual dispatch. The tagged build compiles only the foreground app in release mode, signs it with the existing phone-test identity and attaches `bkpr-mobile-phone-test-arm64-v8a-<tag>.apk` (for example, `bkpr-mobile-phone-test-arm64-v8a-v0.13.2.apk`) to the GitHub Release after the build gates pass. The release tag in each asset's filename keeps downloads from different versions separate; internal CI artifact names stay unchanged. Tagged builds are optimized and non-debuggable; PR and manual preview builds remain debug packages. Subsequent tagged APKs can update the app without deleting its SSH key or pairing. An older APK installed from a PR or local build has a different signer and must be removed before the first tagged install. The APK is for sideloading, not a Play bundle.

The tagged job needs the repository Actions secrets `ANDROID_TEST_KEYSTORE` (base64 of a PKCS#12 keystore with alias `bkpr-phone-test`) and `ANDROID_TEST_STORE_PASSWORD`. Keep a private backup and don't rotate this test key between builds; PR and branch builds don't use it.

## Try the apps in a local Linux emulator

On x86-64 Linux with `/dev/kvm` and X11 or Xwayland, build the emulator APKs in the `mobile-android` shell with `bash gui/android/build-apk.sh x86_64 offline` and `bash gui/android/build-apk.sh x86_64 foreground`. The separate emulator shell uses the official emulator, platform tools and one API 35 x86_64 AOSP image.

After you accept the [Android SDK License Agreement](https://developer.android.com/studio/terms), run from the checkout:

```sh
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-emulator -c bash gui/android/smoke/local-emulator.sh \
  target/gui-android/bkpr-mobile-preview-x86_64-debug.apk target/gui-android/bkpr-mobile-foreground-x86_64-debug.apk
```

The emulator window is interactive. The AVD and its app data are disposable; closing it discards profiles and device keys. The downloaded SDK stays available in Nix. The preview needs no SSH host. Use the separate foreground app to interact with a real session over SSH.

The local and streamed emulators expose a physical keyboard by default. Launch with `BKPR_ANDROID_HARDWARE_KEYBOARD=no` to exercise the touch-only terminal footer instead. This changes the virtual device configuration, not the app or the saved Android IME preference.

For the interactive SSH lab, build its disposable non-root host image with Docker and use this checkout's native pair so the host includes the notification-management helper:

```sh
docker build --build-arg FIXTURE_UID="$(id -u)" --build-arg FIXTURE_GID="$(id -g)" \
  -t bkpr-ssh-fixture:manual - < gui/android/smoke/Dockerfile
pair=$(nix build --accept-flake-config --no-link --print-out-paths \
  .#bkpr.binaries)
```

Append this callback after the two APK arguments in the launcher command:

```sh
-- bash -eu -c 'exec python3 -I gui/transport-smoke/manual_host.py \
  --pair "$1/bin" --adb-port "$ANDROID_ADB_SERVER_PORT" --serial "$ANDROID_SERIAL" \
  --avd bkpr-local' manual "$pair"
```

In **Bkpr Foreground Lab**, open **Manage sessions** and create a device key. The launcher prints the endpoint, account, remote binary path and server public key. Add the remote using those values, switch it on, then enable **foreground-smoke** under it. Go back to **Sessions**, then open **foreground-smoke → Transport fixture**. Choose **Open chat** for the demo transcript, or expand the workspace and select its pane for a private interactive shell. Closing the emulator also stops the private host.

The private host is ready after it seeds 65 unread demo posts in **#desk** through the released Bkpr CLI. Open **#desk** to see the latest posts, then load older history to find **Archived maple note**. To try a live update while chat is open, run the launcher’s printed `docker exec … --append 'New live demo message'` command from another terminal, with your own quoted text. It targets only that disposable container and prints the committed post ID and sequence; it does not mark anything read. If the command fails without a receipt, check the chat before sending again.

Channel chat renders Markdown and shows Report, Question, Reply and other post
metadata. Tap an inline PNG to open the original in a zoomable viewer. PNG
attachment cards show a thumbnail; their preview button expands the original
when available.

**Save file** verifies the original over SSH and saves it without leaving chat.
With notifications enabled, Android shows download progress and keeps a
dismissible notification when the file is ready. Tap it to open the saved
file. If Android needs notification permission, Bkpr asks after the first
save completes. Denying permission doesn't block saving.

The default on Android 10 and newer is **Downloads**. Use **Settings →
Download folder** to choose a different folder once. On Android 8–9, choose a
folder before saving; Bkpr does not request broad storage access.

### Stream the actual emulator to a browser

On x86-64 Linux with read/write access to `/dev/kvm`, the stream launcher runs the same disposable emulator on a private X display, so it doesn't need a host X11 or Xwayland session. It serves noVNC on loopback only. This is the interactive Android app, not the Slint browser preview.

After accepting the same Android SDK terms, run from the checkout:

```sh
stream_dir=$(mktemp -d)
printf 'Stream directory: %s\n' "$stream_dir"
BKPR_STREAM_DIR="$stream_dir" NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-stream -c bash gui/android/smoke/stream-emulator.sh \
  path/to/bkpr-mobile-preview-x86_64-debug.apk
```

Keep the launcher running. Once it is ready, open the URL from `url` in that directory in a standard browser on the same host. Enter the session password from `password` when prompted. To open it in a terminal pane instead, install [KittyBrowser](https://github.com/graiz/kittybrowser) (`kb`) separately; it is not included in the shell. Run this in the desired pane, using the printed directory:

```sh
stream_dir=/path/to/printed/stream/directory
kb "$(cat "$stream_dir/url")"
```

To try the foreground SSH lab over the stream, add the foreground APK as a second argument and append the same optional `--` host callback shown above. Stop the launcher with **Ctrl+C** to shut down the stream and discard the private device, then `rmdir "$stream_dir"` to remove the empty directory. Do not expose the loopback service or share its session password.

### Launch a preconfigured SSH and UnifiedPush lab

Build the `x86_64 foreground` APK as above. Then launch the lab with a matching native `bkpr`/`bkprd` pair from this checkout:

```sh
pair=$(nix build --accept-flake-config --no-link --print-out-paths .#bkpr)
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-lab -c bash gui/android/smoke/stream-emulator.sh \
  --test-lab target/gui-android/bkpr-mobile-foreground-x86_64-debug.apk "$pair/bin"
```

This mode needs KVM and unprivileged user, mount, PID and network namespaces on x86-64 Linux. It installs only the foreground APK and the pinned upstream F-Droid ntfy APK. It creates fresh SSH keys and a test CA, starts private OpenSSH, `bkprd` and HTTPS ntfy, seeds `#desk`, and pairs the foreground app through the real Android flow. The emulator and services have no uplink. Only the password-protected browser stream is exposed on host loopback.

Open the printed stream as above once the launcher says **Android test lab ready**. **Sessions** contains `push-source` → **Push observatory**. For background delivery, go to Android Home, then run `just android-notify` from the checkout. If several labs are running or you set `BKPR_STREAM_DIR`, use `just android-notify DIRECTORY` with the printed stream directory. The receipt confirms the daemon committed attention; check Android's notification shade for delivery. Closing the emulator discards the device, keys and services. Use the plain stream launcher to test first-run setup without preconfiguration.

## Verify on an owned device or emulator

The preview requires Android 8 (API 26) or newer. Select the specific test device and its ABI. In the Nix shell:

```sh
abi=arm64-v8a                       # use x86_64 for an x86-64 emulator
apk="target/gui-android/bkpr-mobile-preview-$abi-debug.apk"
build_tools="$ANDROID_HOME/build-tools/35.0.0"
"$build_tools/apksigner" verify --print-certs "$apk"
"$build_tools/zipalign" -c -P 16 4 "$apk"
"$build_tools/aapt2" dump badging "$apk"
"$build_tools/aapt2" dump permissions "$apk" # no uses-permission entries
unzip -l "$apk" "lib/$abi/libbkpr_mobile_android.so"

adb devices -l
serial=YOUR_TEST_DEVICE_SERIAL
adb -s "$serial" shell getprop ro.product.cpu.abilist
adb -s "$serial" shell getprop ro.build.version.sdk
adb -s "$serial" install -r "$apk"
adb -s "$serial" shell am start -W -n dev.bkpr.preview/dev.bkpr.android.BkprActivity
```

With network disabled on the test device, confirm **Sessions** appears. Open **Workbench**, expand a workspace, then tap a pane. Confirm **Recorded pane · offline**, the prompt glyphs and the Kitty image. Step forward through the recording: look for a sparse text change, scroll, full redraw and image move, replacement and removal. Step back and restart from the frame counter, then use the in-app Back button to return. Rotate the device and reopen the pane: the grid should scale without reflow, and controls should still respond to touch. For launch errors, inspect `adb -s "$serial" logcat -d` for `Bkpr mobile preview` or `AndroidRuntime`.

On Android 14+ with gesture navigation, drag slowly from either system edge on a nested page to reveal the previous page. Reverse and release below the commit threshold: the same pane, scroll position, editor draft or other active content must remain. Complete the gesture to go back once. At **Sessions**, Back belongs to Android (including its back-to-home animation when available). Android 13 and three-button navigation invoke Back without progress; Android 8–12 use the legacy Back key. In the foreground app, while an IME is open, the first Back must hide it without sending or losing the draft; the next Back performs navigation.

On an already launched private `bkpr-local` emulator showing **Sessions**, the isolated offline gesture proof can capture screenshots and receipts without reinstalling. The launcher callback environment must supply `HOME`, `ANDROID_USER_HOME`, `ANDROID_ADB_SERVER_PORT`, `ANDROID_SERIAL`, and `adb` on `PATH`; install Python Pillow and English Tesseract for the controller.

```sh
python3 -I gui/android/smoke/offline.py --installed-predictive-back \
  --serial "$ANDROID_SERIAL" --apk PATH --out NEW_DIR
```

When finished, remove only the preview from the selected test device:

```sh
adb -s "$serial" uninstall dev.bkpr.preview
```

## Foreground SSH lab

`bash gui/android/build-apk.sh x86_64 foreground` builds the connected **bkpr** app, `dev.bkpr`, separately from the offline preview. It uses `INTERNET` for foreground SSH, `POST_NOTIFICATIONS` for notification presentation and UnifiedPush's `WAKE_LOCK` during reception. It remembers enabled remotes and selected sessions, not open terminal views.

The production application ID changed from `dev.bkpr.foreground` to `dev.bkpr`. Android treats this as a separate installation: remove the old app, authorize the new device public key and pair notifications again. Settings and AndroidKeyStore credentials do not transfer between these package sandboxes; old host enrollments are not silently migrated or revoked.

1. **Create device key** generates a non-exportable AndroidKeyStore P-256 SSH identity. The private key never leaves AndroidKeyStore. Forgetting it on the device does not revoke the corresponding line on the server.
2. In **Manage sessions**, add the hostname or IP address and SSH username. SSH defaults to port 22; use `host:port` or `[IPv6]:port` to override it. Saving does not contact the host. **Advanced options** lets you set an absolute path if `bkpr` is not on the remote non-interactive SSH `PATH`, or paste a trusted Ed25519 host public key if you already have it.
3. Switch on the remote. If its host key is not pinned, a dialog shows the fingerprint. Compare it with the one from your server administrator or trusted server console (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`). **Trust and connect** saves that exact key before Bkpr attempts to log in. A later key mismatch is rejected, not offered as a fresh enrollment.
4. Choose which discovered sessions appear on **Sessions**. Open a session card, then **Open chat** or expand a workspace to open a pane. Switching off a remote ends only its foreground visit; confirming deletion also removes its saved configuration. Neither action stops anything on the server or forgets the device key.

If key login is rejected and the trusted server advertises SSH password authentication, Bkpr prompts for your password. The password is never written to disk. Leave **Install this device’s public key for future connections** unchecked to use it only for the current foreground visit. With the box checked, Bkpr adds the public key to the account’s `~/.ssh/authorized_keys` and verifies a fresh key-only login. On key-only servers, or if your host manages access elsewhere, use **Copy public key** and authorize it yourself.

**New workspace** creates a workspace and its first shell on the selected session owner. **New shell** opens an additional shell window in the expanded workspace. Both use the remote session's launch defaults. The catalog renders project, branch, harness and program status only when the daemon reports those facts. If creation is not confirmed, reopen the session to check before trying again.

The terminal reserves a header for Back and the session, workspace and pane names. A physical keyboard sends keys directly. Without one, tap the composer below the grid, edit the line locally, then press Enter or the arrow to send it. Back hides the software keyboard without submitting; the next Back returns to the workspace without disconnecting the host or clearing session selections. The grid uses the packaged Nerd Font at 14 logical pixels, with 9×20 logical-pixel cells rounded up to physical pixels. Its rows and columns come from the remaining drawable area, including changes from rotation or the software keyboard. Opening or focusing the pane claims the normal backend size lease; the last focused eligible client wins unless sizing is pinned. A deliberate pane touch can reclaim it, while geometry updates alone cannot steal it. Temporary focus loss releases sizing and input but keeps a visible watch; backgrounding still pauses it. Clipboard access remains independent. After a lost connection, inspect the pane before retyping anything: keys already delivered cannot be recalled.

Scroll toward the top of a chat to load earlier posts without losing your place. At the bottom the transcript follows incoming posts. Returning to the same channel during a foreground visit restores its history and unsent draft. In a writable channel, **Send** submits a text post to the remote daemon. If the connection breaks before the reply, the app does not automatically retry. Direct agent threads remain read-only. Reading chat does not mark messages read.

Connection cards show a spinner while SSH is working. If first-time host verification fails, the error stays on that remote’s card. Use **Retry** to check its fingerprint again without changing the saved settings.

Leaving the app closes active SSH work. While the app remains in memory, returning keeps the last view and resyncs cached chat or workspace data in the foreground. A clean key-authenticated terminal paused by the lifecycle reopens its exact pane and reacquires its grants; failed watches or unconfirmed input never trigger automatic replay. Password-only visits end when the app is backgrounded; passwords are not reused. After a process restart, enabled remotes are rediscovered using the saved server pin and current device identity. Turning a remote off hides its sessions but keeps their selections. A transient failure gets five foreground retries after 1, 2, 4, 8 and 16 seconds; after that, use **Retry**. A rejected host key or credential stops retries immediately.

The host editor requests literal keyboard input (no automatic capitalization, correction, or completion). A malformed public key is rejected; it is never repaired or accepted as a fingerprint.

### UnifiedPush notifications

Install and configure an external UnifiedPush distributor yourself. The app
does not bundle Firebase or register automatically. In **Sessions → Settings**
(top-right gear), use **Notifications** to opt in on a saved SSH host. Enable
Android notification permission, choose **Pair notifications**, then select
the distributor. Leave **Allowed private CIDRs** blank for public HTTPS; if you
run a private provider, enter only the exact trusted provider networks. All
enrolled remotes use the same explicitly selected distributor. If none is
installed, push is unavailable. Notification delivery has no polling or background SSH fallback.

The host must run a compatible native daemon and a Bkpr executable with the
notification helper. Keep the app in the foreground for encrypted confirmation
over the saved pinned SSH profile. **View paired devices** lists what the host
actually retained and reconciles interrupted pairing or revocation without
replaying a revoke request. **Revoke** stops future delivery through that destination.
Revoke before editing or deleting a saved host if the route should also be
removed from its daemon. A pre-release build's old confirmation is not carried
over to the durable notification store; if the phone is no longer paired,
choose **Pair notifications** again.

While pairing in foreground Settings, Bkpr checks the exact challenge's host
delivery outcome every five seconds until confirmation or expiry. Permanent provider
rejections (including their HTTP status), unavailable diagnostics and expiry stop
the spinner and explain the failure. Distributor registration times out after
thirty seconds. A failed pending device remains visible for explicit revocation;
Bkpr never silently replays enrollment or treats provider acceptance as confirmation.

ntfy may return HTTP 507 before its subscriber connection is ready, even though
Android has already returned the new endpoint. The daemon retries this definite
rejection through its existing bounded outbox without replaying enrollment.
Other connection failures still require diagnostics rather than assumptions
about the phone's network. See the upstream
[subscriber check](https://github.com/binwiederhier/ntfy/blob/main/server/server.go).

An alert displays the session name and a semantic status without opening SSH.
Chat alerts show the message as readable text with native bold, italic and
monospace. Links keep only their label, images and struck text get a short
placeholder, and no message content is fetched or made tappable.
Tapping it opens the workspace list for the original still-running session
without attaching a terminal, sending input or changing Home preferences.
Retired or unverified sessions are reported unavailable. Android permission or
channel settings can prevent display even after pairing; provider acceptance is
not evidence of display.

The foreground builder checks the Maven artifacts in
[`unifiedpush-maven.lock`](unifiedpush-maven.lock), including the maintained
[UnifiedPush Android connector](https://central.sonatype.com/artifact/org.unifiedpush.android/connector/3.3.6),
[commonmark-java](https://github.com/commonmark/commonmark-java) for notification text
and a Kotlin-compatible D8 compiler, before caching them under
`target/gui-android/unifiedpush`. The offline preview does not fetch or package them.

### Emulator exercise

Verify the standalone Android external-link policy on the host JDK with:

```sh
(
  classes=$(mktemp -d)
  trap 'rm -rf -- "$classes"' EXIT
  nix develop .#mobile-android -c bash -eu -c '
    javac --release 8 -d "$1" gui/android/java/dev/bkpr/android/ExternalLinkPolicy.java \
      gui/android/tests/dev/bkpr/android/ExternalLinkPolicyTest.java
    java -cp "$1" dev.bkpr.android.ExternalLinkPolicyTest
  ' _ "$classes"
)
```

The connected exercise in `../transport-smoke/run.py` owns its private daemon, OpenSSH and disposable emulator package. Use its local receipts to verify runtime behavior; a successful ARM64 CI build only verifies packaging.

The connected emulator exercise seeds 65 posts in `#desk`, opens the latest history, loads older posts and checks the daemon’s unread position independently. It also checks that chat does not attach a terminal and that restoring an enabled remote does not reopen a backgrounded pane.

### Backend confirmations

Foreground attached sessions receive Coordinator and channel join requests through one subscription without opening a terminal. **Allow join** gives the requesting session access to earlier posts. **Deny** refuses the join for that session. Back and Escape dismiss a join request locally without recording a refusal. The shared consent dialog binds its buttons and dismissal inputs to the exact displayed request and decision generation. Source retirement synchronously revokes queued decisions before asynchronous teardown; transport rechecks that fence at native dispatch. Held Back, legacy Back releases and repeated Escape cannot dismiss a replacement prompt. Clipboard consent belongs only to the selected live pane; it does not grant sizing or remember permission. Android uses `ClipboardManager` through the existing JNI boundary so plain text/HTML and exact bytes are not reduced to a string-only clipboard API. Unsupported representations remain explicit.

Headless regressions cover queued role decisions retired while awaiting a native stream, synchronous focus revocation, Back gestures that cross prompt changes, dismissal without refusal and cross-kind dialog errors:

```sh
nix develop .#mobile -c cargo test --manifest-path gui/Cargo.toml --workspace prompts::tests
```

After building the native pair and Linux foreground client, the private real-SSH exercise checks Coordinator decisions, a held press across prompt replacement and the exact channel membership after allowing or denying a join:

```sh
nix develop .#mobile -c bash -eu -c '
  unshare --map-current-user --keep-caps --mount --propagation private \
    --net --pid --fork --kill-child=TERM --mount-proc -- \
    python3 -I -B gui/transport-smoke/prompts.py \
      --pair "$PWD/target/debug" \
      --client "$PWD/gui/target/debug/bkpr-foreground-pane" \
      --out "$PWD/target/smoke/consent-native-$(date +%s%N)"
'
```

`gui/transport-smoke/android_prompts.py` additionally drives a fresh API 35 emulator through AndroidKeyStore enrollment, Coordinator and channel join decisions, and real OS clipboard access. It takes `--sdk`, `--pair`, `--apk` and a new `--out` directory under the same private namespace wrapper in `.#mobile-android-lab`. It uses synthetic harness actors, not model services; receipts, screenshots and owned-process cleanup are retained with the result.

### Scrolling measurements

The controlled baseline uses the optimized offline preview at `7bedc9682c04c57248c155fcbd4f283b20ebe1c3`, Slint 1.19.1/Skia OpenGL, and a private Android 15/API 35 x86-64 KVM emulator with SwiftShader, two cores, 2 GiB RAM, 1080×2160 pixels and 420 dpi. Inject eight alternating 1100-pixel drags between `(800, 700)` and `(800, 1800)`, each lasting 700 ms. Compare the workspace fixtures, chat fixture and Android Settings without changing the build profile.

| Surface | Median presentation interval (ms) | P95 interval (ms) |
|---|---:|---:|
| Workspace fixture, 7 cards | 17.07 | 34.39 |
| Workspace fixture, 37 cards | 17.11 | 34.37 |
| Chat fixture | 32.90 | 36.53 |
| Native Android Settings | 16.68 | 17.23 |

These are the last 127 SurfaceFlinger presentations, not complete-gesture averages or touch-to-photon latency. The extra 30 cards contain no panes, so that comparison does not establish performance with dense expanded cards. The emulator does not reproduce the reported phone ordering of cards being slower than chat. The readiness-fenced, six-second 37-card Perfetto capture is dominated by emulator graphics transport/page pinning, not evidence that phone card layout or shadows are the bottleneck. Raw traces, workload metadata, APK hashes and analysis are retained in `target/smoke/mobile-scrolling.LZ6q0c9o/`.

Slint caches blurred shadow images; moving cards still requires alpha compositing, but not a fresh shadow blur per frame. The pinned Android backend already uses Choreographer and forwards historical touch samples. Flickable's child-press forwarding delay is not a drag delay. No shadow, glass, animation or fidelity reduction was made to improve these numbers. Quantifying the phone's additional input latency needs a trace from that device; this emulator's native Slint surface has no app FrameTimeline tokens.

#### Expanded pane density

A follow-up at `7708ea00616e05e4f202e705bfe030f80dc9dedf` uses the same release profile, renderer, emulator geometry and eight-drag workload. Both workload APKs seed all seven cards expanded; the sparse model has the original 16 panes, while the dense model has 24 panes per card, 168 total. No styling changes are made. A final sparse run checks ordering effects.

| Expanded workload | Median interval (ms) | P95 interval (ms) | Maximum interval (ms) |
|---|---:|---:|---:|
| 16 panes | 16.75 | 33.72 | 50.45 |
| 168 panes | 16.73 | 33.36 | 36.77 |
| 16 panes, repeated | 16.70 | 33.36 | 51.15 |

SurfaceFlinger history is sampled after each gesture and deduplicated without a ring overrun. Each interval's two presentations must fall inside the same Perfetto-marked drag, excluding only inter-gesture idle time; 305, 311 and 314 intervals remain respectively. This is presentation cadence, not touch-to-photon latency.

The Android main thread consumes approximately 92% of one CPU during every run. CPU leaf samples are dominated by `goldfish_pipe_read_write` and page pinning in both workloads. The dense test does not expose a density-related regression on this emulator; it does not rule one out on a phone or with live model updates. Expanded panes are eager, but collapsed pane delegates are already removed. There is no measured justification here for a virtualization rewrite or reduced visual fidelity.

The temporary fixture changes were reverted. Matched APKs, fixture sources, controllers, immutable content-ready screenshots, complete traces, per-gesture histories, CPU samples and analysis are retained under `target/smoke/mobile206-dense/`. Both owned emulator/ADB processes exited with no survivors. The phone's reported slowdown and input latency still require a trace from that device.
