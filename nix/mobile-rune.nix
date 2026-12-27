# Shell of the Android app (gui/rune). Rune's manifests need Cargo >= 1.99,
# newer than the repository toolchain, so this shell carries its own stable toolchain
# alongside the same pinned Android SDK/NDK as `mobile-android`.
{ pkgs }:

let
  toolchain = pkgs.rust-bin.stable."1.99.0".default.override {
    extensions = [ "clippy" "rustfmt" ];
    targets = [ "x86_64-linux-android" "aarch64-linux-android" ];
  };
  android = import ./mobile-android.nix { inherit pkgs toolchain; };
in
android.overrideAttrs (old: {
  name = "bkpr-mobile-rune";
  nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [
    pkgs.kotlin
    pkgs.pkg-config
    pkgs.openssh
    pkgs.util-linux
    pkgs.python3
  ];
  # Rune loads Vulkan and fontconfig at runtime on Linux hosts.
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [ pkgs.vulkan-loader pkgs.fontconfig pkgs.libxkbcommon pkgs.wayland pkgs.libx11 pkgs.libxcursor pkgs.libxi pkgs.libxrandr ];
})
