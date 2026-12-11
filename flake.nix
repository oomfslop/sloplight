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
        fileset = nixpkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./crates ./moonlight-common-c ./.cargo ];
      };
      # What GPUI links or loads at run time
      getLinuxLibs = pkgs: pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.fontconfig pkgs.freetype pkgs.libxkbcommon pkgs.wayland pkgs.libx11 pkgs.libxcb pkgs.vulkan-loader ];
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
        # The streaming helper the launcher runs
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
          nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.cmake pkgs.copyDesktopItems ];
          buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ]
            ++ getLinuxLibs pkgs;
          desktopItems = [
            (pkgs.makeDesktopItem {
              name = "com.sloplight.moonlight";
              desktopName = "Sloplight";
              exec = "sloplight";
              icon = "com.sloplight.moonlight";
              categories = [ "Game" "Network" ];
            })
          ];
          # GPUI's macOS crate reads its sibling crates at ../gpui (Zed's tree);
          # vendored crates are named with their version, so give the Zed ones
          # their plain names too
          preBuild = ''
            for d in "$NIX_BUILD_TOP"/cargo-vendor-dir/gpui*-*; do
              n="$(basename "$d")"; ln -sfn "$n" "$NIX_BUILD_TOP/cargo-vendor-dir/''${n%-*}"
            done
          '';
          postInstall = ''
            wrapProgram $out/bin/sloplight --set-default SLOPLIGHT_HELPER ${stream-helper}/bin/sloplight-stream
          '' + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            install -D crates/launcher/assets/moonlight.svg $out/share/icons/hicolor/scalable/apps/com.sloplight.moonlight.svg
          '';
          postFixup = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            patchelf --add-rpath ${pkgs.lib.makeLibraryPath (getLinuxLibs pkgs)} $out/bin/.sloplight-wrapped
          '';
          doCheck = false;
        };
        default = sloplight;
      });

      apps = forAll (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.system}.default}/bin/sloplight";
        };
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = with self.packages.${pkgs.system}; [ sloplight stream-helper ];
          packages = [ pkgs.cargo pkgs.rustc pkgs.clippy pkgs.rust-analyzer ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.macdylibbundler ];
          LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux (pkgs.lib.makeLibraryPath (getLinuxLibs pkgs));
        };
      });
    };
}
