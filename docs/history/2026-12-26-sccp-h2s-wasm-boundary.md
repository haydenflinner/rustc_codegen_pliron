# SCCP / M2R / PTRFWD / H2S Stack State and the wasm32 V8-Economics Boundary

Date: 2026-12-26  
Branch HEAD at writeup: `33286582` (`origin/main`)  
Status: **All new passes and guards are banked on `main`, opt-in (default-off).**

This note records the exact state of the IR-level heap-elision / range-propagation stack at checkpoint, why `h2s` does not fire on `wasm32` `base64_crc` (a V8 TurboFan economics boundary, not a pass defect), the exact callgrind attribution of the `csv` `+0.35%` regression (`edgefwd`, not `sccp`) and `NOOPCALL`, and what remains before evaluating default-on flips.

## 1. Landed Commits (All Default-Off)

| Commit | Knob | Scope |
|---|---|---|
| `87473f61` | `PLIRON_H2S=1` | `pliron-ir-opt/src/h2s.rs`: constant-size, non-escaping `__rust_alloc` / `__rust_alloc_zeroed` paired with matching `__rust_dealloc` in the same function promoted to entry-block allocas. |
| `a1b12428` | `PLIRON_PTRFWD=1` | `pliron-ir-opt/src/ptrfwd.rs`: scalar pointer-slot forwarding (mem2reg) so pointers flowing through `Option`/`NonNull` carrier allocas become SSA values. |
| `936b2de2` | `PLIRON_H2S=1` | `h2s.rs`: follow `insert_value`/`extract_value` fields and dead null-check arms. |
| `e2d2f265` | `PLIRON_SCALAR_M2R=1`, `PLIRON_IR_SCCP=1` | Scalar integer slot promotion + sparse conditional constant propagation and correlated pure-phi-cond edge threading for general `len`/`cap` folding (no std type-name special casing). |
| `a228192d` | `PLIRON_IR_SCCP=1` | `pliron-ir-opt/src/sccp.rs`: `UDiv`/`URem`/`SDiv`/`SRem` constant folding (div-by-0 and `INT_MIN / -1` stay `Overdef`; erasable only when proven `Lat::Const`), `ptrtoint(gep(base, c)) - ptrtoint(base) == c`, symbolic unsigned/equality `edge_cmps` with `urange` interval lattice (`MAX_URANGE_WIDEN=4`), `lockstep` sibling block-param equivalence, `try_inductive_urange` (requires loop-invariant bound; `NE` requires `init_hi <= u_lo`), multi-pred `blk_mem_seed` intersection (`MAX_MEM_RESEEDS=4`), dominance-checked `forward_fresh_allocs`, and per-byte-range + killing-def `erase_dead_alloca_stores`. |
| `4d0a8d50` | `PLIRON_INLINE_NOOPCALL=1` | `pliron-ir-opt/src/inline.rs`, `inline_cost.rs`: costing-only waiver for `___rust_no_alloc_shim_is_unstable*` and non-preemptible single-block empty/`free_op`-only void callees (keeps call/linker reference). |
| `33286582` | `PLIRON_EDGEFWD_BRIFCONST=1` | `pliron-clif-opt/src/edgefwd.rs`: guard declining `bypass_round` and `remat_round` when forwarding onto a multi-pred `Brif` critical edge introduces a new constant block arg. |

Unit tests: `cargo test -p pliron-ir-opt --lib` `228/228` (`sccp` `22/22`, `inline_cost::noop_tests` `1/1`); `cargo test -p pliron-clif-opt --lib edgefwd` `2/2` (`brif_crit_const_keeps_arm_forwarder_and_bypasses_jump`, `brif_crit_const_remat_guarded_and_single_pred_allowed`).

## 2. What Is Proven on Native (aarch64)

Under `PLIRON_INLINE_CLEAN=1 PLIRON_SCALAR_M2R=1 PLIRON_IR_SCCP=1 PLIRON_H2S=1`:

