# GitHub Actions CI Benchmarking

Uncontended cross-platform parity benchmarking in [`.github/workflows/parity-bench.yml`](../.github/workflows/parity-bench.yml), removing dependence on shared `big-vps` load for timing, compile-time, size, and Windows regression checks.

## What runs

| Job | Runner | Trigger | Workload | Live wall time |
|---|---|---|---|---:|
| `linux-x86_64` | `ubuntu-latest` | `push` to `main` (non-doc) + `workflow_dispatch` | `cargo build --release`, `ctime-v3` (14 inputs, med/3), `popular-10` (10 crates, 3 interleaved rounds, checksum-verified) | **11.5–15 min** |
| `windows-x86_64` | `windows-latest` | `push` to `main` (non-doc) + `workflow_dispatch` | `cargo build --release`, `--release` unit tests (`pliron-cfg`, `pliron-clif-opt --lib`), 6 `test.sh` smoke stanzas via Git Bash (`nostd`, `std`, `unwind`, `asm`, `ehomit`, `wasm_smoke`), MSVC-free `mkwinlibs` + `PLIRON_CRTFREE=1` compile & run, `ctime-v3` (14 inputs, med/2), `popular-10` (10 crates, 3 interleaved rounds) | **~38 min** |
| `macos-aarch64` | `macos-15` | `workflow_dispatch` (`run_macos: true`, default) | `cargo build --release`, `ctime-v3` (14 inputs, med/3), `popular-10` (10 crates, 3 interleaved rounds) | **~20 min** |

### Design & budget choices

- **Keyed backend path & caching**: `bench/popular/run.py` builds through `harness/backend_path.py`, and each job caches `~/.cargo/registry`, `~/.cargo/git/db`, `target/release`, and `target/ctime-deps` (total ~1–1.5 GB/OS, safely under GitHub's 10 GB repo cache cap). `target/popular` is intentionally not cached to avoid thrashing the cap.
- **Release dylib everywhere**: `ctime-v3` requires the release dylib (`dev`/`fast` skews compile time ~1.3×). Windows reuses `--release` for both `test.sh` (`PLIRON_PROFILE=release TEST_NOBUILD=1`) and unit tests (`cargo test --release ...`), saving ~9 minutes of duplicate debug Cranelift compilation per run.
- **Pinned `ctime-v3` sources**: `harness/ctime.py --fetch` populates `~/.cargo/registry` with all 28 pinned crates (including `regex-syntax 0.8.9` and `serde_derive 1.0.228`) automatically on cold runners.
- **Push concurrency**: `cancel-in-progress: true` on `push` cancels superseded runs during rapid multi-lane commits; `workflow_dispatch` runs are never auto-cancelled.
- **macOS runner economics**: standard runners on this public fork are `$0`, but GitHub caps concurrent macOS jobs (5/account) and annotates capacity-driven queue delays on `macos-15`. Keeping `macos-15` on `workflow_dispatch` avoids queue congestion on rapid pushes while providing on-demand Apple Silicon numbers whenever needed.
- **PMU availability**: hosted VM runners (`ubuntu-latest` Hyper-V, `windows-latest`, `macos-15` Apple Virtualization) do not expose hardware PMU instruction counters. `bench/popular/run.py` auto-detects PMU support (`/usr/bin/time -l` on bare-metal macOS, `perf stat` on PMU-enabled Linux) and falls back cleanly to interleaved, order-flipped wall-clock timing on VMs. `big-vps` remains the authority for exact callgrind instruction counts.
- **CubeCL card**: requires the external `cubecl`/`cubek` forks and `tracel-llvm-bundler` (LLVM 23, [`cubecl-burn.md`](cubecl-burn.md)), so it stays out of the standalone CI workflow.
- **Windows regression policy**: Windows (`x86_64-pc-windows-msvc`, both MSVC-linked and `PLIRON_CRTFREE=1`) is a verified passing platform (`14/14` checks green). The Windows job fails strictly if any check regresses.

## Usage

Trigger an on-demand run (all three platforms):

```sh
gh workflow run parity-bench.yml -f run_macos=true -f popular_rounds=3 -f ctime_runs=3
```

Watch progress and read or download results:

```sh
gh run list --workflow=parity-bench.yml --limit 5
gh run watch <run-id>
gh run download <run-id> -D /tmp/ci-parity
```

Each job publishes a formatted Markdown report via `harness/ci_summary.py` directly to the **GitHub Actions Job Summary** (`$GITHUB_STEP_SUMMARY`) and uploads `summary-<os>.md` plus the raw `ctime-<os>.json`, `popular-<os>.json`, and `checks-windows.json` artifacts.

## Initial live baseline (2026-12-29)

Verified live across all three GitHub Actions runners (runs [`52419352564`](https://github.com/haydenflinner/rustc_codegen_pliron/actions/runs/52419352564) on `1f4e2ca3` and [`52425071404`](https://github.com/haydenflinner/rustc_codegen_pliron/actions/runs/52425071404) on `40607225`):

| Platform | Runner | `ctime-v3` CMP | `ctime-v3` MEM | `ctime-v3` SIZ | `popular-10` wall (10/10 OK) | Smoke / CRT-free |
|---|---|---:|---:|---:|---:|---|
| Linux x86-64 (`40607225`) | `ubuntu-latest` | **1.253x** | **1.165x** | **1.067x** | **1.0493x** (`ripgrep 0.943x`, `arrow 0.947x`, `httparse 0.973x`, `zstd 0.992x`) | — |
| Windows x86-64 (`40607225`) | `windows-latest` | **1.149x** | **1.241x** | **1.131x** | **1.0901x** (`blake3 0.810x`, `arrow 0.958x`, `csv 0.967x`, `zstd 1.014x`) | **14/14 PASS** (`nostd`/`std`/`unwind`/`asm`/`ehomit`/`wasm_smoke`, `mkwinlibs` + `PLIRON_CRTFREE=1`, `--release` unit tests) |
| macOS aarch64 (`1f4e2ca3`) | `macos-15` | **1.027x** (`v1 0.937x`) | **1.186x** | **1.060x** | **0.9585x** (`httparse 0.625x`, `image 0.917x`, `arrow 0.919x`, `zstd 0.984x`, `ripgrep 0.989x`) | — |

Notable Windows finding surfaced immediately by the live run: `ripgrep` runs at **`1.6882x`** (`0.7%` spread) on `windows-latest` vs **`0.92–0.94x`** on `ubuntu-latest` (likely Win64 ABI / `is_pic=false` / COFF TLS / emulated-EH overhead), worth attributing in a follow-up task.
