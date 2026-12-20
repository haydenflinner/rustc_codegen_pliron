# 2026-12-19: `petgraph_alloc` x86-64 attribution and `PLIRON_WIDE128_NARROW`

Timeboxed attribution of `petgraph_alloc` on `big-vps` x86-64 (baseline `e8031f02` + `8c670220` `src/simd.rs`), the largest remaining runtime gap in `appbench-ext` after `fft_f64`.

## Headline numbers (`perf stat`, exact checksum `9618738`)

| Build | Insns | vs LLVM | Cycles | Branches | Wall |
|---|---:|---:|---:|---:|---:|
| LLVM | `60,225,798` | `1.000×` | `39,892,931` | `8,442,479` | `9.29 ms` |
| `pliron` default | `91,261,660` | `1.515×` | `57,669,954` | `15,337,646` | `13.84 ms` |
| `+ PLIRON_WIDE128_NARROW=1` | `87,199,962` (`-4.06M`, `-4.45%`) | `1.448×` | `55,179,405` (`-2.49M`, `-4.32%`) | `15,299,301` | `13.27 ms` |
| `+ PLIRON_XCGU_LEAF=256` | `79,474,367` (`-11.79M`, `-12.92%`) | `1.320×` | `54,223,292` (`-3.45M`, `-5.98%`) | `13,600,279` (`-1.74M`) | `13.08 ms` |

Reference diagnostic (`pliron` default with `-C codegen-units=1`, no `WIDE128_NARROW`): `84,310,826` insns (`-6.89M` vs default), `54,423,575` cycles, `13,168,414` branches (`-2.16M`).

`PLIRON_WIDE128_NARROW=1` across all 5 `appbench-ext` workloads (all checksums exact):

| Workload | Default insns | `WIDE128_NARROW=1` insns | Delta | Checksum |
|---|---:|---:|---:|---|
| `lz4_roundtrip` | `598,711,735` | `598,697,633` | `-0.00%` | `6099200` OK |
| `fft_f64` | `437,174,435` | `437,152,493` | `-0.01%` | `363713` OK |
| `petgraph_alloc` | `91,325,989` | `87,207,189` | `-4.51%` | `9618738` OK |
| `bigint_modpow` | `628,216,428` | `628,248,557` | `+0.01%` | `10290637671341670279` OK |
| `chacha_arx` | `489,942,736` | `489,921,990` | `-0.00%` | `859654891168374` OK |

## Callgrind self-cost breakdown (99.6% of the gap is in 4 functions)

| Function | LLVM | `pliron` def | `NARROW=1` | `NARROW=1 + LEAF=256` | Remaining vs LLVM |
|---|---:|---:|---:|---:|---:|
| `dijkstra::with_dynamic_goal` | `22.62M` | `33.18M` | `30.83M` | `30.57M` | `+7.94M` |
| `Edges::next` (out-of-line, `293,766` calls) | inlined | `7.64M` | `7.64M` | inlined | `0` |
| `appbench_ext::bench_petgraph` | `16.04M` | `22.29M` | `22.29M` | `22.29M` | `+6.25M` |
| `with_dfs` (`toposort`) | `12.72M` | `16.50M` | `16.50M` | `16.50M` | `+3.78M` |
| `IntoNeighbors::neighbors` (`60,000` calls) | inlined | `0.96M` | `0.96M` | `0.96M` | `+0.96M` |
| `NodeIndices::next` (`60,150` calls) | inlined | `0.42M` | `0.42M` | `0.42M` | `+0.42M` |
| `RawTable::reserve_rehash` | `2.63M` | `5.06M` | `3.45M` | `3.45M` | `+0.82M` |
| **Total self Ir** | **`58.88M`** | **`89.85M`** | **`85.91M`** | **`78.00M`** | **`+19.12M`** |

## Root causes

### 1. Fixed: `wide128` ignored sub-64-bit `uextend.i128` (`PLIRON_WIDE128_NARROW`)

`foldhash-0.1.5/src/fast.rs` writes integer keys into a `u128` sponge via `self.sponge |= x.into() << self.sponge_len`. For `NodeIndex(u32)`, CLIF lowering emits:

