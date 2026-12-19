# 2026-12-19 (Round 16) — `CMP 97` (`v2`) attribution, worker `Context` reset & `FNPOOL_CAP=4` rejected, `INLINE_CALLER_MAX` `sortw` regression

Pure attribution and validation round — **zero code changes landed** (temporary `lower.rs` probe reverted; `vendor/regalloc2` and `vendor/cranelift-codegen` untouched per sibling-lane ownership).

## 1. `CMP 97` on `ctime-v2` — Attributed (`PLIRON_TIMING=1`)

`regex-automata` (`1.285–1.316x` wall) and `syn` (`1.037–1.076x` wall) do **identical total CLIF + Cranelift CPU work**:

| input | wall vs LLVM | CGUs | `*pipeline*` | `*compile*` | top individual steps |
|---|---:|---:|---:|---:|---|
| `regex-automata` | `3,103 / 2,415 ms` (`1.285x`) | `16` | `8,671 ms` | `1,604 ms` | `regalloc 847`, `jumpthread 741`, `ifconv2 423`, `loadfwd 357`, `VCode emit 336`, `egraph 316` |
| `syn` | `2,643 / 2,549 ms` (`1.037x`) | `16` | `8,607 ms` | `1,673 ms` | `jumpthread 884`, `regalloc 809`, `egraph 442`, `loadfwd 442`, `ifconv2 420`, `CFG 388` |
| `regex-syntax` | `1,108 / 1,124 ms` (`0.986x`) | `16` | `3,095 ms` | `557 ms` | `jumpthread 308`, `regalloc 276`, `loadfwd 161`, `egraph 152` |
| `aho-corasick` | `793 / 852 ms` (`0.931x`) | `11` | `1,878 ms` | `316 ms` | `jumpthread 182`, `regalloc 165`, `egraph 81` |
| `gimli` | `1,202 / 1,134 ms` (`1.060x`) | `4` | `421 ms` | `53 ms` | `vrp 69`, `vrp_late 57`, `regalloc 21`, `egraph 18` |
| `kernels` | `308 / 316 ms` (`0.976x`) | `4` | `368 ms` | `47 ms` | `jumpthread 40`, `egraph 17`, `regalloc 17`, `slp 17` |

**Findings:**
1. **`regex-automata`'s `1.29–1.32x` wall gap is CGU skew (tail straggler)**, not extra total work: `cgu.01` is **`pipe=1,435 ms + comp=268 ms = 1,704 ms` (`ra=168 ms`)**, **`1.68×`** the heaviest CGU in `syn` (`cgu.00 = 1,012 ms`), with `cgu.02=1,222`, `cgu.14=1,152` vs `cgu.05=26`, `cgu.12=21`.
2. **Across all 6 crates, `*pipeline*` is `5.4×` `*compile*`**, dominated by **`jumpthread`** (`741–884 ms`, matching or exceeding `emit:Register allocation` `809–847 ms`), `ifconv2`, `loadfwd`, `emit:Egraph`, `licm`/`licm3`, `scopedfwd`, `dse`, `mergechain`.
3. **`gimli` outlier**: `vrp` + `vrp_late` = **`125.6 ms` of `421 ms` (`30%` overall; `48–51%` on `cgu.2` and `cgu.3`)** from wide `i16` DWARF switches.
4. `kernels`'s `1.153x` (`361/313 ms`) in the R15 `parity.py` run was single-run jitter (`308/316 ms = 0.976x` here).

## 2. Worker heap-context release/sizing (`pliron-clif-lower/src/lower.rs`) — Rejected

Tested default-off `PLIRON_CLCTX_RESET_INSTS=<N>` (recreate `cranelift_codegen::Context::new()` after `compile_job` when `num_insts() >= N`) and `PLIRON_CLCTX_IDLE_DROP=1` (reset `wcl` when `fn_worker` queue empties).

**Median-of-2 sweep (`reset1` = recreate after every single function):**
- `regex-syntax`: `base 368.5` → `reset1 370.1 (+1.6 MiB)`, `both500 369.9 (+1.4 MiB)`
- `aho-corasick`: `base 339.1` → `reset1 332.6 (-6.5 MiB)`, `both500 337.1 (-2.0 MiB)`
- `regex-automata`: `base 710.1` → `reset1 706.0 (-4.1 MiB)`, `both500 689.5 (-20.6 MiB)`
- `syn`: `base 628.0` → `reset1 613.1 (-14.9 MiB)`, `both500 614.4 (-13.5 MiB)`

**Interleaved median-of-5 verification** (exposed non-interleaved `ctime.py` run-order illusion where `cap4_b500` looked `+0.35` net card pts):