- **`vec_cap4_extend2` and `vec_cap4_extend4`** (standalone 1-fn files): reduced to **10 ARM64 instructions** (only the `__rust_no_alloc_shim_is_unstable_v2` marker remains; 0 alloc/dealloc/grow/bounds checks). `vec_cap4_extend5` soundly retains alloc/realloc/dealloc.
- **`vec_cap4_bound`** (`let n = s.len().min(4); Vec::with_capacity(4); for i in 0..n { v.push(s[i]); }`): **`grow_one` 100% eliminated** on both unwind (254 insns) and `panic=abort` (245 insns).
- **Standalone `b64_decode`**: exact 1-to-1 call match with LLVM on both unwind and `panic=abort` (`h2s: promoted 1`, 0 `from_iter`, 0 `realloc`, 1 `alloc`, 1 `dealloc`, 3 `grow_one`, 1 `handle_error`, 1 `__Unwind_Resume`, 2 shim).
- **Native `tests/wasm/real/main.rs`**:
  - `h2s: promoted 1` fires on `base64_crc` without raising inline thresholds (`PLIRON_INLINE_CLEAN=1` removed dead invoke/blocks so `from_iter` inlined cleanly, `ptrtoint-gep` + `udiv` collapsed `alloc(16, 4)`, multi-pred `forward_fresh_allocs` forwarded the alloc pointer, and per-byte-range DSE dropped the dead `+8` store in the 24-byte carrier alloca).
  - `base64_crc`: `18.45 ms -> 11.18 ms` vs LLVM `11.17 ms` (**`1.001x`**).
  - Total retired: `4,772,544,901 -> 4,025,694,064` (**`-746.85M`, `-15.65%`**).
  - Binary size: `635,168 -> 634,408` (**`-760 B`**), `0` mismatches (11/11).

## 3. The wasm32 V8-Economics Boundary (Why `h2s` Stays 0 on `wasmreal`)

On `wasm32` (`tests/wasm/real.sh --wasm-only`, `panic=abort`), `h2s` promotes `0` allocations even with `PLIRON_XCGU_CAP=10000 PLIRON_INLINE_CLEAN=1 PLIRON_SCALAR_M2R=1 PLIRON_IR_SCCP=1 PLIRON_H2S=1`:

| Config | `wasmreal.wasm` size | `h2s` promoted | Notes |
|---|---:|---:|---|
| default | `161,251 B` | 0 | `geomean 1.223` |
| `M2R+SCCP+H2S` | `161,581 B` (`+330 B`, `+0.20%`) | 0 | down from earlier `+0.72%` |
| `INLINE_CLEAN+M2R+SCCP+H2S` | `161,780 B` (`+529 B`, `+0.33%`) | 0 | `geomean 1.167` |
| `XCGU_CAP=10000+INLINE_CLEAN+M2R+SCCP+H2S` | `159,192 B` | 0 | `b64_decode` still calls outlined `from_iter` |
| `+ PLIRON_INLINE_WASM_COLD=320` | `162,138 B` (`+2,946 B`) | 0 | `base64_crc 19.72 vs 19.62 ms` (`real.mjs` geomean `0.983`) |
| `+ PLIRON_INLINE_WASM_COLD=512` | `161,930 B` (`+2,738 B`) | 0 | `base64_crc 19.09 vs 21.12 ms` (`real.mjs` geomean `1.009`) |
| `XCGU_CAP=10000+...+PLIRON_INLINE_V8CAP=0` | `158,601 B` (`-591 B`) | 0 | `from_iter` SCCP `rewrites` `31 -> 15` |
| `+ PLIRON_INLINE_V8CAP=0 PLIRON_INLINE_WASM_COLD=512` | `160,921 B` | 0 | exact remarks below |

`PLIRON_REMARKS` on `wasmreal` identified a **two-layer wasm32 inlining boundary** (not bottom-up bloat ordering):

1. **Default-on `PLIRON_INLINE_V8CAP=90` (`PLIRON_INLINE_V8CAP_SITES=1`)**:
   - `try_allocate_in -> Global::allocate`: `reject (v8cap) n=67 calls=4 warm=4/67 size=221 t=512`
   - `to_vec_in -> try_allocate_in`: `reject (v8cap) n=218 calls=5 warm=5/218 size=36 t=512`
   - `V8CAP` is intentional for V8 TurboFan inlining economics (`pliron-cfg/src/lib.rs:3466`: kernels `--perturb=8` geomean `0.998`, `hmget -4.5%`, dsa package `-160 KB`, focus best `1.090 -> 1.078`). Lifting it to force allocator plumbing inline works against V8's small-function budgeting.
