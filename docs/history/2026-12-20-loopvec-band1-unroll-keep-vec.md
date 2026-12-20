# 2026-12-20: `PLIRON_LOOPVEC_BAND1` + `PLIRON_UNROLL_KEEP_VEC` (default-off)

Two opt-in default-off mechanisms that collapse Rust's fixed-trip-16
`eq_ignore_ascii_case_chunks::<16>` scalar-unroll bloat into 128-bit SIMD:

1. **`PLIRON_LOOPVEC_BAND1=1`** (`pliron-clif-opt/src/loopvec.rs`):
   - `Reduc::post_mask: Option<i64>` lets `upd_decomp` see through
     `band(acc, K)` masking on `Opcode::Band` reductions (`acc &= cond` on
     Rust `bool`). By bitwise independence and associativity,
     `((init & K) & d0) & K & d1 ... == (init & d0 & d1 & ...) & K`. The inner
     masked value is rejected if it escapes to any other instruction inside or
     outside the loop body; the mask applies once in the scalar reduction
     epilogue.
   - For `r.op == Opcode::Band && r.post_mask == Some(1)`, the reduction delta
     check accepts `masks.contains(&d)` (an `icmp` producing `{0, 0xFF}`), which
     is sound because `0xFF & 1 == 1` and `0x00 & 1 == 0`.
   - `plan_with_band1` retries `plan(..., 1)` when `plan(..., UNROLL)` returns
     `None`, keeping the plan only when a `post_mask == Some(1)` reduction
     exists. The `unroll == 1` branch skips both the
     `rem: early exit or reduction` bail and the aarch64 half-width downshift
     for `band1_full` loops (keeping full 128-bit `i8x16`).
   - Fixed a latent omission in `exit_bare`'s `ok_arg` check (gated on
     `PLIRON_LOOPVEC_BAND1=1`): values defined inside `xb` itself (`db == xb`)
     were rejected by `!dt.block_dominates(db, entry_blk)` even though
     `apply()` already clones `xb_local` (`cmap`) and the forward-cone check
     already handles `db == t`. Allowing `db == xb` lets post-tested exact-16
     loops use `full_floor = true` (`iters >= 16`, `nmv = iters & -16`,
     exit-skip when `rem == 0`).
   - Made `loopvec::plan` take `&Function` (moving `dfg.immediates.push(rev_mask)`
     from `plan` to `run` via `Plan::has_rev`) so read-only capability queries
     do not mutate constant pools.

