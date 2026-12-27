{
  lib,
  stdenv,
  rustPlatform,
  cargo-about,
  python3,
  patchelf,
  vulkan-loader,
  src,
}:
# The two programs that run and draw chat widgets. Needs rustc 1.99.1 or newer.
rustPlatform.buildRustPackage {
  pname = "bkpr-widget-host";
  version = "0-unstable";
  inherit src;
  sourceRoot = "${src.name}/experiments/psychoscript-widget";
  cargoLock = {
    lockFile = "${src}/experiments/psychoscript-widget/Cargo.lock";
    # Neither is on crates.io. One hash covers every crate of the same repository.
    outputHashes = {
      "psychoscript-0.9.0" = "sha256-uTNGxrulqKNyjryYfWK0Aqg3l8W+ufcFyt++iOaTYrM=";
      "rune-0.0.1" = "sha256-01yAshfvVUUO5dJtHjdcORmDyIY28mxWwAWCWYkAPAI=";
    };
  };
  nativeBuildInputs = [
    cargo-about
    patchelf
    python3
  ];
  preBuild = ''
    if [ "$NIX_BUILD_CORES" -gt 8 ] || [ "$NIX_BUILD_CORES" -le 0 ]; then
      export NIX_BUILD_CORES=8
    fi
    export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
  '';
  # The sandbox tests need a real kernel interface and a GPU.
  doCheck = false;
  postInstall = ''
    (
      cd ../..
      python3 licenses/collect.py --output-name widgets \
        --target ${stdenv.hostPlatform.rust.rustcTarget} \
        --manifest experiments/psychoscript-widget/Cargo.toml \
        --root rust=${rustPlatform.rust.rustc}/share/doc/rust \
        "$out/share/licenses/bkpr-widget-host/third-party"
    )
  '';
  # Rune opens the Vulkan loader by name at run time. Fixup drops the path as unused, so it
  # comes after. The program starts with an empty environment and can't be told otherwise.
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath [ vulkan-loader ]} "$out/bin/bkpr-widget-gpu"
  '';
  meta = {
    description = "Draws PsychoScript chat widgets for Bkpr in a sandbox";
    license = lib.licenses.mit;
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
