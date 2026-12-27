# The pinned Android emulator with one default system image, for the private device fixtures.
{ pkgs, api }:

let
  # If no license acceptance was supplied, the shell has no emulator.
  accepted =
    (pkgs.config.android_sdk.accept_license or false)
    || builtins.getEnv "NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE" == "1";
  compose =
    api:
    pkgs.androidenv.composeAndroidPackages {
      emulatorVersion = "37.1.11";
      platformToolsVersion = "37.0.1";
      platformVersions = [ api ];
      systemImageTypes = [ "default" ];
      abiVersions = [ "x86_64" ];
      includeSystemImages = true;
    };
  bundled = "35";
  runtime = compose bundled;
  # The composed androidsdk always pulls in Java-based command-line tools.
  sdk = pkgs.runCommand "bkpr-android-emulator-sdk" { } (
    ''
      mkdir -p "$out"
      for component in emulator system-images; do
        ln -s "${runtime.emulator}/libexec/android-sdk/$component" "$out/$component"
      done
      ln -s "${runtime.platform-tools}/libexec/android-sdk/platform-tools" "$out/platform-tools"
    ''
    # Composing the emulator with another image would rebuild it, so link that image beside it.
    + pkgs.lib.optionalString (api != bundled) ''
      ln -sfn "${builtins.head (compose api).system-images}/libexec/android-sdk/system-images" "$out/system-images"
    ''
  );
in
pkgs.mkShellNoCC (
  {
    name = "bkpr-mobile-android-emulator";
  }
  // pkgs.lib.optionalAttrs accepted {
    packages = [
      runtime.platform-tools
      pkgs.iproute2
    ];
    BKPR_ANDROID_EMULATOR_SDK = "${sdk}";
  }
)