| crate | `base` | `b500` | `cap4` | `cap4_b500` |
|---|---|---|---|---|
| `regex-syntax` | `371.0M / 988ms` | `364.5M (-6.5) / +2.4%` | `369.8M (-1.3) / +0.5%` | `361.4M (-9.7) / +1.1%` |
| `regex-wasm` | `299.9M / 1563ms` | `300.0M (+0.2) / -0.6%` | `295.3M (-4.5) / +3.2%` | `300.1M (+0.2) / +6.2%` |
| `aho-corasick` | `333.7M / 793ms` | `335.0M (+1.2) / -1.3%` | `326.9M (-6.8) / -1.6%` | `328.0M (-5.8) / -1.6%` |
| `regex-automata` | `695.7M / 2880ms` | `712.1M (+16.4) / -3.3%` | `692.5M (-3.2) / +2.0%` | `691.8M (-3.9) / -3.2%` |
| `syn` | `614.1M / 2411ms` | `613.8M (-0.4) / +3.1%` | `622.3M (+8.1) / +0.9%` | `608.6M (-5.6) / +5.8%` |

**Conclusion**: even recreating `Context` after every single compiled function (`reset1`) only saves `0–14.9 MiB`, and `b500` is within run-to-run overlap (`-6.5..+16.4 MiB`) while costing up to `+3.1%` wall time. The R15 `5.3–9.2 MiB/worker` `fnpool1` delta is therefore **predominantly simultaneous active working sets of concurrent compiling functions**, not persistent high-water `Context` retention. Reverted the `lower.rs` probe.

## 3. `PLIRON_FNPOOL_CAP=4` evaluation — Rejected (keep `6`)

In the same interleaved median-of-5 sweep above, `PLIRON_FNPOOL_CAP=4` saves `-1.3 / -4.5 / -6.8 / -3.2 / +8.1 MiB` (every delta overlapping `base`'s min–max range) while slowing 4/5 crates (`+0.5% / +3.2% / -1.6% / +2.0% / +0.9%`). (Non-interleaved `ctime-v2 --runs 3` also showed `cap3` worse on `CMP` at `1.053x` vs `1.043x`, net `-0.02` pts.) Kept `PLIRON_FNPOOL_CAP=6`.

## 4. Inliner live-range pressure (`pliron-ir-opt/src/inline.rs`) — Stopped

`inline.rs` already has `PLIRON_INLINE_FREEFRAME=1600` (`free_big_frame_blocked`: non-loop `joined_ops > 1600`, loop `> 6000`), `PLIRON_INLINE_GROWTH` (`GROWTH_MULT=4`), and `PLIRON_INLINE_CALLER_MAX=20_000`. No live-value-at-callsite pressure metric exists.

Probed existing knobs on `regex-automata` (`--emit=obj` text) and `ctime-v2`:
- `ff800`: **grew** `regex-automata` `+4,056 B` (`PikeVM::search_imp` unchanged at `5,040`).
- `cmax4000`: `regex-automata -17,932 B`, `syn -10,640 B`, `regex-syntax -1,584 B`, `kernels -192 B`, `kernels-wasm -190 B`, `v2 SIZ 1.149 -> 1.142`, `v2 MEM 1.197 -> 1.181`.
- **Single-kernel diff on `kernels`**: `cmax4000` touches **only** `core::slice::sort::shared::smallsort::small_sort_network::<u64>` (`2,400 -> 2,224 B`, `-176 B`).
- **`placement.py kernels sortw --copies 4 --stat min --cand cmax4000:PLIRON_INLINE_CALLER_MAX=4000`**:
  - **`instructions/op median +2.866%` (copy 0 `+2.840%`) → `REAL loss`**
  - **`cycles/op median +2.68%` (own range `[-0.28..+0.33]`) → `REAL loss`**
- Higher caps: `cmax6000` still hits `small_sort_network::<u64>` (`-224 B`); `cmax8000`/`cmax10000` save only `1.1–2.2 KB` on `regex-automata` and `0 B` on `syn` while still perturbing `kernels`; `cmax12000` is `+72 B` on `regex-automata`.

**Verdict**: Caller-size capping fails the no-kernel-loses rule because large unrolled networks (`small_sort_network::<u64>`) need full inlining despite huge raw IR op counts. Fixing `PikeVM::search_imp`'s `5,040` vs `2,100` insns (`st=539/ld=807` vs `62/157`) belongs in `vendor/regalloc2` (sibling carbon lane ownership).

## Where Things Stand

All non-`vendor/regalloc2` / non-`vendor/cranelift-codegen` MEM and SIZ levers tested through Round 16 are now either landed (R1–R15: `gimli 0.901x`, `SIZ v2 1.148x [90]`, `MEM v2 1.194x [87]`, `CMP v2 1.039x [97]`, `SPD 0.913x [107]`, `STK 0.975x [102]`, Overall `100` incl. carried `COR 100`) or cleanly ruled out with interleaved/placement evidence. Remaining structural upside lies in:
1. `vendor/regalloc2` spill/move quality on dense state machines (`PikeVM`/`DFA`, 65.9% of `regex-automata`'s matched-function gap) — owned by carbon lanes.
2. `jumpthread` (`741–884 ms`) and `gimli` `vrp`/`vrp_late` (`125.6/421 ms`) compile-time cost in `pliron-clif-opt`.
3. Linux x64 single-arena 10 s `dirty_decay_ms` retention (`-108..-191 MiB` architectural trade).
