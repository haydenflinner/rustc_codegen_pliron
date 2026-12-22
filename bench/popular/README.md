# Popular crates: runtime against stock rustc

One small driver crate per library, each pinned to an exact version with
its `Cargo.lock` committed. `<bin> ITERS` runs a deterministic CPU-bound
workload ITERS times and prints `chk <checksum> ns <timed ns>`. Inputs are
generated in-process from fixed seeds: there is no filesystem and no
network work, so the numbers measure generated code, not IO.

| dir | library (pin) | workload |
|---|---|---|
| `ripgrep` | grep-searcher 0.1.18, grep-regex 0.1.15 | ripgrep's search core over a 2 MiB in-memory corpus, five patterns (literal, `(?i)`, alternation with `\b`, `\w+ing\b`, a class sequence) |
| `rayon` | rayon 1.12.0 | map/filter/reduce, chunked f64 sum, collect + `par_sort_unstable`, `join` recursion; **one worker** (`POPULAR_THREADS`, default 1): idle workers spin, and their instructions are not deterministic |
| `blake3` | blake3 1.8.9, `pure` | 4 MiB one-shot and incremental, short keyed messages, derive-key XOF. `pure`: without it the build script links C NEON (aarch64) or C/asm (x86-64), the same object on both sides |
| `zstd` | **ruzstd 0.9.1** | decode a 2 MiB text stream, compress at `Fastest`. The `zstd` crate binds the C libzstd: nothing for the backend to compile |
| `image` | image 0.25.10, `png` only | Lanczos3 down, Triangle up, blur, RGBA to luma/RGB, PNG encode and decode in memory |
| `arrow` | **arrow 60.2.0** (no IO features) | 1M-row columns: add/mul, sum/min/max, compare + filter, cast, sort + take, string length and `LIKE`. Stands in for polars/arrow2: arrow2 is unmaintained, polars runs kernels on a rayon pool |
| `csv` | csv 1.4.0 (+ serde) | ~4 MiB generated CSV: byte records, string records, serde rows written back with `csv::Writer` |
| `sha2` | sha2 0.11.3 | SHA-256 and SHA-512 of 1 MiB, SHA-256 of many 61-byte messages (aarch64: the crypto-extension path) |
| `httparse` | httparse 1.10.1 | a large request, a response and a small POST, 20,000 times |
| `tokio` | tokio 1.55.0, `rt` + `sync` | current-thread runtime: mpsc ping-pong, `JoinSet` fan-out with `yield_now`, oneshot hand-offs, contended async `Mutex`. With a task always ready the scheduler never parks, so the count is deterministic (±0.15%, like the others) |

## Tools

- `run.py [CRATE..] [--side NAME:K=V,..] [--rounds N]`: builds each crate
  with stock rustc and with the backend (the keyed path of
  `harness/backend_path.py`), runs both at ITERS and 2·ITERS, interleaved,
  and prints instructions, cycles and wall time per iteration as ratios to
  LLVM. Instructions are primary; see the docstring for the estimator.
  Every side's checksum must equal LLVM's.
- `irdiff.py CRATE --iters K --sub [--fn F]`: exact executed instructions
  per function and per source line (callgrind, aarch64-linux-musl in
  docker), LLVM against pliron, `counts(2K) - counts(K)`. Built on
  `bench/heldout/irdiff.py`.

Results and the genus of each gap: `docs/history/2026-12-22-popular-crates.md`.
