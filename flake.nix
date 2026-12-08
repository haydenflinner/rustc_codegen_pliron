{
  description = "big-vps build/test environment for rustc_codegen_pliron";

  # These are the same nixpkgs and rust-overlay revisions the dsa lane is
  # using on big-vps. rust-overlay carries the exact rustup nightly manifest,
  # including rustc-dev, so no generic-glibc rustup binaries are needed.
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/c555305170f8bdcc9d420912c04cdf3d6d61d08c";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/3634862b2b099c01fad1fad1be7896458f22a279";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };

      rustToolchain = pkgs.rust-bin.nightly."2026-10-22".default.override {
        extensions = [ "rust-src" "rustc-dev" "llvm-tools-preview" ];
        # wasm32-wasip1 is used by the UI/wasm harnesses. Do not add Linux
        # cross targets here lightly: rust-overlay treats rustc-dev as a
        # multi-target extension, so x86_64-unknown-linux-musl downloads a
        # second ~660 MiB rustc-dev component.
        targets = [
          "wasm32-unknown-unknown"
          "wasm32-wasip1"
        ];
      };

      # A narrow rustup compatibility shim. The project invokes plain
      # `rustc`/`cargo` almost everywhere, but a few harness and self-host
      # scripts use rustup's `+toolchain` or `rustup run` spelling. There is
      # exactly one toolchain here; refuse every other toolchain rather than
      # silently compiling with the wrong one.
      rustupCompat = pkgs.symlinkJoin {
        name = "pliron-rustup-compat";
        paths = [
          (pkgs.writeShellScriptBin "rustc" ''
            case "''${1:-}" in
              +nightly-2026-10-22) shift ;;
              +*) echo "rustc shim: only +nightly-2026-10-22 is installed" >&2; exit 2 ;;
            esac
            exec ${rustToolchain}/bin/rustc "$@"
          '')
          (pkgs.writeShellScriptBin "cargo" ''
            case "''${1:-}" in
              +nightly-2026-10-22) shift ;;
              +*) echo "cargo shim: only +nightly-2026-10-22 is installed" >&2; exit 2 ;;
            esac
            exec ${rustToolchain}/bin/cargo "$@"
          '')
          (pkgs.writeShellScriptBin "rustup" ''
            cmd="''${1:-}"
            case "$cmd" in
              target)
                if [ "''${2:-}" = list ] && [ "''${3:-}" = --installed ]; then
                  printf '%s\n' x86_64-unknown-linux-gnu wasm32-unknown-unknown wasm32-wasip1
                  exit 0
                fi
                if [ "''${2:-}" = add ]; then
                  case "''${3:-}" in
                    wasm32-unknown-unknown|wasm32-wasip1) exit 0 ;;
                    *) echo "rustup shim: target ''${3:-} is not installed" >&2; exit 1 ;;
                  esac
                fi
                ;;
              run)
                if [ "''${2:-}" != nightly-2026-10-22 ]; then
                  echo "rustup shim: only nightly-2026-10-22 is installed" >&2
                  exit 2
                fi
                shift 2
                tool="''${1:-}"
                [ -n "$tool" ] || { echo "rustup shim: missing command" >&2; exit 2; }
                shift
                exec ${rustToolchain}/bin/"$tool" "$@"
                ;;
              which)
                tool="''${2:-rustc}"
                exec printf '%s\n' ${rustToolchain}/bin/"$tool"
                ;;
              show)
                printf 'nightly-2026-10-22 (big-vps nix shim)\n'
                exit 0
                ;;
            esac
            echo "rustup shim: unsupported arguments: $*" >&2
            exit 2
          '')
        ];
      };
    in
    {
      packages.${system} = {
        inherit rustToolchain rustupCompat;
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = [
          rustupCompat
          rustToolchain
          pkgs.gcc
          pkgs.git
          pkgs.python3
          pkgs.nodejs_26
          pkgs.wabt
          pkgs.wasmtime
          pkgs.binaryen
          pkgs.llvmPackages.llvm
          pkgs.pkg-config
          pkgs.cmake
          pkgs.coreutils
          pkgs.diffutils
          pkgs.findutils
          pkgs.gnugrep
          pkgs.gnused
          pkgs.gawk
        ];

        shellHook = ''
          export PATH="${rustupCompat}/bin:$PATH"
          host_triple="$(${rustToolchain}/bin/rustc -vV | sed -n 's/^host: //p')"
          rust_sysroot="$(${rustToolchain}/bin/rustc --print sysroot)"
          export PATH="$rust_sysroot/lib/rustlib/$host_triple/bin:$PATH"
          echo "pliron big-vps shell: $(${rustToolchain}/bin/rustc --version)"
          echo "tools: $(node --version), $(python3 --version), wasm-objdump $(wasm-objdump --version 2>/dev/null | head -1)"
        '';
      };
    };
}
