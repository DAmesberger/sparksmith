{
  description = "Sparksmith — development shell with the pinned Rust toolchain for `cargo xtask ci`";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # The exact toolchain in rust-toolchain.toml, including clippy, rustfmt and the
    # wasm32 target that `cargo xtask ci` checks. nixpkgs' rustc has no wasm target.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );

      # rustup has no MSVC C compiler outside Windows; the GNU target compiles the same
      # `cfg(windows)` code.
      windowsTarget = "x86_64-pc-windows-gnu";

      # Native Windows MSVC target cross-compiled and linked on Linux via `cargo-xwin`.
      windowsMsvcTarget = "x86_64-pc-windows-msvc";

      # The Apple target `cargo check` uses on Linux for the macOS-only code.
      macosTarget = "aarch64-apple-darwin";

      # Linux only (adapted from Solidcraft's flake): winit dlopens Wayland/X11, wgpu
      # loads EGL/Vulkan and rfd reaches the desktop portal through libdbus. macOS
      # uses AppKit and Metal and needs none of these.
      runtimeLibs =
        pkgs:
        pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
          with pkgs;
          [
            wayland
            libxkbcommon
            libglvnd
            vulkan-loader
            dbus
            libx11
            libxcursor
            libxi
            libxrandr
            libxrender
            libxext
            libxcb
          ]
        );
    in
    {
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          name = "sparksmith";
          packages = [
            (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            pkgs.git
            pkgs.sccache
            # A tool, not a dependency: the dev board's authoring and rebase
            # scripts (examples/esp32-s31-devboard/regenerate.sh --rebase).
            pkgs.python3
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.pkg-config
            pkgs.cargo-nextest
          ];
          LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux (
            "${pkgs.lib.makeLibraryPath (runtimeLibs pkgs)}:/run/opengl-driver/lib"
          );
          shellHook = ''
            # A separate target directory keeps this toolchain's cache apart from rustup's,
            # unless the caller already chose one (for example a target shared by worktrees).
            export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-target/nix}"
            # sccache shares compiled crates across worktrees and target directories.
            # Set RUSTC_WRAPPER to an empty string to build without it.
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
            # Our own sccache server and cache: sccache's default port (4226) is
            # anybody's, and a server another project started there would take our
            # compilations into its cache and ignore our base directories.
            export SCCACHE_SERVER_PORT="''${SCCACHE_SERVER_PORT:-4256}"
            export SCCACHE_DIR="''${SCCACHE_DIR:-$HOME/.cache/sparksmith-sccache}"
            export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-60G}"
            # Paths under these directories are made relative before hashing, so the same
            # crate compiled in another worktree or target directory is a cache hit. The
            # sccache server reads them when it starts: after adding a worktree, run
            # `sccache --stop-server` once in this shell (it stops the server on our
            # port only) so the next build picks the new list up.
            if [ -z "''${SCCACHE_BASEDIRS:-}" ]; then
              dirs=$(git worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p' | tr '\n' ':')
              case "$CARGO_TARGET_DIR" in /*) dirs="$dirs$CARGO_TARGET_DIR:" ;; esac
              export SCCACHE_BASEDIRS="''${dirs%:}"
            fi
            # A machine can force every build through its shared build slots by putting a
            # cargo stand-in in ~/.local/share/build-slot/bin; it then comes before the toolchain.
            if [ -d "$HOME/.local/share/build-slot/bin" ]; then export PATH="$HOME/.local/share/build-slot/bin:$PATH"; fi
            echo "sparksmith: $(rustc --version); run cargo xtask ci"
          '';
        };
        # `cargo xtask windows-check`: the same toolchain with the Windows target, and a
        # MinGW C compiler for the C that some dependencies' build scripts compile.
        windows = pkgs.mkShell {
          name = "sparksmith-windows";
          packages = [
            ((pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
              targets = [ windowsTarget ];
            })
            pkgs.git
            pkgs.sccache
          ];
          depsBuildBuild = [ pkgs.pkgsCross.mingwW64.stdenv.cc ];
          CC_x86_64_pc_windows_gnu = "x86_64-w64-mingw32-gcc";
          CXX_x86_64_pc_windows_gnu = "x86_64-w64-mingw32-g++";
          AR_x86_64_pc_windows_gnu = "x86_64-w64-mingw32-ar";
          CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "x86_64-w64-mingw32-gcc";
          shellHook = ''
            export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-target/nix-windows}"
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
            export SCCACHE_SERVER_PORT="''${SCCACHE_SERVER_PORT:-4256}"
            export SCCACHE_DIR="''${SCCACHE_DIR:-$HOME/.cache/sparksmith-sccache}"
            export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-60G}"
            # A machine can force every build through its shared build slots by putting a
            # cargo stand-in in ~/.local/share/build-slot/bin; it then comes before the toolchain.
            if [ -d "$HOME/.local/share/build-slot/bin" ]; then export PATH="$HOME/.local/share/build-slot/bin:$PATH"; fi
            echo "sparksmith: $(rustc --version) for ${windowsTarget}; run cargo xtask windows-check"
          '';
        };
        # Cross-compile and link native Windows MSVC packages (`x86_64-pc-windows-msvc`)
        # on Linux via `cargo-xwin` + `clang-cl` + `lld-link` (`-Ctarget-feature=+crt-static`).
        windows-msvc = pkgs.mkShell {
          name = "sparksmith-windows-msvc";
          packages = [
            ((pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
              targets = [ windowsMsvcTarget ];
            })
            pkgs.cargo-xwin
            pkgs.llvmPackages.clang-unwrapped
            pkgs.lld
            pkgs.llvmPackages.llvm
            pkgs.git
            pkgs.sccache
          ];
          shellHook = ''
            export XWIN_CACHE_DIR="''${XWIN_CACHE_DIR:-''${CARGO_TARGET_DIR:-$HOME/.cache}/xwin-cache}"
            export XWIN_ACCEPT_LICENSE="''${XWIN_ACCEPT_LICENSE:-yes}"
            export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-target/nix-windows-msvc}"
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
            export SCCACHE_SERVER_PORT="''${SCCACHE_SERVER_PORT:-4256}"
            export SCCACHE_DIR="''${SCCACHE_DIR:-$HOME/.cache/sparksmith-sccache}"
            export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-60G}"
            if [ -z "''${SCCACHE_BASEDIRS:-}" ]; then
              dirs=$(git worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p' | tr '\n' ':')
              case "$CARGO_TARGET_DIR" in /*) dirs="$dirs$CARGO_TARGET_DIR:" ;; esac
              export SCCACHE_BASEDIRS="''${dirs%:}"
            fi
            # A machine can force every build through its shared build slots by putting a
            # cargo stand-in in ~/.local/share/build-slot/bin; it then comes before the toolchain.
            if [ -d "$HOME/.local/share/build-slot/bin" ]; then export PATH="$HOME/.local/share/build-slot/bin:$PATH"; fi
            echo "sparksmith: $(rustc --version) for ${windowsMsvcTarget} (cargo-xwin)"
          '';
        };
        # Portable Linux x86_64 release builds targeting glibc 2.35 (`x86_64-unknown-linux-gnu.2.35`)
        # via `cargo-zigbuild` + `zig`.
        linux-release = pkgs.mkShell {
          name = "sparksmith-linux-release";
          packages = [
            (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            pkgs.cargo-zigbuild
            pkgs.zig
            pkgs.git
            pkgs.sccache
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.pkg-config
            pkgs.gnutar
            pkgs.xz
          ];
          shellHook = ''
            _zig_base="''${CARGO_TARGET_DIR:-$HOME/.cache}"
            export ZIG_GLOBAL_CACHE_DIR="''${ZIG_GLOBAL_CACHE_DIR:-$_zig_base/zig-global-cache}"
            export ZIG_LOCAL_CACHE_DIR="''${ZIG_LOCAL_CACHE_DIR:-$_zig_base/zig-local-cache}"
            export CARGO_ZIGBUILD_CACHE_DIR="''${CARGO_ZIGBUILD_CACHE_DIR:-$_zig_base/cargo-zigbuild-cache}"
            unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER
            export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-target/nix-linux-release}"
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
            export SCCACHE_SERVER_PORT="''${SCCACHE_SERVER_PORT:-4256}"
            export SCCACHE_DIR="''${SCCACHE_DIR:-$HOME/.cache/sparksmith-sccache}"
            export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-60G}"
            if [ -z "''${SCCACHE_BASEDIRS:-}" ]; then
              dirs=$(git worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p' | tr '\n' ':')
              case "$CARGO_TARGET_DIR" in /*) dirs="$dirs$CARGO_TARGET_DIR:" ;; esac
              export SCCACHE_BASEDIRS="''${dirs%:}"
            fi
            # A machine can force every build through its shared build slots by putting a
            # cargo stand-in in ~/.local/share/build-slot/bin; it then comes before the toolchain.
            if [ -d "$HOME/.local/share/build-slot/bin" ]; then export PATH="$HOME/.local/share/build-slot/bin:$PATH"; fi
            echo "sparksmith: $(rustc --version) for linux-release (cargo-zigbuild + zig $(zig version))"
          '';
        };
        # A type check of the macOS code (`cfg(target_os = "macos")`) on Linux: the same
        # toolchain with the Apple target. It checks; it links nothing and runs nothing.
        macos = pkgs.mkShell {
          name = "sparksmith-macos";
          packages = [
            ((pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
              targets = [ macosTarget ];
            })
            pkgs.git
            pkgs.sccache
            # A C compiler for the Apple target with its own macOS headers, for the C that
            # some dependencies' build scripts compile (no Apple SDK on Linux).
            pkgs.zig
          ];
          CC_aarch64_apple_darwin = "cc-apple";
          AR_aarch64_apple_darwin = "ar-apple";
          shellHook = ''
            export PATH="$PWD/tools/macos-check:$PATH"
            export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-target/nix-macos}"
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
            export SCCACHE_SERVER_PORT="''${SCCACHE_SERVER_PORT:-4256}"
            export SCCACHE_DIR="''${SCCACHE_DIR:-$HOME/.cache/sparksmith-sccache}"
            export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-60G}"
            # A machine can force every build through its shared build slots by putting a
            # cargo stand-in in ~/.local/share/build-slot/bin; it then comes before the toolchain.
            if [ -d "$HOME/.local/share/build-slot/bin" ]; then export PATH="$HOME/.local/share/build-slot/bin:$PATH"; fi
            echo "sparksmith: $(rustc --version) for ${macosTarget}"
          '';
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
