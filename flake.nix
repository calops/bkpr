{
  description = "bkpr — pane-first native terminal multiplexer";

  nixConfig = {
    extra-substituters = [
      "https://bkpr.cachix.org"
      "https://cache.numtide.com"
    ];
    extra-trusted-public-keys = [
      "bkpr.cachix.org-1:uAJ+wudjeXgYbimGGreY8LgWfk0j9JaxNBjDxQ0h18w="
      "niks3.numtide.com-1:DTx8wZduET09hRmMtKdQDxNNthLQETkc/yaX7M4qK0g="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/b1b875982b17dabde9b4a37f3e229e74913e6db3";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Keep the distribution's own dependency pins for binary-cache reuse.
    llm-agents.url = "github:numtide/llm-agents.nix/90011236663d4116738fc2d63de6ab64523387b6";
    # AGY quota reporting needs 1.5.28 or later. Leave the other harnesses pinned.
    llm-agents-agy.url = "github:numtide/llm-agents.nix/92ed3c3ffc6ce4331415c5167b7f84068b9a4d46";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      llm-agents,
      llm-agents-agy,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
      toolchainFor = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
      # Rune's script engine needs a newer compiler than Bkpr pins.
      widgetToolchainFor = pkgs: pkgs.rust-bin.stable."1.99.1".minimal.override {
        extensions = [ "clippy" "rustfmt" ];
      };
      version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
      src = nixpkgs.lib.fileset.toSource {
        root = ./.;
        fileset = nixpkgs.lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./LICENSE
          ./crates
          ./licenses
          ./vendor/libghostty-rs
          ./vendor/vnc-rs
          ./integration
          # The client's tests check its limits and colors against the widget host's.
          ./experiments/psychoscript-widget/src/wire.rs
        ];
      };
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          libghostty-vt = pkgs.callPackage ./nix/packages/libghostty-vt/package.nix {
            # Build exactly the checkout's contribution rather than the published copy.
            imageSourcePatch = ./vendor/libghostty-rs/crates/libghostty-vt-sys/native/kitty-image-source.patch;
          };
          bkpr-widget-host = pkgs.callPackage ./nix/packages/bkpr-widget-host/package.nix {
            rustPlatform =
              let
                toolchain = widgetToolchainFor pkgs;
              in
              pkgs.makeRustPlatform {
                cargo = toolchain;
                rustc = toolchain;
              };
            src = nixpkgs.lib.fileset.toSource {
              root = ./.;
              fileset = nixpkgs.lib.fileset.unions [
                ./experiments/psychoscript-widget/Cargo.toml
                ./experiments/psychoscript-widget/Cargo.lock
                ./experiments/psychoscript-widget/build.rs
                ./experiments/psychoscript-widget/src
                ./experiments/psychoscript-widget/fixture/ci-card.psychoscript
                ./experiments/psychoscript-widget/tests
                # Its tests run the guide's example.
                ./integration/widgets/guide.md
                ./LICENSE
                ./licenses
              ];
            };
          };
          bkpr =
            (pkgs.callPackage ./nix/packages/bkpr/package.nix {
              inherit libghostty-vt;
              # Only Linux has a sandbox for widgets.
              bkpr-widget-host = if pkgs.stdenv.hostPlatform.isLinux then bkpr-widget-host else null;
            }).overrideAttrs
              {
                inherit src version;
                # The standalone package defaults to the published release and its
                # cargoHash. Development/release CI uses this workspace's lock.
                cargoDeps = pkgs.rustPlatform.importCargoLock {
                  lockFile = ./Cargo.lock;
                };
              };
        in
        {
          inherit bkpr libghostty-vt;
          default = bkpr;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          inherit bkpr-widget-host;
          bkpr-xvnc-host = pkgs.callPackage ./nix/packages/bkpr-xvnc-host/package.nix { };
        }
      );

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.bkpr}/bin/bkpr";
          meta.description = "Launch the pane-first native terminal multiplexer";
        };
        bkpr = self.apps.${system}.default;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          agents = llm-agents.packages.${system};
          harnessPackages = [
            agents.claude-code
            agents.codex
            agents.omp
            agents.pi
            llm-agents-agy.packages.${system}.antigravity-cli
            agents.cursor-agent
            agents.copilot-cli
            pkgs.aider-chat
            agents.cline
            agents.goose-cli
          ];
          # The distribution names v2's executable opencode2 for coexistence.
          # Bkpr resolves the native canonical name selected by this shell.
          opencode2 = pkgs.runCommand "opencode2-canonical-${agents.opencode2.version}" { } ''
            mkdir -p "$out/bin"
            ln -s ${agents.opencode2}/bin/opencode2 "$out/bin/opencode"
          '';
          # `just build` builds the widget programs with these.
          widgetEnv = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            BKPR_WIDGET_RUST = "${widgetToolchainFor pkgs}/bin";
            VULKAN_LOADER = "${pkgs.vulkan-loader}";
          };
        in
        {
          default = pkgs.mkShell ({
            name = "bkpr";
            packages = [
              (toolchainFor pkgs)
              pkgs.just
              pkgs.flock
              pkgs.git
              pkgs.gh
              pkgs.nodejs
              pkgs.pkg-config
              pkgs.curl
              pkgs.patch
              pkgs.gnutar
              pkgs.xz
              pkgs.coreutils
              pkgs.findutils
              pkgs.imagemagick
              pkgs.planus
              (pkgs.python3.withPackages (ps: [ ps.pyte ]))
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.glib
              pkgs.xdotool
            ];
          }
          // widgetEnv);
          mobile = pkgs.mkShell ({
            name = "bkpr-mobile-design";
            BKPR_GUI_FONTS = "${pkgs.dejavu_fonts}/share/fonts/truetype";
            BKPR_GUI_TERMINAL_FONTS = "${pkgs.nerd-fonts.jetbrains-mono}/share/fonts/truetype/NerdFonts/JetBrainsMono";
            packages = [
              ((toolchainFor pkgs).override { targets = [ "wasm32-unknown-unknown" ]; })
              pkgs.trunk
              pkgs.wasm-bindgen-cli
              pkgs.pkg-config
              pkgs.nodejs
              pkgs.imagemagick
              (pkgs.writeShellScriptBin "mobile-preview" ''
                cd "$(${pkgs.git}/bin/git rev-parse --show-toplevel)/gui/preview" || exit 1
                # Trunk parses NO_COLOR as a boolean, unlike other CLI tools.
                unset NO_COLOR
                exec trunk serve "$@"
              '')
            ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.fontconfig
              pkgs.libxkbcommon
              pkgs.libx11
              pkgs.xorg-server
              pkgs.xwininfo
              pkgs.xdotool
              pkgs.tesseract.tesseractBase
              pkgs.openssh
              pkgs.util-linux
              (pkgs.python3.withPackages (ps: [ ps.python-xlib ps.pillow ]))
            ];
            CARGO_BUILD_JOBS = "8";
          } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            TESSDATA_PREFIX = "${pkgs.tesseract.override { enableLanguages = [ "eng" ]; }}/share/tessdata";
            NIX_LDFLAGS = "-rpath ${pkgs.lib.makeLibraryPath [ pkgs.libxkbcommon pkgs.libx11 pkgs.libxcursor pkgs.libxi pkgs.libxrandr ]}";
          });
          # `inputsFrom` passes on packages, not variables.
          harnesses = pkgs.mkShell ({
            name = "bkpr-harnesses";
            inputsFrom = [ self.devShells.${system}.default ];
            packages = harnessPackages ++ [ opencode2 ];
          } // widgetEnv);
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          mobile-android = import ./nix/mobile-android.nix {
            inherit pkgs;
            toolchain = toolchainFor pkgs;
          };
          mobile-android-emulator =
            let
              accepted =
                (pkgs.config.android_sdk.accept_license or false)
                || builtins.getEnv "NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE" == "1";
              runtime = pkgs.androidenv.composeAndroidPackages {
                emulatorVersion = "37.1.11";
                platformToolsVersion = "37.0.1";
                platformVersions = [ "35" ];
                systemImageTypes = [ "default" ];
                abiVersions = [ "x86_64" ];
                includeSystemImages = true;
              };
              # The composed androidsdk always pulls in Java-based command-line tools.
              sdk = pkgs.runCommand "bkpr-android-emulator-sdk" { } ''
                mkdir -p "$out"
                for component in emulator system-images; do
                  ln -s "${runtime.emulator}/libexec/android-sdk/$component" "$out/$component"
                done
                ln -s "${runtime.platform-tools}/libexec/android-sdk/platform-tools" "$out/platform-tools"
              '';
            in
            pkgs.mkShellNoCC (
              {
                name = "bkpr-mobile-android-emulator";
              }
              // pkgs.lib.optionalAttrs accepted {
                packages = [ runtime.platform-tools pkgs.iproute2 ];
                BKPR_ANDROID_EMULATOR_SDK = "${sdk}";
              }
            );
          mobile-android-stream =
            let
              emulator = self.devShells.${system}.mobile-android-emulator;
              viewer = pkgs.runCommand "bkpr-emulator-novnc" { } ''
                mkdir "$out"
                ln -s ${pkgs.novnc}/share/webapps/novnc/* "$out/"
                echo '{}' > "$out/defaults.json"
                echo '{}' > "$out/mandatory.json"
              '';
            in
            pkgs.mkShellNoCC (
              {
                name = "bkpr-mobile-android-stream";
                inputsFrom = [ emulator ];
                packages = [
                  pkgs.tigervnc
                  pkgs.xauth
                  pkgs.xdpyinfo
                  pkgs.xdotool
                  pkgs.xrandr
                  pkgs.libxcvt
                  pkgs.python3Packages.websockify
                ];
                BKPR_ANDROID_NOVNC_WEB_ROOT = "${viewer}";
              }
              // pkgs.lib.optionalAttrs (emulator ? BKPR_ANDROID_EMULATOR_SDK) {
                inherit (emulator) BKPR_ANDROID_EMULATOR_SDK;
              }
            );
          mobile-android-lab =
            let
              stream = self.devShells.${system}.mobile-android-stream;
              tesseract = pkgs.tesseract.override { enableLanguages = [ "eng" ]; };
            in
            pkgs.mkShell (
              {
                name = "bkpr-mobile-android-lab";
                inputsFrom = [ stream ];
                packages = [
                  (pkgs.python3.withPackages (ps: [ ps.pillow ]))
                  tesseract
                  pkgs.curl
                  pkgs.openssh
                  pkgs.openssl
                  pkgs.util-linux
                ];
                inherit (stream) BKPR_ANDROID_NOVNC_WEB_ROOT;
                TESSDATA_PREFIX = "${tesseract}/share/tessdata";
                BKPR_ANDROID_NTFY_APK = pkgs.fetchurl {
                  url = "https://github.com/binwiederhier/ntfy-android/releases/download/v1.25.2/ntfy-1.25.2-fdroid-release.apk";
                  hash = "sha256-ihB1wJY8qh4NxASZZTG8ZByyuYL5KkvGktSZn561Pzk=";
                };
                BKPR_ANDROID_NTFY_SERVER = pkgs.fetchurl {
                  url = "https://github.com/binwiederhier/ntfy/releases/download/v2.38.3/ntfy_2.38.3_linux_amd64.tar.gz";
                  hash = "sha256-tHu/t/k/CZOqGfwEEqaG8R6jUGRPzqWYuMN7yuPO2eg=";
                };
              }
              // pkgs.lib.optionalAttrs (stream ? BKPR_ANDROID_EMULATOR_SDK) {
                inherit (stream) BKPR_ANDROID_EMULATOR_SDK;
              }
            );
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          showcase = pkgs.mkShell {
            name = "bkpr-showcase";
            packages = [
              pkgs.just
              pkgs.git
              pkgs.bashInteractive
              pkgs.nodejs
              pkgs.kitty
              pkgs.xorg-server
              pkgs.xdotool
              pkgs.xclip
              pkgs.openssh
              pkgs.openssl
              pkgs.util-linux
              pkgs.iproute2
              pkgs.coreutils
              pkgs.imagemagick
              pkgs.fontconfig
              agents.claude-code
              agents.codex
              agents.pi
              (pkgs.python3.withPackages (ps: [
                ps.pillow
                ps.pyte
                ps.regex
                ps.wcwidth
              ]))
            ];
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = [
                pkgs.nerd-fonts.jetbrains-mono
                pkgs.noto-fonts-cjk-sans
                pkgs.noto-fonts-color-emoji
              ];
            };
            SHOWCASE_FONT = "JetBrainsMono Nerd Font";
            LIBGL_DRIVERS_PATH = "${pkgs.mesa}/lib/dri";
            __EGL_VENDOR_LIBRARY_FILENAMES = "${pkgs.mesa}/share/glvnd/egl_vendor.d/50_mesa.json";
            __GLX_VENDOR_LIBRARY_NAME = "mesa";
            LIBGL_ALWAYS_SOFTWARE = "1";
          };
        }
      );

      formatter = forAllSystems (system: (pkgsFor system).nixfmt);
    };
}