2. **Even with `V8CAP=0` and `WASM_COLD=512`**:
   - `b64_decode -> SpecFromIterNested::from_iter`: `reject (score) n=565 calls=16 warm=8/539 fp=0 cost=565 t=512 size=570 grown=311 growth=2048 lean=-1`.
   - `lean=-1` shows `PLIRON_INLINE_TWOPASS` is inactive in wasm32 `small` mode, so `from_iter` is scored by raw pre-cleanup ops (`565 > 512`), preventing the `alloc`/`dealloc` pair from becoming visible in `b64_decode`.

**Design takeaway:** This is a genuine platform trade-off, not a bug in `h2s`/`sccp`/`ptrfwd`. On wasm32, native-style aggressive inlining of `Vec`/`RawVec` allocation plumbing fights V8 TurboFan's function-size budgets (`+2.7-2.9 KiB` at `WASM_COLD=320/512` with `h2s` still at 0). Firing `h2s` on wasm32 would require either a wasm-safe cost/cleanup path for `from_iter` specifically or post-inline allocator-call outlining, neither of which should bypass `V8CAP` globally.

## 4. Native Attribution Clarifications (Exact Callgrind)

Two earlier macOS `/usr/bin/time -l` measurements were overturned by exact callgrind (`aarch64-unknown-linux-musl` in Docker):

### 4.1 `csv` `+0.35%` was CLIF `edgefwd`, NOT `sccp`

Exact `bench/popular/irdiff.py csv --iters 1`:

| Build | Exact instructions | Ratio vs LLVM | Delta vs `def` |
|---|---:|---:|---:|
| `llvm` | `1,090.29M` | `1.0000x` | — |
| `def` | `1,104.42M` | `1.0130x` | `0` |
| `sccp` (`PLIRON_IR_SCCP=1`) | `1,106.18M` | `1.0146x` | **`+1.75M`** |
| `sccp + PLIRON_UNSWITCH=0` | `1,106.16M` | `1.0146x` | `+1.73M` (`quote` delta = `0`) |
| `def + PLIRON_EDGEFWD=0` | `1,103.33M` | `1.0120x` | **`-1.09M`** |
| `sccp + PLIRON_EDGEFWD=0` | `1,103.36M` | `1.0120x` | **`-1.06M`** (`+0.03M` / `0.0027%` vs `def+noef`) |
| `def + PLIRON_EDGEFWD_BRIFCONST=1` | `1,103.18M` | `1.0118x` | **`-1.24M`** |
| `sccp + PLIRON_EDGEFWD_BRIFCONST=1` | `1,103.59M` | `1.0122x` | **`-0.83M`** (`-2.58M` vs `sccp`) |

Mechanism: `csv_core::writer::quote` had `0` instruction delta (despite `unswitch` firing `103 -> 188` blocks). Instead, `91.3%` (`+1.60M`) of `+1.75M` was inside `Row::deserialize::__Visitor::visit_map`: `sccp`'s DSE erased a dead `store.i8 1, [ss48 + 8]` in each `serde` `Field` match arm, turning each arm into an empty `jump block184(tag)` forwarder; CLIF `edgefwd::bypass_round` bypassed those onto `brif cond, block148(tag), next`, where Cranelift emitted `mov w10, #tag` unconditionally *before* every `b.eq`/`b.ne` (`+1,205,838 mov`s = `+18 movs/row`).

### 4.2 `PLIRON_EDGEFWD_BRIFCONST=1` 10-crate exact callgrind sweep

| Crate | LLVM | `def` | `BRIFCONST=1` | Delta | % |
|---|---:|---:|---:|---:|---:|
| `csv` | `1,090.29M` | `1,104.42M` | `1,103.18M` | `-1.24M` | `-0.112%` |
| `arrow` | `866.96M` | `874.10M` | `873.19M` | `-0.91M` | `-0.104%` |
| `zstd` | `496.71M` | `510.56M` | `509.96M` | `-0.60M` | `-0.118%` |
| `sha2` | `30.14M` | `35.09M` | `35.09M` | `0` | `0.000%` |
| `blake3` | `122.16M` | `144.05M` | `144.05M` | `0` | `0.000%` |
| `rayon` | `78.93M` | `88.27M` | `88.29M` | `+0.02M` | `+0.023%` |
| `tokio` | `275.11M` | `279.99M` | `280.09M` | `+0.10M` | `+0.036%` |
| `image` | `254.33M` | `238.31M` | `238.38M` | `+0.07M` | `+0.029%` |
| `ripgrep` | `593.91M` | `583.17M` | `585.05M` | `+1.88M` | `+0.322%` |
| `httparse` | `100.42M` | `102.04M` | `103.38M` | `+1.34M` | `+1.313%` |

