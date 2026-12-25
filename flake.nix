{
  description = "native speech to text daemon for linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      systems = [ "x86_64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          lib = pkgs.lib;
          craneLib = crane.mkLib pkgs;
          version = "3.2.0";
          guiLibraryPath = lib.makeLibraryPath (
            with pkgs;
            [
              libxkbcommon
              wayland
              libGL
              vulkan-loader
              fontconfig
              freetype
              libx11
              libxcb
              libxcursor
              libxi
              libxrandr
            ]
          );

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./src
              ./assets
              ./skills
            ];
          };

          # Only Cargo.toml and Cargo.lock reach the dependency builds, so
          # editing a source file reuses them.
          dummySrc = craneLib.mkDummySrc { inherit src; };

          cargoVendorDir = craneLib.vendorCargoDeps {
            cargoLock = ./Cargo.lock;
            # One entry covers every crate from the Rune repository, keyed by
            # its `source` in Cargo.lock. Bump both with the `rev` in
            # Cargo.toml: copy the new source, set the hash to lib.fakeHash,
            # build, and take the hash the error prints.
            outputHashes."git+https://github.com/anomalyco/rune.git?rev=e63ebe867d439027cacc81372c9931802c8ef512#e63ebe867d439027cacc81372c9931802c8ef512" =
              "sha256-FYfNc7B1JPNjSvM4Ars/Hkoz1ysXtpIydR6kRg/oCEE=";
            # Rune vendors patched crates with cargo's Cargo.toml.orig beside
            # their manifests, and crane lists every crate in the checkout with
            # `cargo package`, which refuses that file name.
            overrideVendorGitCheckout =
              _: drv:
              drv.overrideAttrs {
                postPatch = "find . -name Cargo.toml.orig -delete";
              };
          };

          coreArgs = {
            inherit src version cargoVendorDir;
            strictDeps = true;
            # CI's check job runs the tests. Running them here too recompiled the
            # whole crate graph in the test profile on every package build.
            doCheck = false;
            # nixpkgs links -sys crates against system libraries rather than
            # their bundled copies; rusqlite's libsqlite3-sys needs this one.
            buildInputs = [ pkgs.sqlite ];
            nativeBuildInputs = with pkgs; [
              pkg-config
              makeWrapper
            ];
          };

          guiArgs = coreArgs // {
            cargoExtraArgs = "--locked --features gui,capture";
            nativeBuildInputs = coreArgs.nativeBuildInputs ++ [ pkgs.rustPlatform.bindgenHook ];
            buildInputs =
              coreArgs.buildInputs
              ++ (with pkgs; [
                ffmpeg
                fontconfig
                libxcb
                freetype
                libinput
                libxkbcommon
                udev
                wayland
                libGL
                vulkan-loader
                openssl
              ]);
          };

          meta = with lib; {
            description = "native speech to text daemon for linux";
            homepage = "https://github.com/kabilan108/dictator";
            license = licenses.asl20;
            platforms = [ system ];
            mainProgram = "dictator";
          };
        in
        rec {
          # Keep the `dictator-deps` and `dictator-gui-deps` pnames stable:
          # dotfiles' `ci/cache-packages` matches them by `env.pname`.
          dictator-deps = craneLib.buildDepsOnly (
            removeAttrs coreArgs [ "src" ]
            // {
              pname = "dictator";
              inherit dummySrc;
              # Nothing reads `cargo check` metadata; build the release
              # artifacts the package links against and nothing else.
              cargoCheckCommand = "true";
            }
          );

          # Starts from dictator-deps to reuse ~186 core crates. Feature
          # unification under `--features gui,capture` still rebuilds ~60 shared crates
          # (including tract, reqwest, zbus, and rusqlite), which is still
          # faster combined than building both graphs independently.
          dictator-gui-deps = craneLib.mkCargoDerivation (
            guiArgs
            // {
              pname = "dictator-gui-deps";
              src = dummySrc;
              cargoArtifacts = dictator-deps;
              doInstallCargoArtifacts = true;
              buildPhaseCargoCommand = "cargoWithProfile build ${guiArgs.cargoExtraArgs}";
              env.CRANE_BUILD_DEPS_ONLY = 1;
            }
          );

          default = craneLib.buildPackage (
            coreArgs
            // {
              pname = "dictator";
              cargoArtifacts = dictator-deps;

              DICTATOR_VERSION = version;

              postInstall = ''
                wrapProgram $out/bin/dictator --prefix PATH : ${lib.makeBinPath [ pkgs.pulseaudio ]}
                # Shell completions (clap-generated)
                install -d $out/share/bash-completion/completions
                $out/bin/dictator completion bash > $out/share/bash-completion/completions/dictator

                install -d $out/share/zsh/site-functions
                $out/bin/dictator completion zsh > $out/share/zsh/site-functions/_dictator

                install -d $out/share/fish/vendor_completions.d
                $out/bin/dictator completion fish > $out/share/fish/vendor_completions.d/dictator.fish
              '';

              inherit meta;
            }
          );

          gui = craneLib.buildPackage (
            guiArgs
            // {
              pname = "dictator-gui";
              cargoArtifacts = dictator-gui-deps;

              DICTATOR_VERSION = version;

              postInstall = ''
                rm -f $out/bin/dictator
                # Named for the app id the window reports, so launchers and
                # taskbars match the running window to this entry and its icon.
                install -Dm644 assets/dictator.svg $out/share/icons/hicolor/scalable/apps/org.dictator.Dictator.svg
                install -Dm644 assets/org.dictator.Dictator.desktop $out/share/applications/org.dictator.Dictator.desktop
                wrapProgram $out/bin/dictator-gui \
                  --prefix PATH : ${
                    lib.makeBinPath [
                      pkgs.ffmpeg
                      pkgs.pulseaudio
                    ]
                  } \
                  --prefix LD_LIBRARY_PATH : ${guiLibraryPath}
                wrapProgram $out/bin/dictator-osd --prefix LD_LIBRARY_PATH : ${guiLibraryPath}
                # A suffix, so a session's own wl-copy or xdg-open is used first.
                wrapProgram $out/bin/dictator-capture \
                  --suffix PATH : ${
                    lib.makeBinPath [
                      pkgs.pulseaudio
                      pkgs.wl-clipboard
                      pkgs.xdg-utils
                    ]
                  } \
                  --prefix LD_LIBRARY_PATH : ${guiLibraryPath}
              '';

              meta = meta // {
                description = "Dictator desktop application, overlay and screen capture";
                mainProgram = "dictator-gui";
              };
            }
          );

          # Hex Cleanup Tagger v3.1, the schema-3 ONNX bundle transcript
          # cleanup reads from DICTATOR_CLEANUP_MODEL_DIR.
          cleanup-model = pkgs.fetchzip {
            name = "hex-cleanup-tagger-3";
            url = "https://github.com/anomalyco/hex/releases/download/model-cleanup-tagger-3/HexCleanupTagger-3-onnx.zip";
            stripRoot = true;
            hash = "sha256-U5A90KVT6u5v/DXjyDolvHamnruf7HuoEpl9zsojVyk=";
            meta = {
              description = "Hex Cleanup Tagger v3.1 ONNX bundle for dictator's transcript cleanup";
              homepage = "https://github.com/anomalyco/hex";
              license = lib.licenses.asl20;
            };
          };
        }
      );
      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          commonPackages = with pkgs; [
            python3
            cargo
            rustc
            rustfmt
            clippy
            dbus # Private session bus for notification tests
            rust-analyzer
            ffmpeg
            pulseaudio
            pkg-config
            rustPlatform.bindgenHook # libclang for ffmpeg-sys-next
            libxcb
            fontconfig
            freetype
            libxkbcommon
            wayland
            libGL
            vulkan-loader
            openssl
            libinput # Pointer devices during a screen capture
            udev
          ];
          guiLibraries = with pkgs; [
            libxkbcommon
            wayland
            libGL
            vulkan-loader
            fontconfig
            freetype
            libx11
            libxcb
            libxcursor
            libxi
            libxrandr
          ];
          guiEnvironment = {
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath guiLibraries;
          };
          x11Packages = with pkgs; [
            xclip
            xdotool
          ];
          waylandPackages = with pkgs; [
            wl-clipboard
            wtype
          ];
        in
        {
          default = pkgs.mkShell (
            guiEnvironment
            // {
              buildInputs = commonPackages ++ waylandPackages;
            }
          );
          wayland = pkgs.mkShell (
            guiEnvironment
            // {
              buildInputs = commonPackages ++ waylandPackages;
            }
          );
          x11 = pkgs.mkShell (
            guiEnvironment
            // {
              buildInputs = commonPackages ++ x11Packages;
            }
          );
        }
      );
      homeManagerModules = {
        dictator = import ./nix/home-manager.nix { inherit self; };
        default = self.homeManagerModules.dictator;
      };
    };
}
