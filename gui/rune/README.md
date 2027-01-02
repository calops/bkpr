# Bkpr mobile client

The Android app, `dev.bkpr`, drawn with [Rune](https://github.com/anomalyco/rune). It replaces the Slint app of the releases up to v0.23.0 and updates it in place. Rune needs its own Cargo workspace.

It uses `bkpr-foreground-transport` (`gui/transport`) and `bkpr-protocol`: pinned SSH host key, explicit identity, fixed `bkpr list` / `bkpr __remote-helper --stdio` commands, capacity-one scene delivery with projection receipts, explicit input grants and single-dispatch channel posts. It has no protocol, service or authority path of its own.

## What it does

The app keeps the pages, flow, labels, palette, glass controls and states of the Slint app.

| Page | What it shows |
| --- | --- |
| Home | Session cards from every enabled remote, each with its live workspace summaries and a shortcut to each workspace's Chat; Settings glass button; floating **Manage sessions** pill. |
| Manage sessions | Device key panel (AndroidKeyStore P-256 on Android, `--identity` file on desktop: create, copy, reload, forget with confirmation); remote cards with connect switch, status, Sign in/Retry, edit, delete with confirmation and per-session attach toggles; floating **Add remote**. |
| Remote profile | Address, SSH username, advanced binary path and optional pasted Ed25519 host key; replace confirmation. |
| Verify / password dialogs | Unpinned remotes are probed (`discover_host_key`) and the fingerprint is shown; the pin is stored only after **Trust and connect**. A refused device key opens the password dialog. Installing the key (`enroll_ssh_key`) is off until ticked; the password is never stored. |
| Workspaces | Usage card (`WatchUsage`), workspace cards with project tint, status and expandable pane rows. Each row shows the Git branch (or window name) and the model beside the harness logo when known. **Open chat**, **New shell** and **New agent**; floating **New workspace** page. |
| Pane | Breadcrumb, live terminal well (canonical scene projected to a Rune grid; viewport reported from layout), hardware keys, line composer, explicit input state. |
| Chat | The current channel in a pill between two buttons: Members (left) and Channels (right, last visited first). Either list floats at its side above the composer and also follows a sideways swipe. Picking a member mentions them in the draft, in the color of their name, as mentions show in posts. Tinted user posts, colored agent names and known harness icons, Coordinator badges, addressed recipients, Markdown, intents/tags, reply sources, attachments with thumbnail preview and save, [chat widgets](../../docs/reference.md) (on Linux with a `bkpr-widget-host` beside the program), upload with draft chips, older-history paging, jump to latest, post receipts. |
| Settings, approvals | **Appearance**: a Glass effects switch (off makes every glass surface solid: no blur, no transparency, but still its shadow) and sliders for blur radius and tint opacity, applied live and saved to `appearance.json` in the app's private files (desktop: `--appearance PATH`); download destination and notifications status; workspace Coordinator consent dialog. On Android, glass needs Android 17: before it every glass surface is solid and Settings says so instead of offering the controls, and the stored preference is kept. |

Motion has two paces (feedback 240 ms, navigation 300 ms, cubic(0.22, 0.80, 0.18, 1)): pages grow in from 0.9 scale and recede on back, dialogs rise with a fading scrim, toasts rise, reveals drop down, chevrons rotate and switches slide. In the chat's lists each pill moves for 500 ms, starting 40 ms after its neighbour. The top pill leads both opening and dismissal. Only visible rows count. A swipe or Back moves the wave by hand and it continues at the speed of release, leaving the keyboard as it was. Rune honours the system reduce-motion setting; idle pages schedule no frames. Every page scrolls by touch and wheel.

Sessions and Workspaces keep the last successful lists in place while they refresh. During a reconnect, the header marks the retained lists as offline, even while you scroll. You can still browse them, but opening panes or chats and creating workspaces, shells or agents need a verified connection.

**New agent** checks the selected session's host for managed harnesses supported by this client. Choose one to open its native pane in that workspace. An older host needs an update; an empty list means none are available to this client. Closing the picker cancels the list request and stops auto-opening the pane, but does not cancel a launch already requested. If the result is unconfirmed, reopen the session and check its panes before trying again. The app never substitutes a harness or resends a launch.

Notifications, clipboard consent and downloads use the shared Android host code (`gui/android/java`, `bkpr-android-host`, `bkpr-mobile-core`): UnifiedPush pairing and taps, OSC 52 consent in panes, the saved download folder and completion notifications. Tapped alerts show a centered progress indicator until the destination is ready. They open directly on the workspace or message, and Back follows that destination's normal hierarchy.

On Android, a chat web link opens in the app that Android selects for it. If that is a browser, it shows the page in a Custom Tab over Bkpr, or opens normally when it doesn't support them. Back returns to the chat. Bkpr pauses meanwhile: key-authenticated visits keep their draft, but password-only visits end.

### Differences from the Slint app

Deliberate:

- What a page scrolls passes under the status bar and a navigation bar at the bottom, and fades into the page's colour there. Slint cuts it off at the bars. Buttons, the composer and content scrolled to either end stay clear of them.
  - Beside a navigation bar on the left or right, as in landscape with three buttons, the page keeps to the room next to it.
  - The remote profile's heading stays below the status bar, and its form scrolls under the heading's edge instead.
  - With less than 160 points between the bars, or above the keyboard, the page ends at the bars, so that the focused field is never under one.
- The device key wraps, and text uses real monospace and italic faces.
- The chat and pane headers show the session name before the workspace.
- Chat messages follow the system text size. Older hosts still show messages, but may not have a harness mark for the sender.
- Members load alongside the transcript, so opening the list can show names immediately. On hosts without live membership updates, opening the list also refreshes it. Direct conversations have no member picker.
- Members shows each agent’s current model when available. The model beside a post’s author is the one reported when they posted, even if they’ve switched since.
- `Addressed:` lists the recipients recorded on a post, including on backend events. It uses a name recorded with the post when available; otherwise it uses the exact channel member's name or their ID.
- Status pills wrap instead of running off the screen.
- A page scrolls from anywhere across its width, not only over its column.
- Open quota details close when their exact accounts change. Slint moves them to a tile with the same label.
- A role decision interrupted by backgrounding is reported as unconfirmed. Slint drops it silently.
- Pulling down the notification shade doesn't pause Rune's work outside panes.
- Floating surfaces and the toast keep their shadow with glass off. Slint drops it.
- When a pane refuses a key because too many are waiting, nothing typed after it is sent until the user checks the line and presses Continue, even after leaving the pane or pausing. The refused key is not sent again.
- A terminal line belongs to the pane it was typed for. One that was refused returns to that editor. If something newer is typed there, or its delivery is not confirmed, it stays above the editor with a label such as "Not sent" or "Delivery unknown", to be swapped with the typed text or discarded. Another line waits until then. Nothing is sent again by itself. Slint clears the line once it is queued. Lines are held only in memory, for at most 16 panes; past that, a new pane gets its editor once the user discards the oldest text.

Defects of the Slint app that are not copied: overline drawn as strikethrough, the missing message in the role dialog, scrims that stop at the system bars, a block caret that hides its character, the page lost on a theme change, and the composer hidden behind the keyboard when Android reports a doubled top inset.

Known limits:

- Kitty graphics aren't drawn in panes. The Slint app didn't request them either, so this isn't a regression.
- On Android 17 and later, floating controls share one blurred view of the page. Channels and Members use solid pills so the gaps stay sharp and even long lists leave the header and composer blurred. Opening usage details blurs the whole workspace page once, including its floating controls.
- While Android has blur turned off, for example to save power, glass is solid and Settings says why. If the phone repeatedly fails to draw the controls over the blur, they stay solid until Android recreates the view. Neither case changes your saved preference.
- Emulator frame times describe the guest compositor, not how smoothly the app scrolls on a phone.

## Running it

All commands from the repository root. The shell adds Rust 1.99 (Rune's manifests do not parse with the repository's Cargo 1.96), Kotlin and the pinned SDK/NDK.

```sh
export NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1
nix develop --impure .#mobile-rune
gui/rune/prepare.sh                                   # once, and after a pin or lock changes; needs network
cd gui/rune && export CARGO_TARGET_DIR=../../target/gui-rune

../check.sh                                          # formatting, Clippy and every test, as CI runs them
cargo test -j8                                       # model, projection, tap, glass, motion and scroll tests
cargo clippy -j8 --all-targets -- -D warnings
cargo run -j8 --bin bkpr-rune                         # windowed offline demo
cargo run -j8 --bin bkpr-rune -- --snap ../../target/smoke/rune/scenes/chat.png --scene chat
#   scenes (`--list-scenes`): home manage profile settings verify password workspaces
#   new-workspace pane chat chat-editorial chat-recipients chat-attachments chat-channels
#   chat-many-channels chat-members chat-mention chat-swipe
#   chat-questions chat-question-filled chat-questions-settled chat-question-lost
#   chat-questions-channels chat-widgets settings-solid chat-solid; add `--theme light` for light mode
cargo run -j8 --release --bin bkpr-rune -- --perf ../../target/smoke/rune/perf.json
#   headless GPU frame times at default (4 pt) and minimum (1 pt) blur and with glass off
cargo test -j8 --lib blur_diagnostics -- --ignored --nocapture
#   Rune's blur batch plan and pyramid passes while scrolling and typing; set BLUR to override
cargo run -j8 --bin bkpr-rune -- --config endpoint.json --pin host.pub --identity id_ed25519
cargo run -j8 --bin bkpr-rune -- --hosts hosts.json --identity id_ed25519   # add hosts in the app
```

Live end-to-end smoke against a private daemon (needs the native pair from `just build`):

```sh
python3 -I gui/rune/smoke/live.py --pair target/debug \
  --client target/gui-rune/debug/bkpr-rune --sshd "$(command -v sshd)" --out target/smoke/rune/live
```

It reuses `gui/transport-smoke`'s fixture (private bkprd/HOME/XDG, real OpenSSH in a user namespace with a forced-command allowlist, owned-process cleanup) and runs the client headlessly with `--drive`, tapping the same controls a user would: Manage sessions, connect the remote, attach the session, back to Home, open the session card, expand the workspace, open the pane until its marker appears, submit a line until the PTY echoes it, back, Open chat, post. `--setup-flow` first adds the remote through the profile form and the Verify dialog. `--usage` instead has a made-up agent report made-up quotas through the real capture commands, and checks that the quota details show them, then a changed report, and nothing once the agent ends. `--lifecycle` instead checks what the app does when the attached session restarts (usage follows the new runtime), when it is stopped (its card says why) and when the server's host key changes (the remote is retired and stays disconnected). `--widgets` instead posts a chat widget, then runs it, hides it, fills the screen with it and ends it in every way, and checks its program each time by process ID, start time and CPU time; it also needs `--widget-host` (a built `bkpr-widget-host`) and `--seeder` (the `channel_file_fixture` example of `bkpr-client`). `--widget-still SCRIPT` takes the same two and only runs and captures that widget, on a screen of `--width` points at `--scale`. Captures, the client receipt and `acceptance.json` land in `--out`.

Android, where the library that runs chat widgets comes first. It has a shell of its own, so run its commands outside `.#mobile-rune`, with the same variables:

```sh
host=experiments/psychoscript-widget/android
nix develop --impure .#mobile-widget-host -c $host/prepare.sh             # once, and after a lock changes; needs network
nix develop --impure .#mobile-widget-host -c $host/build.sh x86_64 debug  # the APK's ABI and profile
```

```sh
gui/rune/build-apk.sh x86_64 debug official   # or arm64-v8a; `release` is optimized and unsigned
gui/rune/smoke/verify-apk.sh target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk x86_64 debug official local
```

### Reproducing a build

`prepare.sh` is the only step that needs the network, besides the widget library's own. It fetches Rune's pinned commit, applies the patches in `rune-sdk/`, and downloads the locked crates and Android archives. The result goes to `target/rune-sdk/source`, which `Cargo.toml` uses in place of the upstream repository. `build-apk.sh` then works offline and stops if the Rune source, an Android archive, or the SDK or NDK version differs from its pin.

**Limit:** Cargo checks a crate's hash when it downloads it, not when it builds. Edits to crates already unpacked in `~/.cargo` aren't noticed.

A local build has a **green launcher bee**, debug or release, so it can't be mistaken for another build. CI uses the same script with `ci` as the fourth argument, which keeps the usual yellow bee:

```sh
gui/rune/build-apk.sh arm64-v8a release official ci
gui/rune/smoke/verify-apk.sh target/gui-rune/android/bkpr-mobile-ci-arm64-v8a-release-unsigned.apk \
  arm64-v8a release official ci
```

The **Android APKs** workflow builds the debug app for pull requests, `main` and manual runs, without secrets, and keeps it for three days. A manual run on a branch with `unsigned-release` builds and verifies the release app instead, reports its size and hash, and keeps no APK. For a release tag it builds the release app, signs it with the key of all earlier releases, and `smoke/verify-signed.sh` checks the certificate and that signing changed no file. [The Android README](../android/README.md) describes that key.

The official app's version comes from the root `Cargo.toml`: Bkpr 1.23.4 has version code 1023004, and so do its prereleases. A release tag must name that version. The Slint releases all had code 1. Android refuses a lower code, so an installed Rune release can't go back to one of them, or to an older Rune release, without being uninstalled, which deletes its SSH key and saved hosts. Undo a bad release with a newer one.

The `experiment` variant, `dev.bkpr.rune.experiment`, installs beside the official app. CI doesn't build it.

The preview shows Rune's submitted frames per second in the top right. A frame drawing both the page and the glass counts once. `idle` means the app isn't drawing continuously. This isn't the screen refresh rate or proof of display. Turn it off in **Settings → Appearance → FPS counter**.

Every APK contains the library that runs chat widgets, each in an isolated service process. It has its own Rust version and lock file, so [build it first](#running-it), for the same ABI and profile. `build-apk.sh` refuses one that doesn't match the checkout. Nothing limits the native memory of those processes yet ([#371](https://github.com/calops/bkpr/issues/371)).

Any checkout builds from the same pinned inputs. For a byte-for-byte comparison, use the same unsigned build mode, pinned tools and absolute checkout, target and toolchain paths: Cargo can derive symbol hashes from dependency paths outside the workspace, even with path remapping. A local and a CI build always differ, at least in the launcher bee.

To change the modifications, edit the patches, update `rune-sdk/RUNE-MODIFICATIONS.txt` (it ships in the APK) and the expected tree in `rune-sdk/source.sh`, then move `target/rune-sdk/source` away and run `prepare.sh`.

### Updating the green phone preview

Keep the last signed APK and its private preview keystore outside the checkout. The green bee alone doesn't identify the app: local builds of `dev.bkpr` have one too. Use `dev.bkpr.rune.experiment` and **never the official signing key**.

The experiment version code in `variant.sh` must be higher than the last distributed preview's, even if it came from another branch. All green previews of this package share one sequence.

From the repository root, set `PREVIOUS`, `KEYSTORE` and `ALIAS` to the last signed preview APK, its keystore path and key alias. Build both libraries in release mode. Only the two preparation steps need the network.

```sh
export CARGO_TARGET_DIR="$PWD/target/gui-rune"
host=experiments/psychoscript-widget/android
nix develop --impure .#mobile-widget-host -c bash "$host/prepare.sh"
nix develop --impure .#mobile-rune -c gui/rune/prepare.sh
nix develop --impure --offline .#mobile-widget-host -c bash "$host/build.sh" arm64-v8a release
nix develop --impure --offline .#mobile-rune -c gui/rune/build-apk.sh arm64-v8a release experiment local
nix develop --impure --offline .#mobile-rune -c gui/rune/sign-preview.sh "$PREVIOUS" \
  "$CARGO_TARGET_DIR/android/bkpr-rune-local-arm64-v8a-release-unsigned.apk" \
  "$KEYSTORE" "$ALIAS" bkpr-green-update.apk
```

Sign in the same checkout with the same Cargo target directory. Before asking for the password, the signer checks the previous signature, package, increasing version code and unsigned APK. It compares both packaged libraries with the ARM64 release outputs. Disabling Android debugging alone doesn't make a debug build fast.

Use the same password for the store and key. The signer refuses another key or an existing output. It checks the signature, alignment and unchanged APK files, writes the update and prints its hash. Keep the Git revision and both APK hashes with the build.

To test the signer without a preview key, run `bash gui/rune/smoke/preview-update.sh "$PREVIOUS" "$DEBUG_APK"` in the Rune shell after the release build. Use an ARM64 debug APK from the same sources. The smoke signs a private copy with a throwaway key and checks that replacing either library with its debug build blocks the update.

Install the result **as an update**, not after uninstalling. A new debug key won't work. If the original key is missing, recover it from a private backup; uninstalling deletes the phone's SSH key and saved hosts.

### Updating the Slint app

Android accepts the official app over an installed Slint app only if both are signed with the same key. For `--upgrade-from`, use a debuggable x86_64 Slint APK (for example one built from v0.23.0 in a separate checkout) signed with the same throwaway key as the Rune APK. The smoke checks both APKs' native libraries, the APK hash Android runs before and after, and that the version code increases without reinstalling. The debug upgrade does not verify the release signature.

These drive the official app on a private emulator inside `nix develop --impure .#mobile-android-lab` (requires `/dev/kvm`):

| Script (`gui/transport-smoke/`) | Covers |
| --- | --- |
| `android_agents.py [--older-host]` | On API 35 over real SSH: a stale Claude selection is refused, then the host's list goes empty and is restored; a new launch has a managed binding and the app opens its exact pane. `--older-host` takes an older `--pair` and checks that the app asks the user to update Bkpr on that host. |
| `android_chat.py [--shells-only\|--held-keys-only\|--history-only]` | Posts, a lost receipt (one dispatch, no replay), an exact unsent draft after Home and resume, older posts that arrive while the first one shown is read at the very top, New shell, New workspace, held hardware keys, terminal echo before and after a cut connection |
| `android_files.py [--jump-only\|--row-only\|--captions-only]` | Sentence capitals from the on-screen keyboard and the attachment picker. With no flags, it chooses a download folder and saves into it (`save-only`); `--jump-only` and `--row-only` check chat attachment rows and the jump control instead. `--captions-only` also picks a picture, then taps both captions in the post: the picture must show in its preview and the other file be saved. |
| `android_fixes.py [--api 29] [--documents APK] [--only STAGE]` | Launcher re-entry and Back, recovery of the device key's public export, attachments across a replaced activity, a refused edit and attached files in a short landscape window, terminal lines kept after a lost receipt or a pause, and the list's place. The two attachment stages need the document provider that `gui/transport-smoke/documents/build.sh OUT.apk` builds in `.#mobile-rune`. API 35 also opens Bkpr from its icon, because Android 13 and later only keep an activity after Back when the home screen started it. API 29 has its own two stages: the launcher, also with a folder picker left open, and key recovery that asks first. |
| `android_motion.py [--night]` | With Android's animations on: a Back gesture held, cancelled and committed over the workspaces and the chat, and the jump circle, each ending on exactly the picture it should. The same with them off, where pages must not move. |
| `android_web_links.py --link-app APK [--api 29 \| --image-dir IMAGE]` | Taps links in a chat with an unsent draft: a private loopback page in the browser, a link of an installed fixture app, and one that nothing can open. Back must return to the same draft. Chrome must show a Custom Tab in Bkpr's task. |
| `android_images.py` | A posted PNG drawn inside its message, opened full screen and back; an outside address is never fetched. `--pair` also needs the `channel_file_fixture` example. |
| `android_keyboard.py [--api 29]` | Chat and pane drafts directly above the on-screen keyboard: open, type, hide, rotate, and a long pane command that wraps. Run it on API 35 and [on API 29](#testing-an-older-android); no older image is tested. With `--switch-keyboards DIR` on both, it also switches between two keyboard apps, directly and from Android's picker, in the chat, a pane line and an SSH password. In the first two it leaves an unfinished word open as it switches. Read `discarded_connection` in the receipt's `keyboard_switch`: `not reached` means that Android never made the extra input connection that it discards, so the run does not show that typing survives that. `keyboards/build.sh DIR` builds them in `.#mobile-rune`. |
| `android_questions.py` | An agent's question forms, answered by the app and by the official CLI as a second client: the button reaches a form on an older page, words typed on the on-screen keyboard, the message draft kept, the line about an answer, a dismissal elsewhere and Answer anyway, a lost receipt (one dispatch), a withdrawal, a choice kept in the background, a double tap on Answer anyway (also on a narrow screen with large text), and an agent that ended, with nothing over the form's buttons. `--pair` must support questions. |
| `android_resume.py [--gpu swiftshader] [--small-screen]` | Coming back to the app: an open workspace list that catches up, a pane tapped before its remote is back, a workspace read that fails after the chat was opened, and a visit password asked for again |
| `android_overflow.py` | A burst of keys while the daemon is stopped: the first refused key stops the terminal, also after leaving and reopening it, until Continue is pressed. Another terminal still takes input and nothing is replayed. Enter held across the refusal is checked only by the unit tests. |
| `push.py --ssh-only` | Host verification, password sign-in and optional key installation |
| `android_glass.py --api 37.2 --image-dir IMAGE --region-trace RuneView.setBlurRegions --draw-trace` | Use a debug APK and the Google APIs x86_64 image directory. Checks moving Chat under stationary glass, Jump, retained buffers, Back, rotation, usage details and the same Chat with glass off. Add `--interaction-probes` for the composer, selection and sparse terminal output. |
| `android_glass.py --api 35 --gpu lavapipe` | Solid controls over moving Chat, Back, rotation and the Android 17 explanation in Settings instead of glass controls. |
| `android_prompts.py [--api 29] [--upgrade-from APK] [--background-only\|--role-only\|--upgrade-only] [--small-screen]` | A refused and an approved Coordinator request, clipboard consent, a notification shade that leaves the pane watched, automatic pane resume with a fresh watch and one typed echo, and a deleted remote that leaves the device key. `--upgrade-from APK --upgrade-only` checks just the in-place update from Slint: the device key, pinned hosts, glass preference and selected download folder survive, even when the new app can't offer blur. `--role-only` checks only that finger taps refuse and approve a Coordinator: run it on API 29 as well as 35, whose event times differ. `--small-screen` keeps the layout but draws 720 x 1440 pixels at 280 dpi, for an emulator without a GPU that takes too long to draw a clipboard dialog at 1080 x 2160. Such a run is never a full one: it does not show that a dialog can be answered within its five seconds at the usual size or on a phone. With `--upgrade-from`, the Slint app keeps the usual screen and Rune starts on the small one. `display` in the receipt has the measured size, density and animation speed, and `display_before_upgrade` has those of the Slint part. |
| `push.py [--upgrade-from APK]` | Pairing, background delivery, tap routing and revocation; with an upgrade, on a pairing made by the older app |
| `download.py --permission allow\|deny [--mime TYPE]` | Saving, completion notifications and opening the file |

Run `android_agents.py`, `android_prompts.py`, `android_chat.py`, `android_files.py`, `android_fixes.py`, `android_glass.py`, `android_images.py`, `android_keyboard.py`, `android_motion.py`, `android_overflow.py`, `android_questions.py` and `android_resume.py` under the namespace wrapper below (`--kill-child=KILL` also stops PID 1 on forced teardown). Use their respective flags alongside `--sdk`, `--pair`, `--apk` and a new `--out`. `push.py` and `download.py` create their own namespaces. Injected terminal keys must come in short bursts: the shared transport refuses more than 16 queued pane inputs, and the terminal then takes no more until Continue is pressed.

For glass timings on API 37.2, replace the trace flags with `--timing-only stock`, `--timing-only native` or `--timing-only disabled`. Use matching x86_64 release builds, the previous Rune APK for `stock` and the new APK for both other runs. Keep the image and renderer fixed. The debug traces count draws and changes to blur regions; SurfaceFlinger reports guest compositor activity. Neither measures when pixels appear on a phone.

The chat, files, fixes, keyboard, overflow, prompts, push, questions and resume receipts record `mode`, `arguments`, `selected_checks`, `skipped_checks` and `not_applicable_checks`. For a successful focused run, require exit code zero, the requested `mode` and `selected_checks`, and `selected_passed: true`; `passed` is deliberately false. A full run additionally requires `mode: "full"`, no `skipped_checks` and `passed: true`. With `--small-screen`, a prompts run has the mode `small-screen`. Without `--switch-keyboards`, a keyboard run has the mode `system-keyboard`. The image, motion and download receipts have only `passed`. Optional upgrade checks are not applicable if `--upgrade-from` is absent, so upgrade acceptance must also require that argument and the `upgrade` evidence. Treat a missing receipt, a nonzero exit, or `selected_passed: false` as failure.

In the Android lab shell, run the standard 1080 × 2160 resume smoke with:

```sh
unshare --map-current-user --keep-caps --mount --propagation private \
  --net --pid --fork --kill-child=KILL --mount-proc -- \
  python3 -I -B gui/transport-smoke/android_resume.py \
    --sdk "$BKPR_ANDROID_EMULATOR_SDK" --pair target/debug \
    --apk target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk \
    --out "target/smoke/android-resume-$(date +%s%N)"
```

For the web link smoke, build the test receiver in `.#mobile-rune`, then run in `.#mobile-android-lab`:

```sh
bash gui/transport-smoke/web-link-app/build.sh "$PWD/target/smoke/link-app.apk"

unshare --map-current-user --keep-caps --mount --propagation private \
  --net --pid --fork --kill-child=KILL --mount-proc -- \
  python3 -I -B gui/transport-smoke/android_web_links.py \
    --sdk "$BKPR_ANDROID_EMULATOR_SDK" --pair target/debug \
    --apk target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk \
    --link-app target/smoke/link-app.apk --out "target/smoke/android-web-links-$(date +%s%N)"
```

The bundled images only have a browser without Custom Tabs. Use `--image-dir IMAGE` with the API 37.2 Google APIs image to check a real one in Chrome. For the bundled API 29 image, use `.#mobile-android-lab-legacy` and append `--api 29`. The script skips Chrome's first-run pages and tips and works around a font rendering bug in the old browser with debug flags on the emulator; the APK sets neither.

`android_agents.py` and `android_resume.py` default to Lavapipe. On SwiftShader, the first SSH password prompt could be accessible but visibly black after resume. Add `--gpu swiftshader` to the `android_resume.py` command to reproduce that renderer path. Both choices verify the actual renderer without falling back; the resume receipt's `emulator.gpu` records the request, Vulkan and GLES modes, and Vulkan device from `emulator.log`. For `android_resume.py`, `--small-screen` is a separate 720 × 1440 configuration, not a standard-display pass.

`download.py` boots its own emulator using the lab SDK; do not start an AVD or provide a separate build-tools SDK. Build the fixture seeder alongside the native pair (`cargo build -j8 -p bkpr-client --example channel_file_fixture` in the native dev shell). Then in the Android lab shell:

```sh
python3 -I -B gui/transport-smoke/download.py \
  --sdk "$BKPR_ANDROID_EMULATOR_SDK" --pair target/debug \
  --seeder target/debug/examples/channel_file_fixture \
  --apk target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk \
  --permission allow --out target/smoke/android-download-allow
```

The default checks a tap from Home with Bkpr in memory and again after its process has stopped. In both cases the viewer must open the saved file and Back must return to Home. Repeat with `--permission deny`, `--move-before-tap`, `--remove-before-tap` and `--mime application/x-bkpr-unhandled` in separate output directories for denied notifications, a renamed file, a deleted file and no viewer. Use `--small-screen` if the software renderer can't finish frames at 1080×2160.

#### Testing an older Android

`.#mobile-android-lab-legacy` is the same lab with an API 29 (Android 10) x86_64 image, for the keyboard code that Rune uses before API 30. `flake.lock` fixes the nixpkgs revision, whose Android index holds the image's revision, Google URL and checksum, so nothing is installed by hand. The first run downloads 690 MB and needs several GB of disk; the emulator is the one from the usual lab.

The image is only part of the shell once you accept the [Android SDK License Agreement](https://developer.android.com/studio/terms). With an x86_64 debug APK and the native pair from `just build`, build the two fixture keyboards before running the full API 29 check:

```sh
export NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1
nix develop --impure .#mobile-rune -c bash gui/transport-smoke/keyboards/build.sh "$PWD/target/smoke/keyboard-apks"
nix develop --impure .#mobile-android-lab-legacy -c bash -eu -c '
  unshare --map-current-user --keep-caps --mount --propagation private \
    --net --pid --fork --kill-child=KILL --mount-proc -- \
    python3 gui/transport-smoke/android_keyboard.py --api 29 --sdk "$BKPR_ANDROID_EMULATOR_SDK" \
      --pair "$PWD/target/debug" --apk "$PWD/target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk" \
      --switch-keyboards "$PWD/target/smoke/keyboard-apks" \
      --out "$PWD/target/smoke/keyboard-29-$(date +%s%N)"
'
```

Debug APKs are signed with this checkout's throwaway key (`target/gui-android/debug.keystore`), so rebuilt APKs install over older ones and keep the device key and saved hosts. Debug APKs are debuggable (the smoke reads `files/device.pub` with `run-as`); release APKs are not.

## Dependency decision: Rune

- **Source:** `https://github.com/anomalyco/rune`, branch `dev`, pinned to `5de132dcdcbfde5220b676dc88312c1f6c92bc75` (2026-12-19). No releases or crates.io packages exist; the README recommends pinned git revisions. The project does not accept outside pull requests, so upstreaming gaps means filing issues. Bkpr builds a modified copy: `rune-sdk/RUNE-MODIFICATIONS.txt` lists the patches and what they change.
- **License:** MIT (Copyright (c) 2026 Anomaly). Its `THIRD_PARTY_NOTICES.md` and `LICENSE`, and our modification notice, are copied into the APK under `assets/licenses/`, beside the notices `gui/android/apk.sh` collects for every other component.
- **Capability fit:** GPU-rendered retained UI with its own text stack, a monospace `grid` element with per-cell spans/fills/caret (suits terminal projection without a second emulator), Android host (Kotlin `RuneActivity`, JNI entry via `android_main!`), safe-area/keyboard insets, and a deterministic headless stepper with pointer injection and PNG capture.
- **Build impact:** separate `Cargo.lock` and a Rust 1.99 toolchain; Android build is Gradle-free (cargo + aapt2 + kotlinc + d8 + zipalign + apksigner). Measured: arm64 release `.so` 58.5 MB, release APK 57 MB (libraries stored uncompressed for 16 KiB alignment); debug APKs 164–168 MB. Clean arm64 release library build: 112 s with 8 jobs on this host.
- **Risks:** fast-moving `dev` branch with no stability promise; open Android issues on cold start, memory and APK size; Kotlin host compiled from Rune's source (d8 warns about Kotlin 2.4 metadata). The emulator run used SwiftShader; no physical-device GPU evidence yet.

## Layout

- `src/model.rs` — framework-neutral navigation and remote state: pages, remotes, visits, catalogs, panes, usage, approvals; intents produce `Command`s, transport results arrive as `Event`s.
- `src/chat.rs`, `src/markdown.rs` — workspace chat state and Markdown presentation, using the shared Markdown and link handling in `bkpr-mobile-core`.
- `src/terminal.rs` — canonical `Frame` → Rune grid projection with row reuse.
- `src/worker.rs` — transport thread (current-thread Tokio + `LocalSet`), one task per command; uploads and downloads staged in the private cache directory.
- `src/app.rs`, `src/views/` — Rune views per page (`catalog`, `workspaces`, `pane`, `chat`, `modals`) and the named `--scene` fixtures (`scenes.rs`).
- `src/ui.rs`, `src/theme.rs`, `src/icons.rs`, `src/fonts.rs` — shared controls (glass pills, panels, switches, sliders, fields, composer), the palette and metrics, icon glyphs, fonts.
- `src/glass_plan.rs` — where a painted frame divides between the page, which Android 17 blurs, and the sharp foreground above it.
- `src/appearance.rs`, `src/motion.rs` — the persisted glass preference and its bounds; the motion vocabulary as Rune transitions.
- `src/presentation_tests.rs` — headless checks on the laid-out tree: solid surfaces and their shadows with glass off, live sliders, saves, page/dialog/toast/reveal motion, touch and wheel scrolling, glass plates under their faces and blur batching.
- `src/blur_batch_tests.rs` — ignored diagnostics of Rune's backdrop-blur batches and encoded pyramid passes.
- `src/identity.rs`, `src/hosts.rs` — device identity interface and the saved-remote store.
- `src/android/` — `JNI_OnLoad` (keeps the JavaVM, then Rune's loader), the AndroidKeyStore identity.
- `src/drive.rs`, `src/perf.rs` — headless scripted tour for the live smoke; headless frame-cost measurement.
- `src/demo.rs`, `src/fixtures.rs` — offline data through the real scene and chat codecs; the demo refuses every mutation.
- `rune-sdk/`, `prepare.sh` — the pinned Rune revision, Bkpr's patches to it, and the step that fetches every input. `rune-sdk/tests` links the patched modules and their upstream tests from the prepared source into one small crate; it leaves out the rest of Rune's tests, whose one binary needs about 24 GB of memory to build.
- `android/`, `variant.sh`, `build-apk.sh`, `smoke/verify-apk.sh`, `smoke/verify-signed.sh` — Android identity, packaging and checks.
- `smoke/live.py` — end-to-end evidence on Linux; `gui/transport-smoke/android_*.py` and `push.py` drive Android.
