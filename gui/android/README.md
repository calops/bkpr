# Native Android design preview

This debug-only APK starts the same Slint screens and recorded terminal replay as the browser. The preview has no Android network permission, daemon connection or live terminal input. Session, host and workspace changes are in-memory fixtures.

## Build on x86-64 Linux

Use an existing, licensed Android SDK with platform **35**, build-tools **35.0.0**, and NDK **28.2.13676358**. Set `ANDROID_HOME` to its root. If the NDK is not in `$ANDROID_HOME/ndk/28.2.13676358`, set `ANDROID_NDK_HOME` to its directory. The `mobile-android` shell provides Rust with both Android targets, cargo-ndk, JDK 17, adb, and the same fonts as the browser shell. It does not install or accept the SDK by default.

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

The **Android preview** GitHub Actions check builds ARM64 on Linux with the runner's installed SDK. It verifies the debug signature, alignment, NativeActivity entrypoint and absence of requested Android permissions. Its `offline-preview-arm64-debug` artifact expires after three days. This check doesn't start an emulator or upload to Play.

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
adb -s "$serial" shell am start -W -n dev.bkpr.preview/android.app.NativeActivity
```

With network disabled on the test device, confirm **Sessions** appears. Open **Workbench**, expand a workspace, then tap a pane. Confirm **Recorded pane · offline**, the prompt glyphs and the Kitty image. Step forward through the recording: look for a sparse text change, scroll, full redraw and image move, replacement and removal. Step back and restart from the frame counter, then use the in-app Back button to return. Rotate the device and reopen the pane: the grid should scale without reflow, and controls should still respond to touch. For launch errors, inspect `adb -s "$serial" logcat -d` for `Bkpr mobile preview` or `AndroidRuntime`.

When finished, remove only the preview from the selected test device:

```sh
adb -s "$serial" uninstall dev.bkpr.preview
```
