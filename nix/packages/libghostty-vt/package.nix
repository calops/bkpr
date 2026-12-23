{
  lib,
  stdenv,
  fetchurl,
  callPackage,
  git,
  pkg-config,
  darwin,
  xcbuild,
  zig_0_17 ? null,
  # Bkpr's retained Kitty image source contribution. The flake passes the
  # checkout's copy; the default is the exact reviewed file at an immutable
  # commit, so a copied recipe needs no repository-relative path.
  imageSourcePatch ? fetchurl {
    url = "https://raw.githubusercontent.com/calops/bkpr/14c17713192de09a50f7c073791eb5c4e3001fe6/vendor/libghostty-rs/crates/libghostty-vt-sys/native/kitty-image-source.patch";
    sha256 = "0aea59b0aef7712aa30924ca29135fe188f04d17af6e569e347140c0e5ccf762";
  },
}:
let
  revision = "93967b7f9478e94dcbb42125c8a90f34feb40d75";
  sourceSha256 = "af551aa496cf54ff734e11563d45fe2c49739ee754d1740d1ac984a67a42dc70";
  patchSha256 = "196b39997c6552d9158f763555a72784aae2dbf4fa61aa500554bfd07e28d32c";
  imageSourcePatchSha256 = "0aea59b0aef7712aa30924ca29135fe188f04d17af6e569e347140c0e5ccf762";
  profile = "ReleaseSafe-simd-libc-baseline-offer-source-v1";
  targets = {
    x86_64-linux = "x86_64-linux-gnu";
    aarch64-linux = "aarch64-linux-gnu";
    aarch64-darwin = "aarch64-macos";
  };
  target = targets.${stdenv.hostPlatform.system};
  # Use the ordinary nixpkgs compiler when available. The pinned nixpkgs
  # snapshot only has Zig <= 0.16, which cannot build this native revision.
  zig = if zig_0_17 != null then zig_0_17 else callPackage ./zig.nix { };
  # Vendored zon2nix output from this exact Ghostty revision. Do not import
  # it from a fetched derivation: every transitive source is fixed-hash.
  dependencies = callPackage ./dependencies.nix { zig_0_17 = zig; };
  # This contribution is not merged upstream. Fetch the exact reviewed patch
  # from Bkpr's immutable release, independently of Bkpr's local source tree.
  clipboardOfferPatch = fetchurl {
    url = "https://raw.githubusercontent.com/calops/bkpr/v0.5.0/vendor/libghostty-rs/crates/libghostty-vt-sys/native/clipboard-offer.patch";
    sha256 = patchSha256;
  };
  simdutfLicense = fetchurl {
    url = "https://raw.githubusercontent.com/simdutf/simdutf/v9.0.0/LICENSE-MIT";
    sha256 = "fc8dbc04e03ad4efc08a647ffe7f995b811a95bc04c0e85a56d5277c6593fa5f";
  };
  # The archive contains Zig's compiler runtime and standard library. Not every
  # Zig package installs its license, so fetch the release's own copy.
  zigLicense = fetchurl {
    url = "https://codeberg.org/ziglang/zig/raw/tag/0.17.0/LICENSE";
    sha256 = "5c537d6853e005298a285d508cff9ac7192cea23576c840d485b2b586a7ff177";
  };
