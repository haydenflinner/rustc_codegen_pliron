# `PLIRON_X64_ZERO_REUSE` & Soundness Design for a Distinct CLIF `undef` / `IMPLICIT_DEF` Op (`2026-12-26`)

## Part 1: `PLIRON_X64_ZERO_REUSE` (Redundant `xor r, r` / `pxor xmm, xmm` Elision)

Tracks real Int GPRs (`zero_gprs: u16`) and Float XMMs (`zero_xmms: u16`) provably holding `0` within a basic block in `vendor/cranelift-codegen/src/machinst/vcode.rs`, plus `zero_flags_live: bool` (true iff RFLAGS currently holds the `xor`-zeroing flag state `ZF=1, CF=OF=SF=0, PF=1` with only `cond_flag_effect().writes == 0` instructions intervening).

- Elides `Inst::GprZeros`, `xorl_rm(r, r)`, `xorq_rm(r, r)` (including regalloc2 rematerializations) when `r` is already in `zero_gprs` and `zero_flags_live` is true (preserving both register value and observable flags).
- Elides `Inst::XmmZeros` when `x` is already in `zero_xmms` (`pxor` is flag-neutral).
- Reset conservatively at every block boundary, call, terminator, `args`, and `alt_zero` rewrite; invalidated by `preg_ops[iix].1` for stream insts and `to.as_reg()` for `Edit::Move` (propagating zero across Int reg-to-reg moves).
- Unit test: `pliron-clif-opt/tests/x64_zero_reuse.rs` (2/2 passing on `big-vps`, verifying `=1` vs `=0` emits strictly fewer `gpr_zero`/bytes).
- Default-on with off switch `PLIRON_X64_ZERO_REUSE=0`.

### 9-Crate x86-64 Sweep (`67eaa5d0`, pre-`5bd030fb`, 9/9 exact checksums)

| Crate | `def` (`67eaa5d0`) | `PLIRON_X64_ZERO_REUSE=1` | Delta | `.text` |
|---|---:|---:|---:|---:|
| **`image`** | `439,829,430` | **`436,621,261`** | **`-3,208,169 (-0.73%)`** | **`-112 B`** |
| **`tokio`** | `286,180,704` | **`285,363,391`** | **`-817,313 (-0.29%)`** | **`-208 B`** |
| **`csv`** | `499,388,447` | **`498,986,501`** | **`-401,946 (-0.08%)`** | **`-32 B`** |
| **`ripgrep`** | `625,959,764` | **`625,816,364`** | **`-143,400 (-0.02%)`** | **`-336 B`** |
| `rayon` | `65,938,287` | `65,937,149` | `-1,138 (-0.00%)` | `0 B` |
| `httparse` | `126,420,012` | `126,420,012` | `0` | `0 B` |
| `blake3` | `30,221,691` | `30,221,691` | `0` | `0 B` |
| `zstd` | `343,259,099` | `343,260,296` | `+1,197 (+0.00%)` | `0 B` |
| `sha2` | `102,732,088` | `102,732,088` | `0` | `0 B` |
| **Total (9 crates)** | — | — | **`-4,570,769 Ir`** | **`-688 B`** |

First sweep (before fixing `alt_zero.is_some()` clearing `zero_gprs`/`zero_flags_live` when `zero_flags` rewrote `movl r, 0` into `xor`) gave `image -3,208,177 (-80 B)`, `csv 0`, `tokio +8`, `ripgrep +355 (-16 B)`, `rayon -657`. Handling `alt_zero` directly unlocked `tokio -817k`, `csv -402k` (`1.0329x -> 1.0321x` vs LLVM `483,476,152`), and `ripgrep -143k` (`-336 B`).

---

## Part 2: Soundness Design for a Distinct CLIF `undef` / `IMPLICIT_DEF` Op

### 1. Why a Distinct Op Is Required (and What Fails Without It)

`pliron-clif-lower` currently emits `iconst 0` / `f64const 0.0` at four sites and records their `Value`s in `self.undef`:

| Site (`pliron-clif-lower/src/lower.rs`) | Origin | Genuine MIR `undef` / `poison`? |
|---|---|---|
| `6370` (`seal_all_blocks`) | Uninitialized Cranelift variable read on a path with no write | **Conditional.** True for `Option::None` payloads guarded by a discriminant, *not* proven unconditionally unless the IR variable really had no dominating write on any reachable path. A bug or conservative CFG edge could expose a read. |
| `7811` (`ConstVal::Undef`) | LLVM/pliron constant `undef` (from `rustc_codegen_ssa::const_undef` / SROA) | **Yes** — provided `pliron-ir-opt` only sets `ConstVal::Undef` where LLVM allows `undef`/`poison` (audited: `h2s.rs:1464`, `lutcorr.rs:371`; `spec.rs:110` and `instcombine.rs:347,1162` attach non-`Undef` `st.consts` entries!). |
| `9595` (`UndefOp` / `PoisonOp`) | Explicit IR `undef` / `poison` op (including `ptrfwd.rs:504` unreachable loads) | **Yes** — explicit `undef`/`poison` value. |
| `12482` (`PLIRON_LTUNDEF`) | Promoted alloca restarted by `llvm.lifetime.start` | **Conditional.** Sound only while no pass moves a read before `lifetime.start` or after `lifetime.end`. |