2. **`PLIRON_UNROLL_KEEP_VEC=1`** (`pliron-clif-opt/src/{loopvec,unroll,pipeline}.rs`):
   - Public query interface on `loopvec`:
     - `VecProbe<'a>` (holds `noalias`, `fname`, `cmp64`, `x64`, `wc`,
       `defer_pre_egraph`).
     - `loopvec::wants_loop(func, cfg, dt, header, probe) -> bool` — exact
       read-only wrapper over `plan_with_band1`, shared with `loopvec::run`.
     - `loopvec::may_vectorize(func, body) -> bool` — conservative pre-`egraph`
       deferral predicate for `s_unroll` (small call-free, non-atomic, `notrap`
       loops with at least one non-stack-slot scalar load/store ≤ 64 bits and
       no stack-slot stores, preserving early unrolling for fixed-size stack
       arrays like `md5`'s `[u32; 16]`).
   - Added `unroll::run_opts_probe` and `unroll::run_late_probe` (preserving
     existing `run`/`run_with`/`run_opts`/`run_late` signatures).
   - Wired through `pipeline.rs` (`s_unroll` sets `defer_pre_egraph: true`;
     `s_unroll2` and `s_unroll3` query exact `wants_loop` only).

## Why `defer_pre_egraph` is needed at `s_unroll`

On `eq_ci`, `s_unroll` runs right after `jumpthread`/`constbr` — 12 passes
before `s_loopvec`. At that point the inner loop has:

- single-pred block params on `block54(v138, v285)`, `block61(v160)`, and
  `block64(v177)` (so `loopidiom::param_kinds` sees `Param::Other` instead of
  `Step(1)`),
- `imul v337, 1` and `imul v162, 32` (not yet folded by `clifpeep`/`egraph`),
- `select(icmp uge x, 65, icmp ule x, 90, 0)` (not yet range-folded by
  `egraph`).

`may_vectorize` defers those loops at `s_unroll` without duplicating `clifpeep`
or `egraph` inside `loopvec`, while `s_unroll2`/`s_unroll3` use exact
`wants_loop`.

## Measurements (macOS aarch64, `target/fast`)

### Standalone `eq_ci(a: &[u8], b: &[u8]) -> bool`

| Side | Bytes | Insns | NEON ops |
|---|---:|---:|---:|
| LLVM | 300 B | 75 | 26 |
| `pliron` default | 2,308 B | 577 | 0 |
| `PLIRON_LOOPVEC_BAND1=1 PLIRON_UNROLL_KEEP_VEC=1` | **480 B** | **120** | **44** |

`-1,828 B` (`-79.2%`, `4.81×` smaller). Both `block56` and `block68` vectorize
to `16xi8` (`sub.16b`/`cmhi.16b`/`and.16b`/`orr.16b`/`cmeq.16b`). Runtime test
passed across lengths `0..100`, mismatch at every byte offset (including exact
16-byte inputs), and non-ASCII boundary bytes (`0x00`, `0x40`, `0x41`, `0x5A`,
`0x5B`, `0x60`, `0x61`, `0x7A`, `0x7B`, `0x80`, `0xC0`, `0xE0`, `0xFF`).

### `rust-html-rewriter` (`OnTagNameExpr`, 5 interleaved rounds via `ab.py`)

| Metric | `pliron` default | `BAND1=1 KEEP_VEC=1` | Delta |
|---|---:|---:|---:|
| 4-copy `OnTagNameExpr` | 9,376 B (`2368+2352+2336+2320`) | **2,432 B** (`624+624+608+576`) | **−6,944 B (−74.1%, 3.86×)** |
| All 30 `OnTagNameExpr` syms | 12,400 B | **5,408 B** | **−6,992 B (−56.4%)** |
| Binary `__TEXT` | 1,048,576 B | **1,032,192 B** | **−16,384 B (1 page)** |
| Retired instructions | 111.61 M | **110.18 M** | **−1.43 M (0.987×)** |
| Wall median / min | 5.197 / 5.174 ms | 5.241 / 4.987 ms | 1.009× / 0.964× |
| Cycles / IPC | 25.67 M / 4.35 | 25.78 M / 4.27 | 1.004× |

For reference, LLVM's 4-copy `OnTagNameExpr` cluster was measured earlier at
2,588 B (`docs/history/2026-12-20-siz-callees-and-visit-map.md`).

## Verification

- Added `pliron-clif-opt/tests/loopvec_band1.rs` (4 tests, including
  `diffcheck::check` equivalence on exact-16 `band(band(acc, 1), icmp eq)`,
  escaped mask rejection, non-1 mask rejection, and `may_vectorize` acceptance/
  rejection): all passed alongside `loopvec_zip` and
  `no_hardcoded_pointer_type` (8/8).
- `big-vps` `PLIRON_VERIFY=full PLIRON_LOOPVEC_BAND1=1 PLIRON_UNROLL_KEEP_VEC=1`
  corpus replay: `smoke` 3,949 ok / 380 inconclusive / 0 fail (`4,329 fns`),
  `std` 265 ok / 45 inconclusive / 0 fail (`310 fns`).
- Local `PLIRON_PROFILE=fast python3 harness/gate.py --only unit,unit:waffle,wasm_smoke,loopvec,unroll`:
  `passed — 6 jobs in 174.1s` (`unit:waffle`, `unroll`, `loopvec`, `wasm_smoke`, `unit`).
- Both knobs remain **default-off** per repo policy.
- Follow-ups before flipping to `DEFAULT_ON`: broad `ctime-v3` + `appbench-ext` +
  8-app `heldout` sweep (especially checking whether `defer_pre_egraph` keeps any
  non-vectorized loops un-unrolled that lose performance), and post-`loopvec`
  deferred-unroll fallback if needed. Also note `eq_ci` emits a 4-step
  `ext.16b`+`and.16b` horizontal reduction (480 B vs LLVM's 300 B); `uminv.16b`
  would tighten that further.