in
assert lib.assertMsg (zig.version == "0.17.0") "Update zigLicense for Zig ${zig.version}";
stdenv.mkDerivation {
  pname = "libghostty-vt";
  version = "0-93967b7-offer-source-v1";
  src = fetchurl {
    name = "ghostty-${revision}.tar.gz";
    url = "https://codeload.github.com/ghostty-org/ghostty/tar.gz/${revision}";
    sha256 = sourceSha256;
  };
  # Order matters: the image source contribution applies on top of the offer patch.
  patches = [
    clipboardOfferPatch
    imageSourcePatch
  ];
  patchFlags = [
    "-p1"
    "--fuzz=0"
  ];
  prePatch = ''
    printf '%s  %s\n' '${patchSha256}' '${clipboardOfferPatch}' | sha256sum --check --status
    printf '%s  %s\n' '${imageSourcePatchSha256}' '${imageSourcePatch}' | sha256sum --check --status
  '';
  nativeBuildInputs = [
    git
    pkg-config
  ]
  ++ lib.optionals stdenv.hostPlatform.isDarwin [
    darwin.cctools
    xcbuild
  ];
  dontConfigure = true;
  # Hash the final archive after Nix fixups, not an archive later stripped by a
  # generic hook. Preserve the preparation script's ReleaseSafe build profile.
  dontStrip = true;
  disallowedReferences = [
    zig
    dependencies
  ];
  buildPhase = ''
    runHook preBuild
    export HOME="$TMPDIR/home"
    export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-cache"
    mkdir -p "$HOME" "$ZIG_GLOBAL_CACHE_DIR" "$TMPDIR/zig"
    # Zig panic/source locations must not embed a store toolchain or package
    # tree. Use real build-local copies, also avoiding Zig's symlink bugs.
    cp -R ${zig}/. "$TMPDIR/zig/"
    cp -R ${dependencies} zig-packages
    chmod -R u+w "$TMPDIR/zig" zig-packages
    "$TMPDIR/zig/bin/zig" build -j8 --system "$PWD/zig-packages" \
      -Demit-lib-vt=true -Doptimize=ReleaseSafe -Dsimd=true -Dcpu=baseline -Dtarget=${target} \
      -Dapp-runtime=none -Demit-xcframework=false \
      --prefix "$TMPDIR/ghostty-install"
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    mkdir -p "$out/lib" "$out/share/licenses/libghostty-vt"
    cp "$TMPDIR/ghostty-install/lib/libghostty-vt.a" "$out/lib/"
    cp -R "$TMPDIR/ghostty-install/include" "$out/"
    install -m444 LICENSE "$out/share/licenses/libghostty-vt/LICENSE"
    install -m444 ${simdutfLicense} "$out/share/licenses/libghostty-vt/simdutf-MIT"
    install -m444 ${zigLicense} "$out/share/licenses/libghostty-vt/zig-LICENSE"
    # Retain the bundled source's additional third-party copyright notices.
    install -m444 pkg/simdutf/vendor/simdutf.h "$out/share/licenses/libghostty-vt/simdutf-notices.h"
    find zig-packages -maxdepth 2 -type f \
      \( -iname 'LICENSE*' -o -iname 'COPYING*' -o -name 'OFL.txt' \) \
      -exec cp --parents '{}' "$out/share/licenses/libghostty-vt/" \;
    printf '%s\n' '${revision}' > "$out/bkpr-source-revision"
    printf '%s\n' '${revision}' > "$out/ghostty-source-revision"
    printf '%s\n' '${sourceSha256}' > "$out/bkpr-source-sha256"
    printf '%s\n' '${patchSha256}' > "$out/bkpr-source-patch-sha256"
    printf '%s\n' '${imageSourcePatchSha256}' > "$out/bkpr-source-image-patch-sha256"
    printf '%s\n' '${profile}' > "$out/bkpr-build-profile"
    runHook postInstall
  '';
  postFixup = ''
    (cd "$out" && find include -type f -print0 | sort -z | xargs -0 sha256sum; \
      cd "$out" && sha256sum lib/libghostty-vt.a) > "$out/bkpr-files.sha256"
  '';
  passthru = { inherit zig dependencies revision; };
  meta = {
    description = "Pinned Ghostty VT static SDK with Bkpr paste-offer correlation and retained image sources";
    homepage = "https://ghostty.org";
    license = with lib.licenses; [
      mit
      asl20
      bsd3
    ];
    platforms = builtins.attrNames targets;
  };
}
