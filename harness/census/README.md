# Compile-cost census

Tools for the pass-cost census of 2026-12-23
(`docs/history/2026-12-23-pass-census.md`).

- `census.py`: `perf script` of a frame-pointer backend build, charged to
  phase, pass and leaf class.
- `areas.py`: census rows grouped into areas comparable with LLVM's.
- `llvmleaf.py`: stock rustc's LLVM samples by leaf symbol, same areas.
- `capture.py`: one crate's rustc line, captured once from a stock cargo
  build (`setup rg|polars_core|syn`, saved with its stock-built
  dependencies under `target/census/<crate>/`) and replayed: `stat`
  (insn:u/insn:k/faults on Linux, instructions/RSS on macOS, an output
  hash), `--record OUT` (the perf recipe below), `cmd` (the shell line).
- `smallfn.py`: per-function cost by function size on generated crates,
  stock against pliron, the frontend (`--emit=metadata`) subtracted.
- `shape.py`: `clif-check bench` per-function dumps (`CLIF_CHECK_FNDUMP`,
  `CLIF_CHECK_COMPILE=1`): per step, total, `b` in time ~ insts^b, the
  share in the largest functions, ns/inst by size.

Recording, as run on big-vps (x86-64 Linux):

```sh
CARGO_TARGET_DIR=target-fp RUSTFLAGS="-C force-frame-pointers=yes" \
  cargo build --release                     # backend with frame pointers
harness/census/capture.py setup rg          # once: fetch, stock deps, capture
harness/census/capture.py stat rg --backend stock
harness/census/capture.py stat rg           # target/release backend, cold step cache
PERF=perf harness/census/capture.py stat rg --backend target-fp/release/librustc_codegen_pliron.so \
  --record pl.data                          # perf record -e instructions:u -c 2000000 --call-graph fp
perf script -i pl.data -F period,ip,sym,dso | census.py
# per-function shape: record a corpus of the same crate
harness/census/capture.py stat rg PLIRON_CORPUS=$PWD/dir PLIRON_MEMCACHE=0
PLIRON_MEMCACHE=0 PLIRON_STEPCACHE=0 CLIF_CHECK_FP=0 CLIF_CHECK_COMPILE=1 \
  CLIF_CHECK_FNDUMP=fd.tsv clif-check bench dir 1; shape.py fd.tsv
```
