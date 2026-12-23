{ pkgs, toolchain }:

let
  inherit (pkgs) lib;
  ndk = lib.importJSON ./mobile-ndk.json;
  ndkVersion = ndk.revision;
  # If no license acceptance was supplied, use an existing SDK via ANDROID_HOME.
  useNixSdk =
    (pkgs.config.android_sdk.accept_license or false)
    || builtins.getEnv "NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE" == "1";
  sdk =
    (pkgs.androidenv.composeAndroidPackages {
      # The pinned nixpkgs index predates stable r30. Extend only its Linux NDK
      # record from Google's repository2-3.xml; keep the usual SDK license gate.
      repo = lib.recursiveUpdate (lib.importJSON (pkgs.path + "/pkgs/development/mobile/androidenv/repo.json")) {
        packages.ndk.${ndkVersion} = ndk;
      };
      platformVersions = [ "35" ];
      buildToolsVersions = [ "35.0.0" ];
      cmdLineToolsVersion = "22.0";
      platformToolsVersion = "37.0.1";
      toolsVersion = null;
      includeNDK = true;
      inherit ndkVersion;
      includeCmake = false;
    }).androidsdk;
  sdkRoot = "${sdk}/libexec/android-sdk";
in
pkgs.mkShell (
  {
    name = "bkpr-mobile-android";
    packages = [
      (toolchain.override {
        targets = [
          "aarch64-linux-android"
          "x86_64-linux-android"
        ];
      })
      pkgs.cargo-ndk
      pkgs.cargo-about
      pkgs.android-tools
      pkgs.jdk17
      pkgs.librsvg
      pkgs.zip
      pkgs.unzip
      pkgs.curl
      pkgs.git
      pkgs.ninja
      pkgs.python3
    ];
    CARGO_BUILD_JOBS = "8";
    JAVA_HOME = "${pkgs.jdk17.home}";
    LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
    BKPR_GUI_FONTS = "${pkgs.dejavu_fonts}/share/fonts/truetype";
    BKPR_GUI_TERMINAL_FONTS = "${pkgs.nerd-fonts.jetbrains-mono}/share/fonts/truetype/NerdFonts/JetBrainsMono";
  }
  // lib.optionalAttrs useNixSdk {
    ANDROID_HOME = sdkRoot;
    ANDROID_NDK_HOME = "${sdkRoot}/ndk/${ndkVersion}";
  }
)
