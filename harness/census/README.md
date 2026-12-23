# Compile-cost census

Tools for the pass-cost census of 2026-12-23
(`docs/history/2026-12-23-pass-census.md`).

- `census.py`: `perf script` of a frame-pointer backend build, charged to
  phase, pass and leaf class.
- `areas.py`: census rows grouped into areas comparable with LLVM's.
- `llvmleaf.py`: stock rustc's LLVM samples by leaf symbol, same areas.
- `shape.py`: `clif-check bench` per-function dumps (`CLIF_CHECK_FNDUMP`,
  `CLIF_CHECK_COMPILE=1`): per step, total, `b` in time ~ insts^b, the
  share in the largest functions, ns/inst by size.

Recording, as run on big-vps (x86-64 Linux):

```sh
CARGO_TARGET_DIR=target-fp RUSTFLAGS="-C force-frame-pointers=yes" \
  cargo build --release                     # backend with frame pointers
# capture one crate's rustc command line from a cargo -v build, then:
PLIRON_CACHE_DIR=$(mktemp -d) perf record -e instructions:u -c 2000000 \
  --call-graph fp -o pl.data -- <rustc cmd> -Zcodegen-backend=$PWD/target-fp/release/librustc_codegen_pliron.so
perf script -i pl.data -F period,ip,sym,dso | census.py
# per-function shape: record a corpus of the same crate (PLIRON_CORPUS=dir
# with a release backend), then
PLIRON_MEMCACHE=0 PLIRON_STEPCACHE=0 CLIF_CHECK_FP=0 CLIF_CHECK_COMPILE=1 \
  CLIF_CHECK_FNDUMP=fd.tsv clif-check bench dir 1; shape.py fd.tsv
```
