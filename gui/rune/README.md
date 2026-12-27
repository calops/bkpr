# Bkpr mobile client

The Android app, `dev.bkpr`, drawn with [Rune](https://github.com/anomalyco/rune). It replaces the Slint app of the releases up to v0.23.0 and updates it in place. The Slint sources (`gui/android`, `gui/ui`, `gui/foreground*`) stay in the tree until they are removed; CI no longer builds them. Rune needs its own Cargo workspace.

It uses `bkpr-foreground-transport` (`gui/transport`) and `bkpr-protocol`, like the Slint app did: same pinned SSH host key, explicit identity, fixed `bkpr list` / `bkpr __remote-helper --stdio` commands, capacity-one scene delivery with projection receipts, explicit input grants and single-dispatch channel posts. No new protocol, service or authority path exists.

## What it does

The app follows the Slint mobile client (`gui/ui/mobile.slint` and its components): same pages, flow, labels, palette, glass controls and states.

| Page (Slint) | Rune |
| --- | --- |
| Home (`HomePage`) | Session cards from every enabled remote, each with its live workspace summaries; Settings glass button; floating **Manage sessions** pill. |
| Manage sessions (`ConnectionPage`) | Device key panel (AndroidKeyStore P-256 on Android, `--identity` file on desktop: create, copy, reload, forget with confirmation); remote cards with connect switch, status, Sign in/Retry, edit, delete with confirmation and per-session attach toggles; floating **Add remote**. |
| Remote profile (`ProfileEditor`) | Address, SSH username, advanced binary path and optional pasted Ed25519 host key; replace confirmation. |
| Verify / password dialogs | Unpinned remotes are probed (`discover_host_key`) and the fingerprint is shown; the pin is stored only after **Trust and connect**. A refused device key opens the password dialog. Installing the key (`enroll_ssh_key`) is off until ticked; the password is never stored. |
| Workspaces (`WorkspacesPage`) | Usage card (`WatchUsage`), workspace cards with project tint, status, harness icons, expandable pane rows, **Open chat**, **New shell**; floating **New workspace** page. |
| Pane (`PanePage`) | Breadcrumb, live terminal well (canonical scene projected to a Rune grid; viewport reported from layout), hardware keys mapped like `terminal-keys.slint`, line composer, explicit input state. |
| Chat (`ChatPage`) | Channel rail, markdown (headings, emphasis, strike, code, quotes, rules, lists, tables, links, inline images), intents/tags, reply sources, attachments with thumbnails, preview viewer and save, upload with draft chips, older-history paging, jump to latest, post receipts. |
| Settings, approvals | **Appearance**: a Glass effects switch (off makes every glass surface solid: no blur, no transparency, but still its shadow) and sliders for blur radius, tint opacity and backdrop saturation, applied live and saved to `appearance.json` in the app's private files (desktop: `--appearance PATH`); download destination text and notifications status as in Slint; workspace Coordinator consent dialog. |

The transport (`bkpr-foreground-transport`) and `bkpr-protocol` are used unchanged. There is no new protocol, service or authority path.

Motion follows Slint's tokens (feedback 240 ms, navigation 300 ms, cubic(0.22, 0.80, 0.18, 1)): pages grow in from 0.9 scale and recede on back, dialogs rise with a fading scrim, toasts rise, reveals drop down, chevrons rotate, switches slide, the channel rail indicator glides. Rune honours the system reduce-motion setting; idle pages schedule no frames. Every page scrolls by touch and wheel.

Notifications, clipboard consent and downloads use the same Android host code as the Slint app (`gui/android/java`, `bkpr-android-host`, `bkpr-mobile-core`): UnifiedPush pairing and taps, OSC 52 consent in panes, the saved download folder and completion notifications.

### Differences from the Slint app

Deliberate:

- The device key wraps, and text uses real monospace and italic faces.
- The chat and pane headers show the session name before the workspace.
- Status pills wrap instead of running off the screen.
- A page scrolls from anywhere across its width, not only over its column.
- Open quota details close when their exact accounts change. Slint moves them to a tile with the same label.
- A role decision interrupted by backgrounding is reported as unconfirmed. Slint drops it silently.
- Pulling down the notification shade doesn't pause Rune's work outside panes.
- Floating surfaces and the toast keep their shadow with glass off. Slint drops it.
- A terminal line belongs to the pane it was typed for. One that was refused returns to that editor. If something newer is typed there, or its delivery is not confirmed, it stays above the editor with a label such as "Not sent" or "Delivery unknown", to be swapped with the typed text or discarded. Another line waits until then. Nothing is sent again by itself. Slint clears the line once it is queued. Lines are held only in memory, for at most 16 panes; past that, a new pane gets its editor once the user discards the oldest text.

Slint defects that are not copied: overline drawn as strikethrough, the missing message in the role dialog, scrims that stop at the system bars, a block caret that hides its character, the page lost on a theme change, and the composer hidden behind the keyboard when Android reports a doubled top inset.

Known limits:

- Kitty graphics aren't drawn in panes. The Slint app doesn't request them either, so this isn't a regression.
- Glass is within 2 of 255 levels of Slint where it was measured on the emulator. Dark glass over bright content was compared by eye only.
- No physical phone has been tested. Emulator frame times say nothing about a phone's GPU.

## Running it

All commands from the repository root. The shell adds Rust 1.99 (Rune's manifests do not parse with the repository's Cargo 1.96), Kotlin and the same pinned SDK/NDK as `.#mobile-android`.

```sh
export NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1
nix develop --impure .#mobile-rune
gui/rune/prepare.sh                                   # once, and after a pin or lock changes; needs network
cd gui/rune && export CARGO_TARGET_DIR=../../target/gui-rune

cargo test -j8                                       # model, projection, tap, glass, motion and scroll tests
cargo clippy -j8 --all-targets -- -D warnings
cargo run -j8 --bin bkpr-rune                         # windowed offline demo
cargo run -j8 --bin bkpr-rune -- --snap ../../target/smoke/rune/scenes/chat.png --scene chat
#   scenes (`--list-scenes`): home manage profile settings verify password workspaces
#   new-workspace pane chat chat-attachments chat-channels settings-solid chat-solid; add `--theme light`
cargo run -j8 --release --bin bkpr-rune -- --perf ../../target/smoke/rune/perf.json
#   headless GPU frame times at 8- and 1-point blur and solid while content scrolls under the glass
BLUR=8 cargo test -j8 --lib blur_diagnostics -- --ignored --nocapture
#   Rune's blur batch plan per scene and pyramid passes encoded while scrolling and typing
cargo run -j8 --bin bkpr-rune -- --config endpoint.json --pin host.pub --identity id_ed25519
cargo run -j8 --bin bkpr-rune -- --hosts hosts.json --identity id_ed25519   # add hosts in the app
```

Live end-to-end smoke against a private daemon (needs the native pair from `just build`):

```sh
python3 -I gui/rune/smoke/live.py --pair target/debug \
  --client target/gui-rune/debug/bkpr-rune --sshd "$(command -v sshd)" --out target/smoke/rune/live
```

It reuses `gui/transport-smoke`'s fixture (private bkprd/HOME/XDG, real OpenSSH in a user namespace with a forced-command allowlist, owned-process cleanup) and runs the client headlessly with `--drive`, tapping the same controls a user would: Manage sessions, connect the remote, attach the session, back to Home, open the session card, expand the workspace, open the pane until its marker appears, submit a line until the PTY echoes it, back, Open chat, post. `--setup-flow` first adds the remote through the profile form and the Verify dialog. `--lifecycle` instead checks what the app does when the attached session restarts (usage follows the new runtime), when it is stopped (its card says why) and when the server's host key changes (the remote is retired and stays disconnected). Captures, the client receipt and `acceptance.json` land in `--out`.

Android:

```sh
gui/rune/build-apk.sh x86_64 debug official   # or arm64-v8a; `release` is optimized and unsigned
gui/rune/smoke/verify-apk.sh target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk x86_64 debug official local
```

### Reproducing a build

`prepare.sh` is the only step that needs the network. It fetches Rune's pinned commit, applies the four patches in `rune-sdk/`, and downloads the locked crates and Android archives. The result goes to `target/rune-sdk/source`, which `Cargo.toml` uses in place of the upstream repository. `build-apk.sh` then works offline and stops if the Rune source, an Android archive, or the SDK or NDK version differs from its pin.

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

Any checkout builds from the same pinned inputs. For a byte-for-byte comparison, use the same unsigned build mode, pinned tools and absolute checkout, target and toolchain paths: Cargo can derive symbol hashes from dependency paths outside the workspace, even with path remapping. A local and a CI build always differ, at least in the launcher bee.

To change the modifications, edit the patches, update `rune-sdk/RUNE-MODIFICATIONS.txt` (it ships in the APK) and the expected tree in `rune-sdk/source.sh`, then move `target/rune-sdk/source` away and run `prepare.sh`.

### Updating the Slint app

Android accepts the official app over an installed Slint app only if both are signed with the same key. Debug builds of one checkout are. The upgrade scripts check which APK Android runs before and after. They read private files with `run-as`, so they need debug builds and say nothing about the release signature.

These drive either app's APK through the same steps in a private emulator, inside `nix develop --impure .#mobile-android-lab`. They need a Slint APK signed with the same throwaway key for `--upgrade-from`:

| Script (`gui/transport-smoke/`) | Covers |
| --- | --- |
| `android_chat.py [--shells-only\|--held-keys-only]` | Posts, a lost receipt (one dispatch, no replay), background and resume, New shell, New workspace, held hardware keys, terminal echo before and after a cut connection |
| `android_files.py` | Sentence capitals from the on-screen keyboard, the attachment picker, choosing a download folder and saving into it |
| `android_fixes.py [--api 29] [--documents APK] [--only STAGE]` | Attachments across a replaced activity, terminal lines kept after a lost receipt or a pause, the list's place, and the exported device key when its key is absent or can't be read. From API 31 it needs the document provider that `documents/build.sh OUT.apk` builds in `.#mobile-rune`; on API 29 only the export is checked. |
| `android_images.py` | A posted PNG drawn inside its message, opened full screen and back; an outside address is never fetched. `--pair` also needs the `channel_file_fixture` example. |
| `android_keyboard.py [--api 29]` | Chat and pane drafts directly above the on-screen keyboard: open, type, hide, rotate. Run it on API 35 and [on API 29](#testing-an-older-android); no older image is tested. |
| `push.py --ssh-only` | Host verification, password sign-in and optional key installation |
| `android_prompts.py [--upgrade-from APK]` | Role and clipboard consent; with an upgrade, that the key, hosts and glass preference survive |
| `push.py [--upgrade-from APK]` | Pairing, background delivery, tap routing and revocation; with an upgrade, on a pairing made by the older app |
| `download.py --permission allow\|deny [--mime TYPE]` | Saving, completion notifications and opening the file |

`android_prompts.py`, `android_chat.py`, `android_files.py`, `android_fixes.py` and `android_keyboard.py` need the namespace wrapper shown in `gui/android/README.md`; `push.py` makes its own. Injected text must come in short bursts: the shared transport refuses more than 16 queued pane inputs.

#### Testing an older Android

`.#mobile-android-lab-legacy` is the same lab with an API 29 (Android 10) x86_64 image, for the keyboard code that Rune uses before API 30. `flake.lock` fixes the nixpkgs revision, whose Android index holds the image's revision, Google URL and checksum, so nothing is installed by hand. The first run downloads 690 MB and needs several GB of disk; the emulator is the one from the usual lab.

The image is only part of the shell once you accept the [Android SDK License Agreement](https://developer.android.com/studio/terms) with the variable below. With an x86_64 debug APK and the native pair from `just build`:

```sh
NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1 NIXPKGS_ALLOW_UNFREE=1 \
  nix develop --impure .#mobile-android-lab-legacy -c bash -eu -c '
    unshare --map-current-user --keep-caps --mount --propagation private \
      --net --pid --fork --kill-child=TERM --mount-proc -- \
      python3 gui/transport-smoke/android_keyboard.py --api 29 --sdk "$BKPR_ANDROID_EMULATOR_SDK" \
        --pair "$PWD/target/debug" --apk "$PWD/target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk" \
        --out "$PWD/target/smoke/keyboard-29-$(date +%s%N)"
  '
```

Debug APKs are signed with this checkout's throwaway key (`target/gui-android/debug.keystore`), shared with the Slint app, so rebuilt APKs install over older ones and keep the device key and saved hosts. Debug APKs are debuggable (the smoke reads `files/device.pub` with `run-as`); release APKs are not.

## Dependency decision: Rune

- **Source:** `https://github.com/anomalyco/rune`, branch `dev`, pinned to `5de132dcdcbfde5220b676dc88312c1f6c92bc75` (2026-12-19). No releases or crates.io packages exist; the README recommends pinned git revisions. The project does not accept outside pull requests, so upstreaming gaps means filing issues. Bkpr builds a modified copy: `rune-sdk/RUNE-MODIFICATIONS.txt` lists the patches and what they change.
- **License:** MIT (Copyright (c) 2026 Anomaly). Its `THIRD_PARTY_NOTICES.md` and `LICENSE`, and our modification notice, are copied into the APK under `assets/licenses/`, beside the notices `gui/android/apk.sh` collects for every other component.
- **Capability fit:** GPU-rendered retained UI with its own text stack, a monospace `grid` element with per-cell spans/fills/caret (suits terminal projection without a second emulator), Android host (Kotlin `RuneActivity`, JNI entry via `android_main!`), safe-area/keyboard insets, and a deterministic headless stepper with pointer injection and PNG capture.
- **Build impact:** 304 locked packages (separate `Cargo.lock`); Rust 1.99 toolchain; Android build is Gradle-free (cargo + aapt2 + kotlinc + d8 + zipalign + apksigner). Measured: arm64 release `.so` 58.5 MB, release APK 57 MB (libraries stored uncompressed for 16 KiB alignment); debug APKs 164–168 MB. Clean arm64 release library build: 112 s with 8 jobs on this host.
- **Risks:** fast-moving `dev` branch with no stability promise; open Android issues on cold start, memory and APK size; Kotlin host compiled from Rune's source (d8 warns about Kotlin 2.4 metadata). The emulator run used SwiftShader; no physical-device GPU evidence yet.

## Layout

- `src/model.rs` — framework-neutral navigation and remote state: pages, remotes, visits, catalogs, panes, usage, approvals; intents produce `Command`s, transport results arrive as `Event`s.
- `src/chat.rs`, `src/markdown.rs`, `src/links.rs` — workspace chat state, the markdown subset Slint renders, link classification.
- `src/terminal.rs` — canonical `Frame` → Rune grid projection with row reuse.
- `src/worker.rs` — transport thread (current-thread Tokio + `LocalSet`), one task per command; uploads and downloads staged in the private cache directory.
- `src/app.rs`, `src/views/` — Rune views per Slint page (`catalog`, `workspaces`, `pane`, `chat`, `modals`) and the named `--scene` fixtures (`scenes.rs`).
- `src/ui.rs`, `src/theme.rs`, `src/icons.rs`, `src/fonts.rs` — shared controls (glass pills, panels, switches, sliders, fields, composer), the Slint palette and metrics, icon glyphs, fonts.
- `src/appearance.rs`, `src/motion.rs` — the persisted glass preference and its bounds; Slint's motion vocabulary as Rune transitions.
- `src/presentation_tests.rs` — headless checks on the laid-out tree: solid surfaces and their shadows with glass off, live sliders, saves, page/dialog/toast/reveal motion, touch and wheel scrolling, glass plates under their faces and blur batching.
- `src/blur_batch_tests.rs` — ignored diagnostics of Rune's backdrop-blur batches and encoded pyramid passes.
- `src/identity.rs`, `src/hosts.rs` — device identity interface and the saved-remote store.
- `src/android/` — `JNI_OnLoad` (keeps the JavaVM, then Rune's loader), the AndroidKeyStore identity.
- `src/drive.rs`, `src/perf.rs` — headless scripted tour for the live smoke; headless frame-cost measurement.
- `src/demo.rs`, `src/fixtures.rs` — offline data through the real scene and chat codecs; the demo refuses every mutation.
- `rune-sdk/`, `prepare.sh` — the pinned Rune revision, Bkpr's patches to it, and the step that fetches every input.
- `android/`, `variant.sh`, `build-apk.sh`, `smoke/verify-apk.sh`, `smoke/verify-signed.sh` — Android identity, packaging and checks.
- `smoke/live.py` — end-to-end evidence on Linux; `gui/transport-smoke/android_*.py` and `push.py` drive Android.
