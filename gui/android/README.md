# Android host

The Android side of the official app, `dev.bkpr`: its Java and resources, APK packaging, signing, emulators and the UnifiedPush archives. [`gui/rune`](../rune/README.md) has the app itself, its build commands and the device checks.

## Build

Follow [Running it](../rune/README.md#running-it) to enter `.#mobile-rune`, fetch the pinned inputs and build the widget library, then:

```sh
gui/rune/build-apk.sh arm64-v8a debug official   # x86_64 for an emulator
```

The build needs a licensed Android SDK with platform **37.0**, build-tools **35.0.0** and the exact NDK in [`nix/mobile-ndk.json`](../../nix/mobile-ndk.json). This is the compile SDK; the app still runs on Android 8 (API 26) and later. The shell supplies the pinned Nix SDK once you accept Google's SDK terms with `NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1`. To use your own SDK instead, leave that variable unset, enter the shell without `--impure` and set `ANDROID_HOME` to the SDK's root, and `BKPR_ANDROID_NDK` if the NDK is elsewhere.

Debug APKs are signed with the private key in `target/gui-android/`. Keep it to reinstall with `adb install -r`; do not share it. The build does not install or launch the app.

The **Android APKs** GitHub Actions workflow builds and verifies the ARM64 app and retains its debug APK for three days. It does not run an emulator or upload to Play. Ordinary PRs and pushes to `main` call it from **Build, cache and publish**; it also supports manual dispatch.

The tagged build compiles the app in release mode, signs it with the existing phone-test identity and attaches `bkpr-mobile-phone-test-arm64-v8a-<tag>.apk` (for example, `bkpr-mobile-phone-test-arm64-v8a-v0.13.2.apk`) to the GitHub Release after the build gates pass. The release tag in each asset's filename keeps downloads from different versions separate; internal CI artifact names stay unchanged. Tagged builds are optimized and non-debuggable; PR and manual builds remain debug packages. Subsequent tagged APKs can update the app without deleting its SSH key or pairing. An older APK installed from a PR or local build has a different signer and must be removed before the first tagged install. The APK is for sideloading, not a Play bundle.

The tagged job needs the repository Actions secrets `ANDROID_TEST_KEYSTORE` (base64 of a PKCS#12 keystore with alias `bkpr-phone-test`) and `ANDROID_TEST_STORE_PASSWORD`. Keep a private backup and don't rotate this test key between builds; PR and branch builds don't use it.

## Try the app in a local Linux emulator

This needs x86-64 Linux with `/dev/kvm` and X11 or Xwayland, and an `x86_64` debug APK. The separate emulator shell uses the official emulator, platform tools and one API 35 x86_64 AOSP image.

After you accept the [Android SDK License Agreement](https://developer.android.com/studio/terms), run from the checkout:

```sh
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-emulator -c bash gui/android/smoke/local-emulator.sh \
  target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk
```

The emulator window is interactive. The AVD and its app data are disposable; closing it discards profiles and device keys. The downloaded SDK stays available in Nix.

The local and streamed emulators expose a physical keyboard by default. Launch with `BKPR_ANDROID_HARDWARE_KEYBOARD=no` to exercise the touch-only terminal footer instead. This changes the virtual device configuration, not the app or the saved Android IME preference.

For the interactive SSH lab, build its disposable non-root host image with Docker and use this checkout's native pair so the host includes the notification-management helper:

```sh
docker build --build-arg FIXTURE_UID="$(id -u)" --build-arg FIXTURE_GID="$(id -g)" \
  -t bkpr-ssh-fixture:manual - < gui/android/smoke/Dockerfile
pair=$(nix build --accept-flake-config --no-link --print-out-paths \
  .#bkpr.binaries)
```

Append this callback after the APK argument in the launcher command:

```sh
-- bash -eu -c 'exec python3 -I gui/transport-smoke/manual_host.py \
  --pair "$1/bin" --adb-port "$ANDROID_ADB_SERVER_PORT" --serial "$ANDROID_SERIAL" \
  --avd bkpr-local' manual "$pair"
```

In **bkpr**, open **Manage sessions** and create a device key. The launcher prints the endpoint, account, remote binary path and server public key. Add the remote using those values, switch it on, then enable **foreground-smoke** under it. Go back to **Sessions**, then open **foreground-smoke → Transport fixture**. Choose **Open chat** for the demo transcript, or expand the workspace and select its pane for a private interactive shell. Closing the emulator also stops the private host.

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

On x86-64 Linux with read/write access to `/dev/kvm`, the stream launcher runs the same disposable emulator on a private X display, so it doesn't need a host X11 or Xwayland session. It serves noVNC on loopback only.

After accepting the same Android SDK terms, run from the checkout:

```sh
stream_dir=$(mktemp -d)
printf 'Stream directory: %s\n' "$stream_dir"
BKPR_STREAM_DIR="$stream_dir" NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-stream -c bash gui/android/smoke/stream-emulator.sh \
  target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk
```

Keep the launcher running. Once it is ready, open the URL from `url` in that directory in a standard browser on the same host. Enter the session password from `password` when prompted. To open it in a terminal pane instead, install [KittyBrowser](https://github.com/graiz/kittybrowser) (`kb`) separately; it is not included in the shell. Run this in the desired pane, using the printed directory:

```sh
stream_dir=/path/to/printed/stream/directory
kb "$(cat "$stream_dir/url")"
```

To try the SSH lab over the stream, append the same optional `--` host callback shown above. Stop the launcher with **Ctrl+C** to shut down the stream and discard the private device, then `rmdir "$stream_dir"` to remove the empty directory. Do not expose the loopback service or share its session password.

### Launch a preconfigured SSH and UnifiedPush lab

Launch the lab with a matching native `bkpr`/`bkprd` pair from this checkout:

```sh
pair=$(nix build --accept-flake-config --no-link --print-out-paths .#bkpr)
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-lab -c bash gui/android/smoke/stream-emulator.sh \
  --test-lab target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk "$pair/bin"
```

This mode needs KVM and unprivileged user, mount, PID and network namespaces on x86-64 Linux. It installs only the app and the pinned upstream F-Droid ntfy APK. It creates fresh SSH keys and a test CA, starts private OpenSSH, `bkprd` and HTTPS ntfy, seeds `#desk`, and pairs the app through the real Android flow. The emulator and services have no uplink. Only the password-protected browser stream is exposed on host loopback.

Open the printed stream as above once the launcher says **Android test lab ready**. **Sessions** contains `push-source` → **Push observatory**. For background delivery, go to Android Home, then run `just android-notify` from the checkout. If several labs are running or you set `BKPR_STREAM_DIR`, use `just android-notify DIRECTORY` with the printed stream directory. The receipt confirms the daemon committed attention; check Android's notification shade for delivery. Closing the emulator discards the device, keys and services. Use the plain stream launcher to test first-run setup without preconfiguration.

## Back

On Android 14+ with gesture navigation, a slow drag from either system edge on a nested page reveals the previous page. Releasing below the commit threshold keeps the same page, scroll position and draft; completing the gesture goes back once. At **Sessions**, Back belongs to Android (including its back-to-home animation when available). Android 13 and three-button navigation invoke Back without progress; Android 8–12 use the legacy Back key. While an IME is open, the first Back must hide it without sending or losing the draft; the next Back performs navigation.

## SSH and enrollment

`dev.bkpr` uses `INTERNET` for foreground SSH, `POST_NOTIFICATIONS` for notification presentation and UnifiedPush's `WAKE_LOCK` during reception. It remembers enabled remotes and selected sessions, not open terminal views.

1. **Create device key** generates a non-exportable AndroidKeyStore P-256 SSH identity. The private key never leaves AndroidKeyStore. Forgetting it on the device does not revoke the corresponding line on the server.
2. In **Manage sessions**, add the hostname or IP address and SSH username. SSH defaults to port 22; use `host:port` or `[IPv6]:port` to override it. Saving does not contact the host. **Advanced options** lets you set an absolute path if `bkpr` is not on the remote non-interactive SSH `PATH`, or paste a trusted Ed25519 host public key if you already have it.
3. Switch on the remote. If its host key is not pinned, a dialog shows the fingerprint. Compare it with the one from your server administrator or trusted server console (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`). **Trust and connect** saves that exact key before Bkpr attempts to log in. A later key mismatch is rejected, not offered as a fresh enrollment.
4. Choose which discovered sessions appear on **Sessions**. Open a session card, then **Open chat** or expand a workspace to open a pane. Switching off a remote ends only its foreground visit; confirming deletion also removes its saved configuration. Neither action stops anything on the server or forgets the device key.

If key login is rejected and the trusted server advertises SSH password authentication, Bkpr prompts for your password. The password is never written to disk. Leave **Install this device’s public key for future connections** unchecked to use it only for the current foreground visit. With the box checked, Bkpr adds the public key to the account’s `~/.ssh/authorized_keys` and verifies a fresh key-only login. On key-only servers, or if your host manages access elsewhere, use **Copy public key** and authorize it yourself.

**New workspace** creates a workspace and its first shell on the selected session owner. **New shell** opens an additional shell window in the expanded workspace. Both use the remote session's launch defaults. The catalog renders project, branch, harness and program status only when the daemon reports those facts. If creation is not confirmed, reopen the session to check before trying again.

The terminal reserves a header for Back and the session, workspace and pane names. A physical keyboard sends keys directly. Without one, tap the composer below the grid, edit the line locally, then press Enter or the arrow to send it. Back hides the software keyboard without submitting; the next Back returns to the workspace without disconnecting the host or clearing session selections. The grid uses the packaged Nerd Font at 14 logical pixels, with 9×20 logical-pixel cells rounded up to physical pixels. Its rows and columns come from the remaining drawable area, including changes from rotation or the software keyboard. Opening or focusing the pane claims the normal backend size lease; the last focused eligible client wins unless sizing is pinned. A deliberate pane touch can reclaim it, while geometry updates alone cannot steal it. Opening the notification shade keeps the watch, its input and its sizing; leaving the app ends the watch with its input and sizing. Clipboard access remains independent. After a lost connection, inspect the pane before retyping anything: keys already delivered cannot be recalled.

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

`fetch-maven.sh` checks the Maven artifacts in
[`unifiedpush-maven.lock`](unifiedpush-maven.lock), including the maintained
[UnifiedPush Android connector](https://central.sonatype.com/artifact/org.unifiedpush.android/connector/3.3.6),
[commonmark-java](https://github.com/commonmark/commonmark-java) for notification text
and a Kotlin-compatible D8 compiler, before caching them under
`target/gui-android/unifiedpush`.

### Backend confirmations

Foreground attached sessions receive Coordinator and channel join requests through one subscription without opening a terminal. **Allow join** gives the requesting session access to earlier posts. **Deny** refuses the join for that session. Back and Escape set a join request aside without refusing it, until the app leaves the foreground. The shared consent dialog binds its buttons and dismissal inputs to the exact displayed request and decision generation. Source retirement synchronously revokes queued decisions before asynchronous teardown; transport rechecks that fence at native dispatch. Held Back, legacy Back releases and repeated Escape cannot dismiss a replacement prompt. Clipboard consent belongs only to the selected live pane; it does not grant sizing or remember permission. Android uses `ClipboardManager` through the existing JNI boundary so plain text/HTML and exact bytes are not reduced to a string-only clipboard API. Unsupported representations remain explicit.

The [device checks](../rune/README.md#updating-the-slint-app) drive role and channel join consent, clipboard decisions and the rest of the app on a private emulator.