Net: `-2.75M` wins vs `+3.41M` losses (`+0.66M`). Fundamental cost trade-off: keeping `jump(tag)` forwarders costs `4` insns taken / `2` untaken, while bypassing onto a `brif` critical edge costs `3` insns either way. It wins on miss-heavy match chains (`serde` `visit_map`) and loses on hot taken branches (`httparse::parse_headers_iter_uninit`, `+1.10M`; `parse_with_config_and_uninit_headers`, `+0.24M`). Stays default-off.

### 4.3 `PLIRON_INLINE_NOOPCALL=1` on `rust-html-rewriter`

Earlier macOS `/usr/bin/time -l` readings swung from `+2.08M` (`+1.9%`) to `-1.35M` (`-1.2%`) due to host jitter (`107.86M` vs `110.88M` baseline). Exact callgrind (`bench/heldout/irdiff.py rust-html-rewriter`):

- `llvm`: `85,799,487`
- `def`: `91,176,816`
- `PLIRON_INLINE_NOOPCALL=1`: `91,176,663` (**`-153` insns**, `0.00017%`)
- Mach-O `nm` diff: 14 changed symbols (`+64 B`: `cssparser`'s `Vec<u8>::append_elements`, `lol_html`/`mime`'s `RawVecInner::grow_amortized`), identical with and without `PLIRON_INLINE_TWOPASS_ZERO_WARM=0`.
- `PLIRON_REMARKS`: `to_ascii_lowercase::from_iter` stayed uninlined (`2,256,130` unchanged; `grow_amortized` inside `extend_trusted`/`spec_extend` rejected at `cost=294 > t=170, lean=194, calls=8`).
- Verdict: neutral-positive (`-153` insns, `+64 B`), low priority, stays default-off.

## 5. What Blocks Default-On Flips / Pending Work

1. **Critical-edge constant placement in `edgefwd` / Cranelift**: a global `BRIFCONST=1` guard regresses `httparse` (`+1.313%`) and `ripgrep` (`+0.322%`). Flipping `PLIRON_IR_SCCP` safely without paying the `visit_map` `mov w10, #tag` tax needs either a taken-probability/chain-length criterion (or true critical-edge splitting for untaken-skewed chains) or keeping `sccp` paired with a targeted rule.
2. **Code-size check on `thread_pure_cond_blocks`**: `wasmreal` delta is now `+330 B` (`+0.20%`, down from `+0.72%`); `rust-html-rewriter` total was `-80 B` even though individual functions expanded (`Condition::from +1232 B`, `Gb18030Decoder +816 B`).
3. **Full popular + heldout + x64 exact-instruction sweeps** for `M2R + SCCP + H2S` (plus `INLINE_CLEAN` interaction, since `base64_crc` needed `INLINE_CLEAN=1` to inline `from_iter`).
4. **Full-corpus / end-to-end correctness sweep** of the opt-in stack (completed below in §6).

## 6. Opt-In Stack End-to-End Sweep (`gate.py` Under All Five Knobs)

Ran `PLIRON_INLINE_CLEAN=1 PLIRON_SCALAR_M2R=1 PLIRON_IR_SCCP=1 PLIRON_H2S=1 PLIRON_EDGEFWD_BRIFCONST=1 python3 harness/gate.py --skip unit,unit:waffle,fuzzreg,rafuzz` at `33286582`: **191/196 passed (`ok`), 5 failed** (no `target/corpus/` exists locally on this Mac).

Passed highlights: `cgucache`, `cmp3`, `wasm_smoke`, `lto`, `xdedup`, `inlinerecx`, `ehcatch`, `ehresume`, `loopvec`, `punroll`, `unswitch`, all `poison:*`, and all `optin:*`.

