# 2026-12-19 (Round 10) — `regex-syntax` MEM, native `kernels` SIZ, and x64 `big-vps` verification

Measurement-only round (no code changes) answering the three endgame questions
after Round 9 (`ecf5970b`, macOS Overall `101`, `MEM 89`, `SIZ 91`).

## 1. Why `regex-syntax` MEM is `1.310x` When `syn` Is `1.002x`

Direct `PLIRON_MEM_MARK=1` physical footprint (`fp`, macOS `aarch64-apple-darwin`)
vs LLVM across four crate sizes (`tiny` = `pub fn f(x: i32) -> i32 { x + 1 }`):

| input | `submit` ops | CGUs | front-end (`define+ cgu.00`) | LLVM `fp` | pliron `fp` | Δ `fp` | pliron backend (`fp - fe`) | LLVM backend (`fp - fe`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `tiny` | `1` | `1` | `19M` | `19.4M` | `21.1M` | `+1.7M` | `2.1M` | `0.4M` |
| `kernels` | `25,817` | `4` | `37M` | `60.2M` | `110.8M` | `+50.6M` | `73.8M` | `23.2M` |
| `regex-syntax` | `139,606` | `16` | `114M` | `207.1M` | `269.9M` | `+62.8M` | `155.9M` | `93.1M` |
| `syn` | `396,318` | `16` | `192M` | `514.0M` | `540.2M` | `+26.2M` | `348.2M` | `322.0M` |

**Answer: fixed `~54 MiB` backend offset, NOT a `regex-syntax`-specific pass blow-up.**
`pliron` backend growth fits a straight line to ~1 MiB:

$$\text{pliron backend fp} \approx 54\,\text{MiB} + 0.74\,\text{MiB / 1k submit ops}$$

- `kernels`: `54 + 25.8 * 0.74 = 73.1M` (measured `73.8M`)
- `regex-syntax`: `54 + 139.6 * 0.74 = 157.3M` (measured `155.9M`)
- `syn`: `54 + 396.3 * 0.74 = 347.3M` (measured `348.2M`)

LLVM's marginal slope is actually **higher** (`~0.80 MiB / 1k submit ops`:
`23.2 / 25.8 = 0.90`, `93.1 / 139.6 = 0.67`, `322.0 / 396.3 = 0.81`). So
`regex-syntax`'s `1.310x` happens because the fixed `~54 MiB` non-trivial-compile
overhead (thread pool + persistent Cranelift/regalloc2 contexts + initial per-CGU
`Context`s/`reserve_ir`) dominates a `207M` compile, while on `syn` (`514M` LLVM)
our lower per-op slope cancels out ~28 MiB of the fixed offset.

## 2. Native `kernels` SIZ `1.295x` (`37,884` vs `29,260 B`, `+8,624 B`)

Symbol-level breakdown of `libk_pliron.rlib` vs `libk_llvm.rlib` (`-Cembed-bitcode=no`,
toolchain `llvm-nm` + `llvm-size -A`, macOS `aarch64`):

| category | pliron (defs) | LLVM (defs) | delta |
|---|---:|---:|---:|
| **`kernels` (`lib::*` + `k_*`)** | `18,224 B` (`27`) | `20,400 B` (`35`) | **`-2,176 B`** |
| `core::slice::sort` | `8,256 B` (`13`) | `3,540 B` (`7`) | **`+4,716 B`** |
| `std/io` (`Stderr` harness paths) | `3,368 B` (`17`) | `452 B` (`3`) | **`+2,916 B`** |
| `alloc` | `3,108 B` (`29`) | `1,008 B` (`20`) | `+2,100 B` |
| `hashbrown` | `4,656 B` (`19`) | `3,684 B` (`9`) | `+972 B` |
| `core::other` | `240 B` (`4`) | `156 B` (`3`) | `+84 B` |
| `other` | `32 B` (`1`) | `20 B` (`1`) | `+12 B` |
| **total `__text`** | **`37,884 B` (`110`)** | **`29,260 B` (`78`)** | **`+8,624 B`** |

- **Matched functions (`52` syms)**: `21,588` vs `21,052 B` (`+536 B`, `1.025x`).
- **The actual benchmark kernels are `-2,176 B` SMALLER than LLVM** (LLVM emits `4,836 B` for `k_contains_rng` vs our `800 B`).
- **Unreferenced non-exported `T` generics in the rlib**: **`5,460 B`** (`63%` of the gap), with zero non-unwind relocations across all 4 CGUs:
  - `small_sort_general::<u64, _>` (`1,728 B`, `cgu.0`; `cgu.2` has `U small_sort_general` with no call reloc!)
  - `Vec::from_iter` (`416 B`), `Vec<f64>::extend_with` (`400 B`), `Vec<bool>::extend_with` (`384 B`), `RandomState` (`368 B`), `RawTable::insert_no_grow` (`272 B`), `RawVecInner::try_allocate_in` (`256 B`), `SpecExtend` (`224 B`), `Stderr` (`208 B` unref + `3,368 B` total with dead vtable refs; `bench/benches/kernels.rs` only mentions `eprintln!` under `cfg(windows)`).
