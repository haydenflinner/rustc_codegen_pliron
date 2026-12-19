#!/usr/bin/env bash
# wasm leg of bench/: the kernels in bench/benches compiled to
# wasm32-unknown-unknown twice — stock rustc (LLVM + wasm-ld) and the
# pliron backend (+ pliron-wasm-ld) — then timed in node by run.mjs.
#   bench/wasm/run.sh            # all kernels
#   bench/wasm/run.sh tokenize   # subset by name filter
# r[verify verify.perf.runtime]
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT=$PWD

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) lib=rustc_codegen_pliron.dll ;;
  Darwin)               lib=librustc_codegen_pliron.dylib ;;
  *)                    lib=librustc_codegen_pliron.so ;;
esac

cargo build  # the backend dylib
cargo build -q --release --manifest-path tools/pliron-wasm-ld/Cargo.toml
WLD=$ROOT/tools/pliron-wasm-ld/target/release/pliron-wasm-ld
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) WLD=$(cygpath -m "$(cygpath -u "$WLD.exe")") ;; esac

# Cargo mangles RUSTFLAGS containing POSIX-spelled paths; spell ROOT
# Windows-style for the -Zcodegen-backend/-Clinker flags below.
WROOT=$ROOT
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) WROOT=$(cygpath -m "$ROOT") ;; esac

# LLVM: prebuilt wasm32 std, rustc's own wasm-ld invocation.
(cd bench/wasm &&
  CARGO_TARGET_DIR=$ROOT/target/wasm-bench-llvm \
  cargo build -q --release --target wasm32-unknown-unknown)

# pliron: std and the kernels all go through the backend — prebuilt std
# rlibs hold wasm-ld objects pliron-wasm-ld cannot read, so -Zbuild-std
# rebuilds them (same reason as tests/wasm/run.sh). Cargo does not track
# the backend dylib or PLIRON_* variables, so the flag names a keyed copy of
# the dylib (harness/backend_path.py): the target dir is reused, cargo
# recompiles when the dylib or a knob changed and only then, and --gc drops
# the units of the previous backend. Where the helper cannot run, the
# target dir starts fresh as it always did.
# std crates build at one codegen unit, as rustup's prebuilt std does
# (bootstrap's `codegen-units-std = 1`): at the release default of 16,
# non-`#[inline]` std helpers land in other CGUs and can't inline —
# dragon::format_exact's per-digit `Big::cmp` stayed an out-of-line
# call, +22% vs +15% on strwork. The kernel crate keeps the default.
# Also match bootstrap's `--remap-path-prefix` for std source paths
# (`/rustc/<commit-hash>/...` instead of the local rustup sysroot path).
SYSROOT=$(rustc --print sysroot)
RUSTC_HASH=$(rustc -vV | awk '/^commit-hash:/{print $2}')
if ! BE=$("$ROOT/harness/backend_path.py" --dylib "$ROOT/target/debug/$lib" --gc "$ROOT/target/wasm-bench"); then
  BE=$WROOT/target/debug/$lib
  rm -rf "$ROOT/target/wasm-bench"
fi
(cd bench/wasm &&
  CARGO_TARGET_DIR=$ROOT/target/wasm-bench \
  RUSTFLAGS="-Zcodegen-backend=$BE -Clinker=$WLD --remap-path-prefix=$SYSROOT/lib/rustlib/src/rust=/rustc/$RUSTC_HASH" \
  cargo build -q --release --target wasm32-unknown-unknown \
  -Zbuild-std=std,panic_abort \
  --config 'profile.release.package."*".codegen-units=1')

exec node "$ROOT/bench/wasm/run.mjs" \
  "$ROOT/target/wasm-bench-llvm/wasm32-unknown-unknown/release/wasmbench.wasm" \
  "$ROOT/target/wasm-bench/wasm32-unknown-unknown/release/wasmbench.wasm" "$@"