```clif
v401 = load.i32 notrap v383
v410 = uextend.i128 v401
v414 = uextend.i128 v571        ; v571 = 0
v415 = ishl.i128 v410, v414
v417 = bor.i128 v399, v415      ; v399 = iconcat 0, 0
v450 = ireduce.i64 v417
v452, v453 = isplit v417
```

Cranelift's egraph restricts `uextend` and `ishl` constant-folding to `fits_in_64` (`cprop.isle:79,130`). `pliron-clif-opt/src/wide128.rs` only rewrote `uextend.i128` whose operand had type `types::I64`, so `v410` never became `iconcat`, leaving the zero shift and `0 | x` intact all the way to codegen (23 x86-64 instructions including 4 reloads of the spilled `uextend(0)` shift amount; same root cause as the 13-instruction sequence seen on AArch64 in `docs/history/2026-12-19-fft-petgraph-lz4-placement-jumpthread.md`).

Allowing `wide128` to split `uextend.i128` of sub-64-bit integers (`i8`/`i16`/`i32`) into `iconcat (uextend.i64 arg), 0` (`pliron-clif-opt/src/wide128.rs`) collapses all 4 `foldhash` sites (2 in `reserve_rehash`, 2 in `dijkstra`) to the exact 4-instruction LLVM sequence (`movl; xorq; mulq; xorq`):

- `reserve_rehash`: `5.06M -> 3.45M` (`-1.61M`, `-31.75%`)
- `dijkstra::with_dynamic_goal`: `33.18M -> 30.83M` (`-2.34M`, `-7.06%`)
- Total `petgraph_alloc`: `91.33M -> 87.21M` insns (`-4.51%`), `58.39M -> 55.72M` cycles (`-4.57%`)
- Regression test: `pliron-clif-opt/tests/wide128_narrow.rs` (`foldhash_sponge_u32_folds`, `foldhash_sponge_u16_and_u8_fold`, `diffcheck` 2048 trials each).

### 2. Flipped (`PLIRON_XCGU_LEAF` `128 -> 256`): cross-CGU `xcgu` refused `Edges::next`

`PLIRON_REMARKS` showed three cross-CGU calls rejected with `external (no body in this CGU)`:

- `dijkstra::with_dynamic_goal -> Edges::next` (`265 B`, `293,766` calls, `7.64M` self insns). Out-of-line `Edges::next` branches on the 3-way `Outgoing`/`Incoming`/`All` enum on every edge and bounces `EdgeIndex(u32)` through a stack slot (`movl %ecx, 0x10(%rsp); movq 0x10(%rsp), %rcx`) for the 24-byte `sret` return. Raising `PLIRON_XCGU_LEAF` from `128` to `256` copies and inlines it (`87.20M -> 79.47M`, `-7.73M` insns, `-1.70M` branches; `-12.92%` combined with `PLIRON_WIDE128_NARROW`).
- `with_dfs -> IntoNeighbors::neighbors` (`65 B`, `60,000` calls, `0.96M`) and `NodeIndices::next` (`33 B`, `60,150` calls, `0.42M`). Under `-C codegen-units=1`, both inline, though `with_dfs` self cost did not shrink (`17.85M` vs `17.88M`).

#### 8-app `appbench` and `appbench-ext` verification (`PLIRON_XCGU_LEAF=256` vs `128`)

x86-64 8-app suite (`/root/appbench-carb-x64`, `big-vps`, on top of `PLIRON_WIDE128_NARROW=1`):
- `.text` size: `3,178,439 B -> 3,177,015 B` (`-1,424 B`, `-0.04%`).
- Build: `wall 37.41s -> 40.17s` (`+2.76s`), `maxrss 852,932 -> 815,948 KB` (`-37 MB`).
- 4-round interleaved `perf stat` (all checksums `OK`; geomean `l256/base` `ins=1.0000`, `cyc=1.0010`; vs LLVM `ins=0.9954`, `cyc=0.9932`):

