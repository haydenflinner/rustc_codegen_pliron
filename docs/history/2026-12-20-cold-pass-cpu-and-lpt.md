# 2026-12-20: Zero-RSS Cold-Compile Follow-Up — LPT Assessment & Byte-Identical `licm`/`loadfwd`/`jumpthread` CPU Cuts

Follow-up to [`2026-12-20-cgupool-round2-cold-cmp.md`](2026-12-20-cgupool-round2-cold-cmp.md) on `615e5663` (branch `haydenflinner/cold-pass-cpu`).

## 1. Lever 1 — LPT CGU Admission Within `8/8` (Structurally Infeasible)

- `collect_and_partition_mono_items` already orders CGUs descending by pre-inline size, and `rustc_codegen_ssa` interleaves front/back (`0, N-1, 1, N-2, ...`), matched by `assign_zigzag_ordinals`.
- Under `PLIRON_CGU_INFLIGHT=8`, only the first 8 CGUs (`cgu.00, 15, 01, 14, 02, 13, 03, 12`) are even submitted to `cgupool`; `regex-automata`'s straggler `cgu.09` (`ord=14`) is not in `g.ready` until wave 1 drains (`2839ms`), so re-sorting `g.ready` inside `pop_runnable` cannot pull it into wave 1.
- Even pre-inline size estimates miss `cgu.09`: it is smaller than `cgu.13`/`cgu.02`/`cgu.01` pre-inline (`25,907` vs `45,953`/`35,734`/`34,710` ops) and only becomes the largest CGU *after* pliron inlining (`70,619` ops, `2.73×` blowup).

> **Permanent caution (endogenous CGU sizes):** Because our own inlining multiplies CGU size by up to `2.7×` (and unevenly across CGUs), a CGU's compile time *and* peak memory footprint are endogenous — not predictable from rustc's pre-inline partition sizes or `size_estimate()`. Inline expansion is simultaneously the memory multiplier and the CPU/tail multiplier; any future LPT or admission-cost scheduler must either measure post-inline IR size or cap inline growth directly.

## 2. Lever 2 — Byte-Identical Constant-Factor CPU Cuts (`pliron-clif-opt`)

Guided by a cold serial `samply` profile of `regex-automata` (`PLIRON_CGUPAR=0 PLIRON_PAR=0 PLIRON_STEPCACHE=0`, `18,100` samples; `run_steps` `47.8%`):

1. **`pliron-clif-opt/src/licm.rs` (`run_inner`)**: reuse `an.lf_inputs(func).2.clone()` instead of calling `loadfwd::param_src(func)` — previously `licm`, `licm2`, and `licm3` each rebuilt `CFG + facts_cfg + alias_of` 27 lines before `an.lf_inputs(func)` computed and cached them again for `provescapes`.
2. **`pliron-clif-opt/src/loadfwd.rs` (`dead_slot_stores`)**: return `0` when `func.sized_stack_slots` is empty *before* calling `param_src(func)`.
3. **`pliron-clif-opt/src/jumpthread.rs` (`bypass_forwarders`)**: fast-path return `0` when no non-entry block ends in a non-self `Opcode::Jump`; replace `escaping: FxHashSet<Value>` and `uses: FxHashMap<Value, u32>` with `SecondaryMap<Value, bool>` and `SecondaryMap<Value, u32>`.
4. **Tried and reverted**: replacing `rmemo: FxHashMap<Value, (Root, i64)>` with `VMap<(Root, i64)>` in `loadfwd::isolated_escapes_x` regressed `loadfwd` by `+4.3%` (`regex-automata`) / `+4.9%` (`syn`) due to per-`Value` slab allocation on sparse pointer queries.

## 3. Noise-Free Serial A/B (`PLIRON_CGUPAR=0 PLIRON_PAR=0 PLIRON_STEPCACHE=0`, `fast` dylib, 3 interleaved rounds)

| Pass | `regex-automata` (ms) | Delta | `syn` (ms) | Delta |
|---|---:|---:|---:|---:|
| `jumpthread` | `785.3 -> 765.6` | **`-2.5%`** | `731.7 -> 705.6` | **`-3.6%`** |
| `licm` | `289.8 -> 272.3` | **`-6.0%`** | `163.8 -> 153.5` | **`-6.3%`** |
| `licm2` | `201.3 -> 194.2` | **`-3.5%`** | `109.9 -> 103.7` | **`-5.6%`** |
| `licm3` | `219.0 -> 212.1` | **`-3.2%`** | `104.4 -> 98.1` | **`-6.1%`** |
| `*pipeline*` | `8284.0 -> 8291.1` | `+0.1%` | `7535.0 -> 7425.9` | **`-1.4%`** |

## 4. Byte-Identity & Notes

- **16/16 `.rcgu.o` members, 0 diffs** on both `regex-automata` and `syn` (`ar x` comparison against `615e5663`).
- `big-vps` x86-64's much smaller RSS delta at high caps (`+7 to +47 MiB` vs macOS `+127 to +194 MB`) likely reflects glibc/jemalloc freed-page retention vs macOS `phys_footprint`; a platform-dependent cap default remains a separate follow-up.
- Cold `stepcache` writes (`+1,538 ms` CPU on `regex-automata`, `2.83s -> 2.94s` wall) remain a separate follow-up after further pass-CPU cuts.
