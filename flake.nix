{
  description = "Sloplight client";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs {
        inherit system;
        overlays = [
          (final: prev: prev.lib.optionalAttrs prev.stdenv.hostPlatform.isDarwin {
            sdl3 = prev.sdl3.overrideAttrs (o: { patches = (o.patches or [ ]) ++ [ ./nix/sdl3_cocoa_relative_mode.patch ]; doCheck = false; });
          })
        ];
      }));
      cargoSrc = nixpkgs.lib.fileset.toSource {
        root = ./.;
        # (what the helper embeds or builds from the C++ client)
        fileset = nixpkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./crates ./moonlight-common-c ./client/app/SDL_GameControllerDB/gamecontrollerdb.txt ./.cargo ./client/app/ModeSeven.ttf ./client/pyrowave/pyrowave/metal ];
      };
      cargoLock = {
        lockFile = ./Cargo.lock;
        # GPUI comes from Zed's repository at the commit the lockfile pins
        allowBuiltinFetchGit = true;
      };
    in
    {
      packages = forAll (pkgs:
        let
          # Upstream's prebuilt FFmpeg carries the same patch: VideoToolbox decodes into
          # OpenGL-compatible buffers otherwise, ~3 ms more per 4K frame on Apple silicon
          ffmpeg = if pkgs.stdenv.hostPlatform.isDarwin
            then pkgs.ffmpeg_8.overrideAttrs (o: { patches = (o.patches or [ ]) ++ [ ./nix/ffmpeg_metal_vt.patch ]; doCheck = false; })
            else pkgs.ffmpeg_8;
        in
        rec {
        # The desk windows of app-window streaming (Rust, crates/deskwm): a static
        # library the helper links on macOS.
        deskwm = pkgs.rustPlatform.buildRustPackage {
          pname = "deskwm";
          version = "0.1.0";
          src = cargoSrc;
          inherit cargoLock;
          cargoBuildFlags = [ "-p" "deskwm" ];
          buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];
          doCheck = false;
          installPhase = ''
            runHook preInstall
            mkdir -p $out/lib $out/include
            cp "$(find target -path '*/release/libdeskwm.a' | head -n 1)" $out/lib/libdeskwm.a
            cp crates/deskwm/deskwm.h $out/include/
            runHook postInstall
          '';
        };
        # The protocol library behind Limelight.h (Rust, crates/moonlight-common)
        moonlight-common = pkgs.rustPlatform.buildRustPackage {
          pname = "moonlight-common";
          version = "0.1.0";
          src = cargoSrc;
          inherit cargoLock;
          cargoBuildFlags = [ "-p" "moonlight-common" ];
          doCheck = false;
          installPhase = ''
            runHook preInstall
            mkdir -p $out/lib
            cp "$(find target -path '*/release/libmoonlight_common.a' | head -n 1)" $out/lib/
            runHook postInstall
          '';
        };
        # Reuse the nixpkgs derivation (qmake + pkg-config, CONFIG+=disable-prebuilts)
        moonlight-qt = (pkgs.moonlight-qt.override { ffmpeg_8 = ffmpeg; }).overrideAttrs (old: {
          version = "6.1.0-sloplight";
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [ ./client ./moonlight-common-c ./crates/deskwm/deskwm.h ];
          };
          sourceRoot = "source/client";
          # Upstream master already contains the fix that nixpkgs patches in
          patches = [ ];
          # The FP16 Metal shaders need the simd half types from the macOS 15 SDK;
          # nixpkgs' default darwin SDK is still 14.4.
          buildInputs = old.buildInputs
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];
          # Upstream's MoltenVK HDR path needs a libplacebo newer than nixpkgs has
          # (PL_COLOR_TRC_SCRGB). Metal is the primary renderer on macOS anyway, so
          # build without the Vulkan renderer there.
          qmakeFlags = old.qmakeFlags ++ [ "COMMON_LIB=${moonlight-common}/lib/libmoonlight_common.a" ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ "CONFIG+=disable-libplacebo" "DESKWM_LIB=${deskwm}/lib/libdeskwm.a" ];
        });
        # The Rust streaming helper (crates/stream-helper), selected in the launcher
        # with SLOPLIGHT_HELPER until it replaces the C++ one
        stream-helper = pkgs.rustPlatform.buildRustPackage {
          pname = "stream-helper";
          version = "0.1.0";
          src = cargoSrc;
          inherit cargoLock;
          cargoBuildFlags = [ "-p" "stream-helper" ];
          nativeBuildInputs = [ pkgs.pkg-config pkgs.rustPlatform.bindgenHook ];
          buildInputs = [ pkgs.sdl3 pkgs.sdl3-ttf ffmpeg pkgs.libopus ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];
          doCheck = false;
        };
        # The GPUI launcher. Built with cargoLock so no vendor hash is needed.
        sloplight = pkgs.rustPlatform.buildRustPackage {
          pname = "sloplight";
          version = "0.1.0";
          src = cargoSrc;
          inherit cargoLock;
          cargoBuildFlags = [ "-p" "sloplight" ];
          nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.cmake ];
          buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.fontconfig pkgs.freetype pkgs.libxkbcommon pkgs.wayland pkgs.xorg.libX11 pkgs.xorg.libxcb pkgs.vulkan-loader ];
          # GPUI's macOS crate reads its sibling crates at ../gpui (Zed's tree);
          # vendored crates are named with their version, so give the Zed ones
          # their plain names too
          preBuild = ''
            for d in "$NIX_BUILD_TOP"/cargo-vendor-dir/gpui*-*; do
              n="$(basename "$d")"; ln -sfn "$n" "$NIX_BUILD_TOP/cargo-vendor-dir/''${n%-*}"
            done
          '';
          # Point the launcher at the streaming helper from this flake
          postInstall = ''
            wrapProgram $out/bin/sloplight --set-default SLOPLIGHT_HELPER ${moonlight-qt}/bin/moonlight
          '';
          doCheck = false;
        };
        default = moonlight-qt;
      });

      apps = forAll (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.system}.default}/bin/moonlight";
        };
        sloplight = {
          type = "app";
          program = "${self.packages.${pkgs.system}.sloplight}/bin/sloplight";
        };
      });

      # Incremental development builds:
      #   nix develop
      #   cd client && qmake6 moonlight-qt.pro CONFIG+=disable-prebuilts && make -j$(nproc)
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.system}.default self.packages.${pkgs.system}.stream-helper ];
          packages = [ pkgs.qt6.qttools pkgs.cargo pkgs.rustc pkgs.rust-analyzer ];
          shellHook = ''
            export QT_PLUGIN_PATH=${pkgs.qt6.qtbase}/${pkgs.qt6.qtbase.qtPluginPrefix}:${pkgs.qt6.qtsvg}/${pkgs.qt6.qtbase.qtPluginPrefix}:${pkgs.qt6.qtdeclarative}/${pkgs.qt6.qtbase.qtPluginPrefix}
            export QML2_IMPORT_PATH=${pkgs.qt6.qtdeclarative}/${pkgs.qt6.qtbase.qtQmlPrefix}
          '';
        };
      });
    };
}