| Workload | `l256/base-ins` | `l256/base-cyc` (4-rd min) | `l256/llvm-ins` | `l256/llvm-cyc` | 8-rd `cyc_min` / `cyc_med` / `ins_med` |
|---|---:|---:|---:|---:|---|
| `syn_parse` | `1.0000` | `0.9919` | `0.9876` | `1.0155` | — |
| `serde_json` | `1.0000` | `0.9984` | `0.9794` | `0.9834` | — |
| `toml_roundtrip` | `1.0000` | `1.0007` | `1.0496` | `1.0176` | — |
| `regex_search` | `1.0000` | `0.9948` | `1.0429` | `1.0062` | — |
| `flate2_deflate` | `1.0000` | `1.0109` | `1.0001` | `1.0377` | `1.0019` / `1.0041` / `1.0001` |
| `sha256` | `1.0000` | `0.9977` | `1.0056` | `0.9972` | — |
| `tiny_skia_2d` | `1.0001` | `1.0378` | `0.9034` | `0.9243` | `0.9926` / `0.9829` / `1.0002` |
| `hashbrown_100k` | `0.9999` | `0.9766` | `1.0016` | `0.9682` | `0.9883` / `0.9792` / `0.9981` |

`appbench-ext` (`l256/base`, all checksums `OK`):
- x86-64 (`big-vps`, `.text 1,517,735 -> 1,517,815 B`, `+80 B`): `lz4_roundtrip` `1.0000` ins / `1.0195` cyc (8-rd: `ins_med=1.0001`, `cyc_min=1.0104`, `cyc_med=1.0183` — placement shift from `+80 B` `.text`, `223.6-225.5M` vs `225.9-230.4M`), `fft_f64` `1.0000` / `0.9856`, `petgraph_alloc` `0.9096` / `0.9743`, `bigint_modpow` `1.0000` / `1.0006`, `chacha_arx` `1.0000` / `1.0010` (geomean `0.9812` ins / `0.9961` cyc).
- aarch64 (macOS `arm64`, `__text 864,880 -> 865,072 B`, `+192 B`): `lz4_roundtrip` `0.9999` / `1.0039`, `fft_f64` `0.9999` / `0.9985`, `petgraph_alloc` `0.9155` / `0.9379`, `bigint_modpow` `1.0001` / `1.0024`, `chacha_arx` `0.9999` / `0.9998` (geomean `0.9825` ins / `0.9882` cyc).

Flipped `PLIRON_XCGU_LEAF` from `128` to `256` in `pliron-cfg/src/lib.rs` (`PLIRON_XCGU_LEAF=128` restores the previous value).

### 3. Post-mission backlog: remaining `+19.12M` gap (distributed across regalloc, `sift_down`, `with_dfs`, `bench_petgraph`)

- **`dijkstra::with_dynamic_goal` (`30.57M` vs `22.62M`, `+7.94M`)**:
  - `stack_mem`: `6.04M` vs LLVM `2.81M` (`+3.23M` under `cgu=1`); `sift_down` reloads the heap length limit from `0x38(%rsp)` on every iteration (`449,839` times).
  - `sift_down` emits two consecutive `cmpl %r8d, %r14d` (`je` + `jb`, `449.8k` + `380.1k` execs) instead of LLVM's branchless `cmpl; movq; sbbq $-1, %r8`.
  - `FixedBitSet` membership test emits `movq %r12, %r10; shlq %cl, %r10; testq %r10, (%r9,%rdx,8)` instead of `btq`.
  - `BinaryHeap::push` rejected by inliner: `reject (growth) n=239 calls=3 warm=1/230 fp=0 cost=299 t=980 size=3206 cap=20000 grown=1043 growth=1280 lean=-1`.
- **`appbench_ext::bench_petgraph` (`22.29M` vs `16.04M`, `+6.25M`)**:
  - Graph construction: `stack_mem` `4.38M` vs `2.40M`, `branch` `3.07M` vs `1.57M`, `mem_rmw` `2.70M` vs `1.26M`.
- **`with_dfs` / `toposort` (`16.50M` + `1.38M` callees vs `12.72M`, `+5.16M`)**:
  - `stack_mem`: `4.82M` vs `1.47M` (`3.30M` even under `cgu=1`), `reg_mov/cmov` `2.74M` vs `1.22M`, `branch` `3.41M` vs `2.44M`.
- **`RawTable::reserve_rehash` (`3.45M` vs `2.63M`, `+0.82M`)**:
  - Remaining gap after `WIDE128_NARROW=1` is `bsfl` + zero-check fallback vs LLVM's `tzcntl`, and `stack_mem` `0.43M` vs `0.08M`.