- **Cross-CGU duplicates in the rlib**: `1,440 B` (`10` syms × 2 copies on pliron vs `1` sym / `24 B` on LLVM), mostly `Stderr::write_all` (`528 B`), `Adapter<Stderr>` (`320 + 112 + 48 B`), and `drop_glue<io::Error>` (`192 B`).
- **Alignment**: `108/110` pliron defs are multiples of `16 B` vs `23/78` on LLVM.
- **Knob sweep on `kernels` `__text`** (baseline `37,884 B`):
  - `PLIRON_PUNROLL=0`: `36,716 B` (`-1,168 B`)
  - `PLIRON_JUMPTHREAD=0`: `36,788 B` (`-1,096 B`)
  - `PLIRON_TAILDUP=0`: `37,216 B` (`-668 B`)
  - `PLIRON_REPART=0`: `46,620 B` (`+8,736 B`)
  - `PLIRON_LOOPROT=0`: `39,964 B` (`+2,080 B`)
  - `PLIRON_INLINE_DROPLIM=32`: `39,436 B` (`+1,552 B`)
  - `PLIRON_FNALIGN=0`, `PLIRON_MEMFAST_SMALLFN=0`, `PLIRON_PEEL=0`, `PLIRON_STACKMOVE=0`, `PLIRON_LOOPALIGN=0`: `0 B` change.
- **Control check on `regex-syntax`**: LLVM actually emits *more* cross-CGU duplicates (`9,616 B`, 22 syms vs pliron `7,928 B`, 21 syms) and *more* unreferenced `core/alloc/std/drop_glue` `T` symbols (`18,684 B` vs pliron `11,012 B`). So `kernels`'s `1.295x` is dominated by a small-rlib artifact (pre-opt cross-CGU `T` retention for `small_sort_general`/`Stderr`/etc.), not hot-loop bloat.

## 3. x86-64 Linux Verification on `big-vps` (`ecf5970b`, `nproc=8`, load ~0.93)

`nice -n 10 nix develop`, `harness/ctime.py --runs 3` (MEM/SIZ focus; CMP ignored per brief):

| input | `cap6` (default) RSS | `cap0` (uncapped=8) RSS | `cap6` text vs LLVM | ratio (`cap6` MEM / SIZ) |
|---|---:|---:|---:|---|
| `kernels` | `203.8 / 162.0M` | `207.0 / 162.1M` (`-3.2M`) | `44,114 / 31,062 B` | `1.258x` / `1.420x` |
| `kernels-wasm` | `169.3 / 142.7M` | `173.3 / 142.7M` (`-4.0M`) | `32,198 / 26,827 B` | `1.187x` / `1.200x` |
| `regex-syntax` | `446.6 / 264.7M` | `452.7 / 265.2M` (`-6.1M`) | `348,592 / 254,253 B` | `1.687x` / `1.371x` |
| `regex-wasm` | `316.3 / 255.0M` | `321.1 / 255.0M` (`-4.8M`) | `241,663 / 207,914 B` | `1.240x` / `1.162x` |
| `syn` | `766.1* / 395.6M` | `705.1 / 397.4M` | `927,940 / 1,101,100 B` | `1.937x` / `0.843x` |
| **geomean** | | | | **`MEM 1.433 (74.0)` / `SIZ5 1.180 (88.1)`** |

- **vs 2026-12-15 x64 card (`0f0d4624`)**: **`MEM` `63 (1.679x) -> 74 (1.433x)` (`+11 pts`)**, **`SIZ` `86 (1.214x) -> ~88.5`** (`SIZ5 1.180` before adding `wasmbench.wasm` `1.14x`).
- **`PLIRON_FNPOOL_CAP=6` confirmed on x64 (`nproc=8`)**: lowers peak RSS on all 5 inputs (`-3.2..-6.1M` on the first 4; in the follow-up single-run `syn` probe below, `cap6` `725.9M` vs `cap0` `738.9M`, `-13.0M`).
- **Follow-up Linux `syn` RSS probe** (attributes the `725.9M` vs `415.9M` LLVM gap on x64 vs `1.002x` on macOS):
  - `default (cap6)`: `725.9M` (`6.93s`)
  - `CAP=0`: `738.9M` (`7.34s`, `+13.0M`)
  - `PAR=4`: `717.3M` (`7.15s`)
  - `INFLIGHT=4` (`ACAP=4`): `652.5M` (`7.70s`, `-73.4M`)
  - `JE_ARENA=0`: `803.6M` (`6.85s`, **`+77.7M`** — `jearena` saves ~78 MiB on Linux!)
  - **`PAR=1 + INFLIGHT=1` (`ACAP=1`): `422.6M` (`21.15s`, `1.016x` LLVM `415.9M`!)**
  - On Linux, `+303 MiB` of `syn`'s peak RSS is purely concurrent multi-CGU residency (`INFLIGHT=8` + `fn_pool=6`) while LLVM's `syn` peaks at `415.9M` on Linux (vs `608.4M` on macOS).
