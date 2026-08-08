{
  description = "Smithay: a Wayland compositor library in Rust (with HDR)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";

    # rust-overlay pins the exact Rust toolchain we build against.
    # If you prefer to use nixpkgs' own rustc, just drop it from the inputs
    # and use `pkgs.rustPlatform` / `pkgs.rustc` / `pkgs.cargo` directly.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

        # Pin the toolchain. smithay requires Rust >= 1.85 (edition 2024).
        # Use .stable.latest; downgrade to .fromRustupToolchainFile to pin.
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
          targets = [ "x86_64-unknown-linux-gnu" ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        # ---------------------------------------------------------------------
        # Build-time + link-time dependencies, mirroring the pkg-config
        # requirements the smithay workspace has.
        # ---------------------------------------------------------------------

        nativeBuildInputs = with pkgs; [
          rustToolchain
          pkg-config
          cmake
          # Some of the build.rs scripts (gl_generator, cc) run a compiler.
          gcc
        ];

        buildInputs = with pkgs; [
          # Wayland core
          wayland
          wayland-protocols
          wayland-scanner
          libxkbcommon

          # DRM / KMS
          libdrm
          libgbm # gbm (split out of mesa in recent nixpkgs)
          mesa # driver runtime (EGL_mesa) + headers
          libinput
          udev
          seatd # libseat
          libglvnd # OpenGL / EGL / GLES dispatch (libEGL.so.1, libGLESv2.so.2)

          # Graphics support
          pixman
          vulkan-loader
          vulkan-headers

          # Used by smithay-drm-extras for EDID parsing (added to workspace
          # in HDR-era commits).
          libdisplay-info

          # X11 pieces (needed for the x11 backend + xwayland + winit X11)
          libxcb
          libxcb-util
          libxcb-wm
          libx11
          libxcursor
          libxrandr
          libxi

          # fontconfig (sometimes pulled in transitively by tracing deps)
          fontconfig
          freetype
        ];

        # Runtime libraries that are dlopen'd rather than linked.
        # These go into LD_LIBRARY_PATH for devShell and binary wrappers.
        runtimeLibs = with pkgs; [
          vulkan-loader
          mesa
          libgbm
          libglvnd
          wayland
          libxkbcommon
        ];

        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;

        # ---------------------------------------------------------------------
        # Tools used by anvil/scripts/hdr-test.sh. Split from buildInputs so
        # the package builds don't pull them in — they're only needed in the
        # devShell and in the `hdr-check` wrapper.
        # ---------------------------------------------------------------------

        hdrTools = with pkgs; [
          drm_info          # KMS property inspection (HDR_OUTPUT_METADATA, Colorspace, max bpc)
          edid-decode       # EDID HDR Static Metadata + Colorimetry Data Blocks
          wayland-utils     # wayland-info for protocol advertisement checks
          vulkan-tools      # vkcube, vulkaninfo — HDR test client
          mesa-demos        # glxinfo + glinfo — SDR smoke tests (removed in some releases)
          pciutils          # lspci — GPU identification
          util-linux        # lsblk / mount for seatd / sudo contexts
          jq                # parses `drm_info -j` in hdr-console-test.sh
        ];

        # ---------------------------------------------------------------------
        # Filter the source so nix doesn't rebuild on irrelevant changes.
        # ---------------------------------------------------------------------

        commonSrc = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            let
              baseName = baseNameOf (toString path);
            in
              !(pkgs.lib.hasSuffix ".nix" baseName)
              && !(pkgs.lib.hasPrefix ".cargo" baseName)
              && !(pkgs.lib.hasPrefix "target" baseName)
              && !(pkgs.lib.hasPrefix ".git" baseName)
              && !(pkgs.lib.hasSuffix ".md" baseName && baseName != "README.md" && baseName != "CHANGELOG.md")
              && !(pkgs.lib.hasPrefix "flake" baseName);
        };

        # ---------------------------------------------------------------------
        # Workspace build. Uses the tracked Cargo.lock at the repo root.
        # ---------------------------------------------------------------------

        commonArgs = {
          src = commonSrc;
          inherit nativeBuildInputs buildInputs;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          # Some build.rs scripts write into $OUT_DIR; nothing unusual needed.
          # We do need pkg-config to find the Wayland protocols XML dir.
          PKG_CONFIG_PATH = "${pkgs.wayland-protocols}/share/pkgconfig";
        };

      in {
        # -------------------------------------------------------------------
        # packages
        # -------------------------------------------------------------------

        packages = {
          # The smithay library alone (lib only, no examples).
          smithay = rustPlatform.buildRustPackage (commonArgs // {
            pname = "smithay";
            version = "0.7.0";
            cargoBuildFlags = [ "--lib" "--package" "smithay" ];
            # The library's doctests need a GL context in some cases; skip
            # them and trust the in-tree `cargo test --lib` pass.
            doCheck = false;
            meta = with pkgs.lib; {
              description = "A Wayland compositor library in Rust";
              homepage = "https://smithay.github.io";
              license = licenses.mit;
              platforms = platforms.linux;
            };
          });

          # The anvil reference compositor — run via `nix run .#anvil`.
          # Uses anvil's default feature set (egl + winit + x11 + udev +
          # xwayland), which transitively enables smithay's renderer_gl,
          # renderer_pixman, backend_drm, backend_gbm, and backend_vulkan.
          # anvil itself has no `renderer_*` features — those live on smithay
          # and are pulled in by anvil's `udev` feature.
          anvil = rustPlatform.buildRustPackage (commonArgs // {
            pname = "anvil";
            version = "0.0.1";
            # `buildType = "release"` makes cargoBuildHook pass
            # `--profile release` automatically, so don't add --release here.
            cargoBuildFlags = [ "--package" "anvil" ];
            buildType = "release";
            doCheck = false;

            # Wrap the binary so it finds vulkan-loader / mesa at runtime.
            postFixup = ''
              for bin in $out/bin/*; do
                wrapProgram "$bin" \
                  --prefix LD_LIBRARY_PATH ":" "${LD_LIBRARY_PATH}" \
                  --prefix XKB_CONFIG_ROOT ":" "${pkgs.xkeyboard_config}/share/X11/xkb"
              done
            '';

            nativeBuildInputs = nativeBuildInputs ++ [ pkgs.makeWrapper ];

            meta = with pkgs.lib; {
              description = "Smithay's reference Wayland compositor — HDR demo / test harness";
              homepage = "https://github.com/Smithay/smithay";
              license = licenses.mit;
              platforms = platforms.linux;
              mainProgram = "anvil";
            };
          });

          default = self.packages.${system}.anvil;
        };

        # -------------------------------------------------------------------
        # apps — nix run .#anvil [-- --tty-udev]
        # -------------------------------------------------------------------

        apps = {
          anvil = {
            type = "app";
            program = "${self.packages.${system}.anvil}/bin/anvil";
          };
          default = self.apps.${system}.anvil;
        };

        # -------------------------------------------------------------------
        # devShell — nix develop
        # -------------------------------------------------------------------

        devShells = {
          # Minimal shell with only the HDR inspection tools — useful on a
          # production machine where you want `./anvil/scripts/hdr-test.sh
          # check / probe` but not a full Rust build environment.
          hdr-test = pkgs.mkShell {
            buildInputs = hdrTools;
            shellHook = ''
              echo "HDR inspection tools only"
              echo "  $(drm_info --version 2>&1 | head -1)"
              echo "  edid-decode $(edid-decode --version 2>&1 | head -1)"
              echo "  wayland-info (available)"
              echo "  vulkan-tools: vkcube, vulkaninfo"
              echo
              echo "Usage:  ./anvil/scripts/hdr-test.sh {check|probe|client}"
            '';
          };

          default = pkgs.mkShell {
          inherit nativeBuildInputs;
          buildInputs = buildInputs ++ hdrTools;
          inherit LD_LIBRARY_PATH;

          # So rust-analyzer finds std sources.
          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";

          # Point pkg-config at wayland-protocols' XML dir. Cargo uses
          # `wayland-protocols` the crate (not the system package), so the
          # real need is for libwayland-* and libdrm / libinput / etc.
          PKG_CONFIG_PATH = pkgs.lib.makeSearchPathOutput "dev" "lib/pkgconfig" buildInputs;

          # The whole banner goes to stderr on purpose: `nix develop -c cmd`
          # runs the hook first, and anything it writes to stdout would be
          # prepended to that command's output — which silently corrupts
          # pipelines like `nix develop -c drm_info -j | jq`.
          shellHook = ''
            {
            echo "smithay dev shell"
            echo "  rustc:      $(rustc --version)"
            echo "  cargo:      $(cargo --version)"
            printf "  drm_info:   "; command -v drm_info > /dev/null && echo "ok" || echo "(not installed)"
            printf "  wayland-info: "; command -v wayland-info > /dev/null && echo "ok" || echo "(not installed)"
            printf "  edid-decode: "; command -v edid-decode > /dev/null && echo "ok" || echo "(not installed)"
            printf "  vkcube:     "; command -v vkcube > /dev/null && echo "ok" || echo "(not installed)"
            echo
            echo "Library + tests:"
            echo "  cargo test --lib --features wayland_frontend,backend_drm,renderer_gl,backend_egl"
            echo "  (these are smithay crate features, valid for 'cargo test --lib')"
            echo
            echo "Anvil (HDR demo):"
            echo "  cargo build --release -p anvil"
            echo "  (anvil has no renderer_* features of its own; its default"
            echo "   feature set pulls them in from smithay transitively.)"
            echo "  ./anvil/scripts/hdr-console-test.sh   # automated HDR test (bare TTY)"
            echo
            } >&2
          '';
          };
        };

        # -------------------------------------------------------------------
        # checks — nix flake check
        # -------------------------------------------------------------------

        checks = {
          # Build the library as a smoke test. Full-feature test needs real
          # GL / DRM and isn't suitable for a pure nix build.
          smithay-lib = self.packages.${system}.smithay;

          # Build anvil (full end-to-end: compile + link + wrapper).
          anvil = self.packages.${system}.anvil;

          # Verify the hdr-test.sh script is syntactically valid bash.
          hdr-test-script = pkgs.runCommand "hdr-test-syntax" { } ''
            ${pkgs.bash}/bin/bash -n ${./anvil/scripts/hdr-test.sh}
            touch $out
          '';
        };

        # -------------------------------------------------------------------
        # formatter — nix fmt
        # -------------------------------------------------------------------

        formatter = pkgs.nixpkgs-fmt;
      });
}