| Failing job | Symptom | Resolution / attribution |
|---|---|---|
| `lowerfree-wasm` | **ICE / panic** in `pliron-clif-opt/src/bunroll.rs:335:45` (`rec_expr_flat`: `return Some((k, d + s))`) | **Fixed**: `checked_add(s)?` in both `rec_expr_flat` and `rec_expr_cyc` (`bunroll.rs:274,335`), regression test `rec_expr_checked_add_overflow_returns_none` passes, and `lowerfree-wasm` passes end-to-end under all 5 knobs. |
| `debuginfo` | `lldb` at O2 `main.rs:41` (`debuginfo2`): `k=5`, `x=2`, `error: no variable named 'acc' found in this frame` | **Fixed**: bisected solely to `PLIRON_SCALAR_M2R=1` via `llvm-dwarfdump`. Mirrored `dbg::drop_spills` in `pliron-ir-opt/src/ptrfwd.rs` (skip promoting declared slots when `!d.values`; when `d.values`, attach `dbg_notes` piece ids to every created phi block param and erased store value, then drop from `alloca_decls`). `ptrfwd` `17/17`, `llvm-dwarfdump --verify` `No errors.`, and `lldb` reports `k = 5, acc = 15, x = 2` under all 5 knobs. |
| `pngchunk`, `pngzip`, `pngfilt` | `avg has no uhadd`, `4 chunk tests still compare against 32`, `up is not vector code` | **Attributed (genuine `M2R+SCCP` vectorization regression, NOT economics)**: every knob alone (`INLINE_CLEAN`, `SCALAR_M2R`, `IR_SCCP`, `H2S`, `EDGEFWD_BRIFCONST`) plus `SCCP+H2S`, `M2R+H2S`, `INLINE_CLEAN+SCCP`, and `SCCP+EDGEFWD_BRIFCONST` all pass all 3. **Only the pair `PLIRON_SCALAR_M2R=1 PLIRON_IR_SCCP=1`** fails all 3. Earlier `vec bail: trip <= 33 below one vector group` (`loopvec.rs:3337`) was a **different loop** (`block38`/`block237`) — for `loopvec.rs:3337` itself, `count_trip_max` rounds a 32-trip loop up to 33 and `PLIRON_VEC_SHORTUNROLL` (default-on) handles it whenever `trip_eval` returns `Some(32)`. The **actual** `pngchunk::avg` failure is on `block23` (`for i in 0..32` `avg` loop): under `SCCP` alone, `indvars` (step 12) folds the 3 byte-pointer relay params (`v880, v899, v918`) and `vecprep` (step 25) drops them via `remove_dead_webs`, leaving `block23(v877: i64)` so `loopvec` (step 27) sees `["S1"]` and vectorizes with `uhadd=2`. Under `M2R+SCCP`, `block206` retains the 3 *live* `avg` loads (`v431=load v493`, `v433=load v494`, `v434=load v492` feeding `band`/`bxor`/`isub`) referencing `block23`'s relay params (`v845, v864, v883`) right through `vecprep` (step 28) and `loopvec` (step 30), so `loopvec` sees `["?", "?", "?", "?"]` and bails with `non-linear param block23`. `deadp` only removes `v845, v864, v883` at step 89 — 59 steps after `loopvec`. (Also note: `SCCP + PLIRON_VEC_NNTHREAD=0` passes all 3 `png*` tests; `M2R+SCCP + PLIRON_VEC_NNTHREAD=0` still fails `pngchunk`.) |

None of these affect default builds (`main` stays clean with all five knobs default-off).

## 7. Flip-Readiness Summary

- **Landed unconditionally (safe on `main`)**: `c8f26138` (`bunroll` `checked_add`), `7894d079` (`ptrfwd` `dbg_notes` migration).
- **No new default-on flips are justified yet**:
  - `PLIRON_SCALAR_M2R` + `PLIRON_IR_SCCP` together: blocked by the `pngchunk`/`pngzip`/`pngfilt` `non-linear param` vectorization regression above (plus missing corpus and x64 sweeps).
  - `PLIRON_IR_SCCP` alone: blocked by `csv` `+1.75M` (via `edgefwd::bypass_round` on `visit_map`), `wasmreal` `+330 B`, and missing corpus/x64 sweeps.
  - `PLIRON_EDGEFWD_BRIFCONST`: do not flip (net `+0.66M` on 10-crate exact callgrind sweep: `httparse +1.313%`, `ripgrep +0.322%` outweigh `csv`/`arrow`/`zstd`).
  - `PLIRON_H2S` / `PLIRON_PTRFWD`: `base64_crc` payoff requires `INLINE_CLEAN + M2R + SCCP`, and wasm32 remains at `h2s=0` due to `V8CAP=90` + inactive `TWOPASS`.
  - `PLIRON_INLINE_NOOPCALL`: low priority, stays opt-in (`-153` insns, `+64 B` on `rust-html-rewriter`).
