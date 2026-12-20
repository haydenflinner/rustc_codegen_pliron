# Free-after-lowering feasibility attribution (`2026-12-20`)

Follow-up to [`2026-12-20-arena-occupancy.md`](2026-12-20-arena-occupancy.md),
which showed dead-hole occupancy is below 40% against touched `hwm` and that
`literate-eval-gen` (`cgu-1`) holds `~1.3 GB` of genuinely live IR (`1,956 MB`
reserved `Context`). This round is **attribution-only** for free-after-lowering:
it maps every reference to `Context` and `State` during and after per-function
lowering, and evaluates whether incremental per-function release inside one
`Context` can actually lower peak RSS.

## 1. Headline verdict

**Incremental per-function `Operation::erase` inside a single `Context` during
phase (A) will save `0 MB` of peak RSS — do NOT build it.**

Three independent facts combine to rule it out:

1. **`PLIRON_LOWERFREE` already drops the *entire* `Context` right after phase
   (A)** (native `pliron-clif-lower/src/lower.rs:3302`, wasm `lower.rs:4493`,
   `4544`), before `finish_jobs(...)` and phase (C), whenever `st.dbg.is_none()`.
   Only `-g` (`dwarf.rs` / `dbg_const_pieces`) keeps `Context` alive past phase
   (A).
2. **`iropt_head` already holds the full peak *before* lowering begins.** On
   `syn`, `regex-automata`, and `num-bigint`, touched `hwm` peaks at
   `post-sroa` / `pre-ircompact`. On `literate-eval-gen` (`cgu-1`, trace from
   `2026-12-20-x64-cgu16-live-heap.md` §7.3):
   - `submit`: `4.6 s`
   - `publish` (end of `iropt_head`): **`113.1 s`** (`Context` = `1,956 MB` reserved)
   - `*pA-lower*`: **`14.2 s`** (serial phase-A lowering)
   - `*phaseA*`: `15.1 s` (includes `gdata` serialization of `st.globals`)
   - `*lowerfree*`: **`0.17 s`** (entire `Context` dropped)
   - `doneB`: `136.5 s` (parallel Cranelift drain finishes)
3. **Contiguous `SlotMap` / `Vec` arenas cannot return memory to jemalloc or
   the OS on per-function erase.** Calling `Operation::erase` during phase (A)
   only returns slots to `SlotMap` / `UseLinks` free lists inside the same
   contiguous `Vec`s. Because phase (A) allocates **zero** new pliron IR,
   nothing reuses those slots, **zero bytes are freed to the OS**, and erasing
   would only add CPU overhead.

## 2. Complete post-iropt reference map (`lower.rs`, `cgupool.rs`, `wasm.rs`)

The encouraging surprise is that **nothing in `FnLower` reads another
function's *body* (`operations` / `blocks`) during phase (A)** — every
cross-function read is metadata-only:

| site | phase | reads from `Context` / `State` | pins function bodies? |
|---|---|---|---|
| `cgupool.rs:2407` (`PLIRON_XCGU_OUTCOME`) | pre-lower | `ctx.get()`, `st` | No (runs before `lower_to_object`) |
| `lower.rs:2618`–`2855` (decl / `internal_fns` / `fastcc_ok`) | pre-`produce` | `st.funcs`, `has_body(ctx, f.op)`, `f.ty` | Only `has_body` boolean |
| `lower.rs:2875` / `4761` (`const_tables`) | pre-`produce` | `st.globals`, `st.extern_bytes`, `st.consts`, `ctx` types (`size_align`) | No |
| `lower.rs:2888`–`2904`, `3217`–`3255` (`PLIRON_DEFERDEAD`) | `produce` | `st.dead_unopt`, `st.xcgu_copies`, `st.globals` | Only each deferred fn's own body when/if pulled into `queue` |
| `lower.rs:6945` (`va_sym`) & `9822` (variadic calls) | inside `FnLower` | `!has_body(self.ctx, f.op)` + `classify(self.ctx, f.ty)` | Only `has_body` boolean on declarations |
| `lower.rs:9959`, `9986`, `10155`, `11822` | inside `FnLower` | `st.funcs` (`nounwind`, attrs, `ret_nonnull`, `cold`) | No (`st` only) |
| `lower.rs:430` (`corpus_syms_of`) | `produce` | `PLIRON_CORPUS`-only: `st.globals`, `st.extern_bytes`, `st.funcs` | No |
| `lower.rs:3280`–`3301` (`gdata` global initializers) | post-`produce`, pre-`release()` | `st.globals`, `st.consts`, `ctx` types (`size_align`, `write_const`) | **No** (types + constants only; movable before `produce`) |
| `lower.rs:3302` (native) / `4493`, `4544` (wasm) | post-`produce` | `ctx_slot.release()` drops `Option<Context>` (when `st.dbg.is_none()`) | Ends `Context` lifetime |
| `lower.rs:3303` (`PLIRON_LOWERFREE_STATE=1`) | post-`release()` | `st.shed_after_phase_a(...)` (opt-in; only `+1.0..+4.1 M` on `cgu-16`) | No |
| `lower.rs:656` (`dwarf` / `dbg_const_pieces`) | phase (C), `-g` only | `st.dbg`, `st.consts`, `ctx` types | No (keeps `Context` only under `-g`) |

### What pins shared `Context` state during phase (A)

Unlowered functions share `Context::{type_store, attr_store, attr_keys,
uniqued_any_store, dialects, aux_data}` and `State::{consts, globals, funcs}`
— all small relative to `operations` / `blocks` / `use_links` / `op_links`.
No function's lowering mutates or reads another function's ops, blocks, or use
chains.

## 3. What *is* the real lever for `cgu-1` (`literate-eval-gen` `1.96 GB`)

Because **reference isolation is already clean** (zero cross-body reads in
`FnLower`), the obstacle to reducing `cgu-1` live IR is purely **storage
granularity and lifetime during `iropt_head`**:

1. **Chunked / sub-CGU `Context` partitioning** (split a large `cgu-1` crate
   into bounded-size `Context`s *before* `iropt_head`, after collecting light
   IPO summaries — mirroring how `cgu-16` already cut `literate-seal` `DECAY-0`
   gap by `−50.6%` and `literate-mls` by `−68.2%`!).
2. **Only if `cgu-1` stays monolithic**: a separate per-function `Context`
   would be required for free-after-lowering to return OS pages during phase
   (A), and even then would *not* lower the `iropt_head` peak (only reduce
   overlap with parallel Cranelift workers during the `14.2 s` `*pA-lower*`
   window).

## 4. Independent quick fix landed alongside this note

Fixed `Context::compact_ir_pools()` zero-headroom allocation
(`vendor/pliron/src/context.rs`): `compact_cap(total)` reserves
`total + (total / 64).max(64)` (`~1.56%`) instead of exact `total` so the first
pushes from `iropt_tail` do not immediately double every compacted pool
(previously observed on `syn cgu-1`: `139.7 → 166.2 M` cap, `ra cgu-1`:
`145.6 → 174.6 M` cap). Verified by `pliron-ir-opt/tests/ircompact.rs`.