**Critical CSE hazard:** Today `v127 = iconst.i64 0` in `visit_map.clif` is **shared** on the `jump block1` edge between the `id` discriminant (`0`) and `id`'s payload (`undef`). Any side-table of `iconst 0` `Value`s breaks the moment `egraph`/`lcse` merges an `undef` zero with a real `0`.

### 2. Required Semantic Contract (Before Any Prototype)

A new `Opcode::Undef` (or target-level `ImplicitDef`) must satisfy **all six invariants**:

1. **Never CSE'd, never folded to a constant, never deduplicated with `iconst 0`.** Each `undef` value must remain syntactically distinct from every real constant in `egraph`, `lcse`, `constdedup`, and `sameargs`.
2. **Consistency vs per-use refinement (`freeze` hazard).**
   - In LLVM IR, `undef` may yield a *different* value at each use (unless wrapped in `freeze`), so `cmp undef, undef` is `undef` (not `true`).
   - If a CLIF `undef` value is allowed to be rematerialized or dropped on edges, **two uses of the same `undef` value (or a branch on `undef`) can disagree** unless either:
     - **(Safe subset — Recommended v1):** `undef` is **only** allowed as a direct **`BlockArg::Value` on a `jump`/`brif` edge** into a block param (`phi [undef, x]`) — **never** fed into ALU/cmp/branch/load/store/call directly! On any non-edge use, lower `undef` to `iconst 0` (preserving today's behavior).
     - That single restriction completely eliminates `undef - undef`, `cmp undef, undef`, and `store undef` UB amplification, while covering **100% of `visit_map`'s 10 `Option::None` payload phis** (`popular_csv.ll:4977–4992`)!
3. **Only genuine MIR/IR `undef` (`7811` and `9595`) in v1.** Exclude `6370` (`seal_all_blocks`) and `12482` (`PLIRON_LTUNDEF`) from v1 until every pass's dead-edge / lifetime-motion invariants are audited — OR prove per-edge that `6370` is strictly inside a discriminated-enum payload path (note: `visit_map`'s `v5042..v5082` `String` `(ptr, len)` come from `6370`, so v1 would immediately win the `v127`/`v132`/`v138` `id`/`lat`/`lon`/`pop` + `pxor xmm0` `535,928`× win, and `v5042..v5082` follow once `6370` is proven safe).
4. **Codegen lowering reuses existing `Inst::GprUninitializedValue` / `Inst::XmmUninitializedValue` on x64.**
   - `vendor/cranelift-codegen/src/isa/x64/inst/emit.rs:1108` *already* has zero-byte `GprUninitializedValue { dst }` and `XmmUninitializedValue { dst }` (note: `aarch64` does not yet have equivalents — it must keep `iconst 0` fallback or add matching zero-byte pseudo-insts).
   - **Block-param edge move omission:** on a `jump`/`brif` edge passing `undef` to param `p`, lowering emits `GprUninitializedValue { dst: vreg(p) }` (0 bytes) — regalloc2 still sees `p` defined on that edge (so the verifier/SSA invariant holds!), and **NO `xor`, `pxor`, or `mov [rsp+off], reg` is emitted**!
   - **Critical spill-slot check:** if `p` is assigned to a stack slot `ss` by regalloc2, an `Edit::Move` from `GprUninitializedValue`'s vreg to `ss` MUST be elided (0 bytes), never storing an uninitialized register to `ss` if `ss` might be observed (e.g., debuginfo / MSan — for functional correctness on the safe edge-only subset, leaving `ss` untouched is a valid refinement because the program never reads `p` unless another edge wrote a real value!).
5. **Verifier & interpreter (`clif-check` / `diffcheck`):** `Opcode::Undef` is pure, 0-arg, polymorphic int/float/vec, and `cranelift-interpreter` evaluates it to a deterministic sentinel (e.g. `0` in `diffcheck` while forbidding `diffcheck` from rejecting any value when comparing against an `undef`-derived value).
6. **Interaction with `pliron-clif-opt` passes:** Every pass that folds `block_params` (`sameargs`, `trivp`, `undefphi`, `cparm`, `jumpthread`, `edgefwd`, `loadfwd`, `vrp`, `ranges`) must treat `Opcode::Undef` conservatively as `Top`/`Unknown` (except `undefphi`, which explicitly folds `meet(Undef, x) = x` — **still** keeping `HDR=0 LOOPS=0` because of the `add_mul_vvw` / `image` / `zstd` regressions proven in `2026-12-26-csv-x64-none-payload.md`!).

### 3. Effort & Decision (Timeboxed)

Implementing `Opcode::Undef` end-to-end touches: Cranelift IR op defs + verifier + `cranelift-interpreter` + `pliron-clif-opt` (`egraph`/pass guards) + `machinst`/`x64` edge-arg lowering + `regalloc2` spill-move elision + `aarch64`/`wasm` fallbacks. That is **multiple focused commits across vendor crates**, not safe to rush inside a timeboxed task. We bank `PLIRON_X64_ZERO_REUSE` now and leave this written contract as the blueprint for a dedicated `undef` / `IMPLICIT_DEF` task.
