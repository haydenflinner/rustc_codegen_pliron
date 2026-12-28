//! Elaboration phase: lowers EGraph back to sequences of operations
//! in CFG nodes.

use super::Stats;
use super::cost::Cost;
use crate::ctxhash::NullCtx;
use crate::dominator_tree::DominatorTree;
use crate::hash_map::Entry as HashEntry;
use crate::inst_predicates::is_pure_for_egraph;
use crate::ir::{Block, Function, Inst, Opcode, Value, ValueDef};
use crate::loop_analysis::{Loop, LoopAnalysis};

use crate::trace;
use crate::{FxHashMap, FxHashSet};
use alloc::vec::Vec;
use core::mem;
use cranelift_control::ControlPlane;
use cranelift_entity::{EntitySet, SecondaryMap, packed_option::ReservedValue};
use smallvec::{SmallVec, smallvec};

/// PLIRON: `PLIRON_REMATCALL` (default on; `=0` turns it off) — see
/// `Elaborator::call_loops` and the `iconst` rule in `opts/remat.isle`.
pub(crate) fn remat_call_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_REMATCALL").as_deref() != Ok("0"))
}

/// PLIRON: `PLIRON_ELABLOOPS=1` (opt-in) — rebuild the loop stack from
/// the loop nest of each block instead of popping entries when the
/// domtree preorder leaves a loop. See `Elaborator::start_block`.
pub(crate) fn elab_loops_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(std::env::var("PLIRON_ELABLOOPS").as_deref(), Ok("1") | Ok("2"))
    })
}

/// PLIRON: `PLIRON_ELABPOP` (default on; `=0` restores upstream 0.137
/// loop-stack semantics) — keep the pre-0.137 lossy loop stack: pop
/// every entry whose loop does not contain the block being entered, skip
/// the domtree-subtree truncation in `Pop`, and compute hoist levels
/// with the membership test over the full stack. Upstream 0.137 keeps
/// each loop's entry for the header's whole domtree subtree and bounds
/// hoisting by `active_loop_depth` instead, so scan-loop invariants the
/// pipeline (or the egraph's rewrites) produced in the body are hoisted
/// to the preheader. Measured on the held-out suite at the 0.137.3
/// boundary (target/rebase-clif2-attribution-report.md), that wider
/// hoisting is a strict regression for this pipeline: the hoisted values
/// stay live across the whole loop and evict the scan loop's own working
/// set, which then costs a spill reload plus a re-materialization chain
/// per iteration (regex `follow_epsilons` +14% self instructions,
/// `next_state` +14%; rust-json `visit_map` +15%; the lossy shape is
/// also why LLVM's aggressive-LICM instruction counts in the same loops
/// match 0.137 upstream rather than the pre-0.137 pipeline). This only
/// ever hoists *less* than upstream, so it cannot miscompile; the
/// upstream behavior remains available under `PLIRON_ELABPOP=0` for
/// comparison and future pressure-aware cost model work.
pub(crate) fn elab_pop_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABPOP").as_deref() != Ok("0"))
}

/// PLIRON: `PLIRON_ELABHOT=1` (opt-in) — a narrow part of
/// `PLIRON_ELABLOOPS=1`: a block that lost its own loop's stack entry
/// to the pop-on-leave rule gets it back when the loop contains no
/// call and the block runs on every completed iteration (it dominates
/// each latch). See `Elaborator::start_block`. Opt-in: with no trip
/// count to go by it hoists out of loops that make a trip or less
/// (pulldown-cmark +0.5% executed instructions, exact count).
pub(crate) fn elab_hot_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABHOT").as_deref() == Ok("1"))
}

/// PLIRON: `PLIRON_ELABKEEP` (default on; `=0` off) — elaboration does
/// not move a pure instruction into a loop the incoming function had it
/// outside of. See `Elaborator::keep_out_of_loop`.
/// PLIRON (`PLIRON_ELABKEEP_WIDE`, default on, `=0` off): an `iconst` that takes
/// three or four `mov`/`movk` instructions on a 64-bit target (three or
/// more 16-bit chunks that are neither all zeros nor all ones, and no
/// repeating pattern a logical immediate could encode) stays where the
/// pipeline hoisted it, ahead of the loop, when the incoming function used
/// it outside the loop only (its users were hoisted with it: a division's
/// magic multiplier and its `umulhi`, which followed the constant back into
/// lol_html's `init_items` loop). `ELABKEEP`'s operand rule never holds for a
/// constant. Keeping every wide constant hoisted (also bit-test masks used
/// in the loop) cost pulldown +0.45%.
pub(crate) fn wide_const(func: &Function, inst: Inst) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_WIDE").as_deref() != Ok("0")) {
        return false;
    }
    let crate::ir::InstructionData::UnaryImm { opcode: crate::ir::Opcode::Iconst, imm } = func.dfg.insts[inst] else {
        return false;
    };
    let v = imm.bits() as u64;
    let chunks = |x: u64| (0..4).filter(|i| (x >> (16 * i)) & 0xffff != 0).count();
    let n = chunks(v).min(chunks(!v));
    // A repeating 2-, 4-, 8-, 16- or 32-bit pattern may be a logical
    // immediate (one instruction): leave those to the old rule.
    let repeats = [32u32, 16, 8, 4, 2].iter().any(|&p| v.rotate_right(p) == v);
    n >= 3 && !repeats
}

pub(crate) fn elab_keep_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP").as_deref() != Ok("0"))
}

/// PLIRON (`PLIRON_ELABKEEP_SYM`, default on, `=0` off): a zero-operand
/// `symbol_value`/`func_addr`/`tls_value` keeps the pipeline's out-of-loop
/// placement too. Materializing one is an `adrp`+`add` at best and an
/// `adrp`+GOT-load or a TLV sequence at worst — never a free remat, and
/// strictly worse per iteration than the spill reload a kept register
/// would pay under pressure. `ELABKEEP`'s orig_block recording required a
/// non-constant operand, which these instructions never have, so the keep
/// never applied to them: a table base licm hoisted out of brotli's
/// bit-cost loop was re-materialized per iteration (twice, once per
/// lookup arm) through the GOT.
pub(crate) fn elab_keep_sym_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("PLIRON_ELABKEEP_SYM").as_deref(), Ok("0")))
}

/// PLIRON: `PLIRON_ELABKEEP_SYM=2` keeps the vacuous pre-discrimination
/// behavior for comparison — every zero-operand symbol materialization
/// keeps its hoist out of every loop. `=1` discriminates: the walk stops
/// at loops the register pressure cost of the escape exceeds the saving
/// for (the gates below).
fn elab_keep_sym_vacuous() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_SYM").as_deref() == Ok("2"))
}


/// PLIRON: `PLIRON_ELABKEEP_SYMLIM` (default 256 instructions; `=0`
/// unlimited) — the largest loop body a `PLIRON_ELABKEEP_SYM` keep is
/// hoisted out of, in the incoming function's instructions. The keep
/// commits a register (or a spill slot) across every loop it escapes;
/// escaping a scan loop of a few dozen instructions is the brotli
/// table-base win, but the uncapped walk also escaped inflate's
/// 1500-instruction main loop — eight nest levels — and the live
/// range spanned the function, spilling the hot paths
/// (`decompress` +51k exact, `serialize_str` +79k,
/// `utf8_valid_up_to` +43k, session rm). Escaping bigger loops saves
/// less per level (outer loops iterate less) while costing more, so
/// the cap only needs to separate scan loops from function-sized
/// ones; `=0` restores the uncapped walk for comparison.
pub(crate) fn elab_keep_sym_lim() -> u32 {
    static LIM: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIM.get_or_init(|| {
        std::env::var("PLIRON_ELABKEEP_SYMLIM")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256)
    })
}

/// PLIRON: `PLIRON_ELABKEEP_SYMU` (default 2; `=1` or `=0` disables the
/// gate) — the smallest number of distinct blocks
/// the incoming function uses a kept symbol's result in. One use position
/// sinks to at most one re-materialization per iteration, so the keep's
/// upside is marginal even before pressure; the brotli win indexes the
/// table in two scan arms per iteration. serde's escape scan indexes its
/// table in one place — and its keep measured net-negative even in a small
/// nest (`serialize_str` +78k, session ed).
pub(crate) fn elab_keep_sym_uses() -> u8 {
    static LIM: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LIM.get_or_init(|| {
        std::env::var("PLIRON_ELABKEEP_SYMU")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// Whether `inst` is a zero-operand symbol materialization
/// `PLIRON_ELABKEEP_SYM` keeps hoisted.
pub(crate) fn keep_sym_inst(func: &Function, inst: Inst) -> bool {
    elab_keep_sym_on()
        && matches!(
            func.dfg.insts[inst].opcode(),
            crate::ir::Opcode::SymbolValue | crate::ir::Opcode::FuncAddr | crate::ir::Opcode::TlsValue
        )
}

/// PLIRON (`PLIRON_ELABKEEP_SIB`, opt-in): keep multi-block pure expressions
/// in their original block (`orig_block`) inside the same loop when their
/// uses span incomparable sibling blocks in the domtree (so elaboration would
/// otherwise clone the entire expression tree into each sibling arm).
/// `=1` keeps non-trivial subtrees (cost >= 2 or expensive ops like `imul`);
/// `=all` keeps all non-remat multi-sibling pure ops;
/// `=mul` keeps only subtrees containing >= 2 mul/fma ops or a div/sqrt
/// (so cheap adds/shifts/loads aren't pinned across sibling branches);
/// `=imul` is the integer-only variant of `=mul` (excludes float `fmul`/`fma`/`fdiv`/`sqrt`).
pub(crate) fn elab_keep_sib_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("PLIRON_ELABKEEP_SIB").as_deref() {
        Ok("1") => 1,
        Ok("all") => 2,
        Ok("mul") => 3,
        Ok("imul") => 4,
        _ => 0,
    })
}

pub(crate) fn elab_keep_sib_on() -> bool {
    elab_keep_sib_mode() != 0
}

/// PLIRON (`PLIRON_ELABKEEP_C2`, opt-in): an `iconst` that needs two or
/// more instructions to materialize keeps the hoist the pipeline gave it
/// even when its uses sit inside the loop. `ELABKEEP`'s operand rule
/// never holds for a constant (no operands), and the wide-const rule
/// only covers three/four-instruction constants whose uses are all
/// outside the loop, so a two-instruction bit-test mask licm hoisted was
/// rematerialized per iteration: lol_html's lexer paid `movz`+`movk` per
/// byte dispatched. A one-instruction constant is a genuinely free remat
/// and keeps sinking; two or more instructions cost more per iteration
/// than the spill/reload a kept register would ever pay.
pub(crate) fn elab_keep_c2_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_C2").as_deref() == Ok("1"))
}

/// PLIRON (`PLIRON_ELABKEEP_FC`, opt-in): `PLIRON_ELABKEEP_C2` for float
/// constants. An `f32const`/`f64const` that is neither zero (`movi`) nor an
/// `fmov` immediate costs a `movz` (+`movk`s) and an `fmov` wherever it is
/// rematerialized: image's per-pixel `clamp(t, 0.0, 255.0)` and `t < 256.0`
/// rebuilt 255.0 four times a pixel, where LLVM keeps it in a register.
pub(crate) fn elab_keep_fc_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_FC").as_deref() != Ok("0"))
}

/// Materialization cost of a float constant on aarch64 (0 for anything
/// else): 1 for zero and `fmov` immediates, else the integer chunks plus
/// the `fmov`.
pub(crate) fn fconst_cost(func: &Function, inst: Inst) -> usize {
    use crate::ir::{InstructionData, Opcode};
    let (bits, wide) = match func.dfg.insts[inst] {
        InstructionData::UnaryIeee32 { opcode: Opcode::F32const, imm } => (u64::from(imm.bits()), false),
        InstructionData::UnaryIeee64 { opcode: Opcode::F64const, imm } => (imm.bits(), true),
        _ => return 0,
    };
    if bits == 0 {
        return 1;
    }
    #[cfg(feature = "arm64")]
    {
        use crate::isa::aarch64::inst::{ASIMDFPModImm, ScalarSize};
        let size = if wide { ScalarSize::Size64 } else { ScalarSize::Size32 };
        if ASIMDFPModImm::maybe_from_u64(bits, size).is_some() {
            return 1;
        }
    }
    let chunks = (0..if wide { 4 } else { 2 }).filter(|i| (bits >> (16 * i)) & 0xffff != 0).count();
    chunks.max(1) + 1
}

/// `PLIRON_ELABKEEP_C2` / `PLIRON_ELABKEEP_FC`: a constant whose remat
/// costs two or more instructions keeps the pipeline's hoist.
/// PLIRON: `PLIRON_REMAT_SADDR_IDX` (default on for an AArch64 build,
/// `=0` off, `=1` on any target; x86-64 folds a rematerialized base into
/// `[rsp + i*8 + off]`, not measured): a frame address
/// (`stack_addr`) whose consumer is an `iadd` with a non-constant other
/// operand (`slot + (i << 3)`, an indexed base) is priced like a
/// two-instruction constant by the loop rules of `maybe_remat_arg`: it is
/// not rematerialized into a deeper loop even when that loop calls. A
/// hoisted base folds into the access (`ldr x, [x26, x0, lsl #3]`); a
/// clone costs `add x2, sp, #off` (two instructions past 4 KiB) and the
/// `add` that forms the address, every trip (zstd's `compress_block`
/// histogram: `mov; add; add` per byte).
pub(crate) fn remat_saddr_idx_on() -> bool {
    static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    crate::pliron_aarch64_knob(&ON, "PLIRON_REMAT_SADDR_IDX")
}

pub(crate) fn keep_c2(func: &Function, inst: Inst) -> bool {
    (elab_keep_c2_on() && const_cost(func, inst) >= 2) || (elab_keep_fc_on() && fconst_cost(func, inst) >= 2)
}

/// PLIRON (`PLIRON_ELABKEEP_VCONST`, default on, `=0` off): a `vconst` keeps
/// the pipeline's out-of-loop placement across call-free loops. `ELABKEEP`'s
/// operand rule never holds for a zero-operand constant, so the egraph
/// sinks `vconst` back into SIMD scan loops (re-executing `movi` or a
/// constant-pool `ldr q` every 16-byte chunk). Stopping at calling loops
/// (`call_loops`) avoids spilling 128-bit vector registers across calls
/// (no 128-bit vector register is callee-saved on AAPCS64 or SysV x86-64);
/// inside call-free loops vector registers are plentiful and aarch64 splats
/// (`VecDupImm`) remain `rematerialize_cheap` under regalloc pressure.
pub(crate) fn elab_keep_vconst_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_VCONST").as_deref() != Ok("0"))
}

/// Whether `inst` is a `vconst` that `PLIRON_ELABKEEP_VCONST` keeps hoisted.
pub(crate) fn keep_vconst(func: &Function, inst: Inst) -> bool {
    elab_keep_vconst_on() && func.dfg.insts[inst].opcode() == crate::ir::Opcode::Vconst
}

/// PLIRON (`PLIRON_ELABKEEP_ADDR`, default on on aarch64, `=0` off, `=1` on):
/// an `iadd`/`isub` with one `iconst` operand (a hoisted struct-field/table
/// base pointer) keeps the pipeline's out-of-loop placement across call-free
/// loops. With `PLIRON_ELABPOP=1`, a popped loop stack leaves the `iconst`
/// operand in the body block and sinks `v1 + 280` / `v1 + 354` back into the
/// loop (in `csv_core::reader::Reader::read_record`, adding `+6.03M` `add`s
/// next to `[x_base, x_idx]` byte loads). Gated to aarch64 by default because
/// x86-64 folds `[base + idx + disp]` directly. Stopping at `call_loops`
/// avoids pinning extra values across calls. When hoisted, any in-loop
/// `iconst` operand is cloned into the hoist block.
pub(crate) fn elab_keep_addr_on() -> bool {
    static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    crate::pliron_aarch64_knob(&ON, "PLIRON_ELABKEEP_ADDR")
}

/// PLIRON (`PLIRON_ELAB_CONST_HOIST`, default on; `=0` off): when
/// `keep_out_of_loop` checks whether an instruction's operands lie inside
/// loop `l`, do not let a 0-operand scalar constant
/// (`iconst`/`f32const`/`f64const`) that elaboration placed inside `l` trap
/// an otherwise loop-invariant pure instruction inside `l`. When hoisted,
/// any non-dominating constant operand is cloned into `e.hoist_block` (same
/// pattern as `PLIRON_ELABKEEP_ADDR`).
/// Verified 2026-12-28: `compute_direct` x86-64 `102-137 -> 399.6-425.6`
/// GOPS/s (`3.0x-3.4x`, `1.00x-1.10x` LLVM); `popular-10` x86-64 exact
/// `-19.935M` (`-0.766%`, `-7,328 B` `.text`, 0 regressions, 10/10 exact:
/// `ripgrep -15.339M`, `image -1.835M`, `httparse -1.640M`, `arrow -1.114M`).
pub(crate) fn elab_const_hoist_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELAB_CONST_HOIST").as_deref() != Ok("0"))
}

fn is_iconst_val(func: &Function, v: Value) -> bool {
    func.dfg
        .value_def(v)
        .inst()
        .is_some_and(|d| func.dfg.insts[d].opcode() == Opcode::Iconst)
}

fn is_hoistable_const_val(func: &Function, v: Value) -> bool {
    func.dfg.value_def(v).inst().is_some_and(|d| {
        matches!(
            func.dfg.insts[d].opcode(),
            Opcode::Iconst | Opcode::F32const | Opcode::F64const
        )
    })
}

pub(crate) fn keep_addr_inst(func: &Function, inst: Inst, args: &[ElaboratedValue]) -> bool {
    elab_keep_addr_on()
        && matches!(func.dfg.insts[inst].opcode(), Opcode::Iadd | Opcode::Isub)
        && args.len() == 2
        && args.iter().filter(|a| is_iconst_val(func, a.value)).count() == 1
        && func
            .dfg
            .inst_results(inst)
            .first()
            .is_some_and(|&r| func.dfg.value_type(r).is_int() && func.dfg.value_type(r).bits() == 64)
}

/// PLIRON (`PLIRON_ELABKEEP_LD`, opt-in): a `readonly can_move notrap`
/// load of i8/i16 keeps the hoist the pipeline gave it even when its
/// address operand is used inside the loop. Such a load is pure over
/// immutable memory, so the only per-iteration saving from sinking it is
/// the register that would hold its result; regalloc cannot
/// rematerialize a load, so under pressure it pays a reload per use —
/// the same cost the unhoisted load pays today. The i8/i16 bound keeps
/// the trade to flag-like loads: they test as a fused `testb/cmpw` on a
/// stack slot, while a wider kept value's live-across-loop range spills
/// *other* registers instead (PikeVM `search_imp` kept `v2+8` i64 and
/// paid +90 in-loop instructions for it). LLVM materializes the same
/// invariant flags in dedicated stack bytes and tests them per
/// iteration.
pub(crate) fn elab_keep_ld_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_LD").as_deref() == Ok("1"))
}

/// Whether `inst` is a `readonly can_move notrap` i8/i16 load
/// `PLIRON_ELABKEEP_LD` keeps hoisted.
pub(crate) fn keep_ld_inst(func: &Function, inst: Inst) -> bool {
    elab_keep_ld_on()
        && match func.dfg.insts[inst] {
            crate::ir::InstructionData::Load {
                opcode: crate::ir::Opcode::Load,
                flags,
                ..
            } => {
                let f = func.dfg.mem_flags[flags];
                f.readonly()
                    && f.notrap()
                    && f.can_move()
                    && func.dfg.value_type(func.dfg.first_result(inst)).bits() <= 16
            }
            _ => false,
        }
}

/// Materialization cost of an `iconst` in aarch64 instructions (0 for a
/// non-constant): one for the movz/movn single-slice forms and logical
/// immediates, otherwise the movz/movn + movk chain length. Mirrors the
/// `one_inst` rule of `const_sink` in context.rs.
pub(crate) fn const_cost(func: &Function, inst: Inst) -> usize {
    let crate::ir::InstructionData::UnaryImm { opcode: crate::ir::Opcode::Iconst, imm } = func.dfg.insts[inst] else {
        return 0;
    };
    let ty = func.dfg.ctrl_typevar(inst);
    let bits = ty.bits();
    if bits > 64 {
        return 4;
    }
    let m = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let v = imm.bits() as u64 & m;
    #[cfg(feature = "arm64")]
    let bitmask = crate::isa::aarch64::inst::ImmLogic::maybe_from_u64(
        v,
        if bits > 32 { crate::ir::types::I64 } else { crate::ir::types::I32 },
    )
    .is_some();
    #[cfg(not(feature = "arm64"))]
    let bitmask = false;
    let chunks = |x: u64| (0..4).filter(|i| (x >> (16 * i)) & 0xffff != 0).count();
    let n = chunks(v).min(chunks(!v & m));
    if n <= 1 || bitmask {
        1
    } else {
        n
    }
}

/// PLIRON (`PLIRON_ELABKEEP_EXACT`): `ELABKEEP`'s operand rule
/// ("the operand is used in the loop anyway, so the hoist saves no
/// register") asks about the loops of a value's uses, not its blocks.
/// `UseBlocks` keeps three blocks and then counts as used everywhere, so
/// a function argument read in four blocks outside every loop was
/// "used" in each loop, and the late egraph sank every hoisted load or
/// sum of it back into the loop body (memchr's Rabin-Karp loop reloaded
/// `self.hash_2pow` and recomputed `hend - nlen` per byte). Under the knob
/// each value also records the headers of the innermost loops its uses
/// sit in (blocks outside any loop record nothing), up to `LOOPS_CAP`,
/// and `none_in` answers from those for an outermost loop (an inner loop
/// keeps the old answer).
/// Default on for AArch64 since 2026-12-25 and for all targets (incl. x86-64)
/// since 2026-12-26 (`=0` off; `arrow` x86-64 `-2.76M` in `searcher_kind_avx2`,
/// plus `ripgrep`/`image`/`rust-json` wins across 18/18 x86-64 programs).
pub(crate) fn elab_keep_exact_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABKEEP_EXACT").as_deref() != Ok("0"))
}

const LOOPS_CAP: usize = 4;

/// PLIRON (`PLIRON_ELABKEEP`): the blocks that use a value in the
/// function the egraph pass was given, up to three; under
/// `PLIRON_ELABKEEP_EXACT` also the headers of the innermost loops of
/// those uses, up to `LOOPS_CAP` (`ln > LOOPS_CAP`: more).
#[derive(Clone, Copy, Default)]
pub(crate) struct UseBlocks {
    n: u8,
    b: [u32; 3],
    ln: u8,
    lh: [u32; LOOPS_CAP],
}

impl UseBlocks {
    pub(crate) fn add(&mut self, block: Block, loop_header: Option<Block>) {
        use cranelift_entity::EntityRef;
        if let Some(h) = loop_header {
            let x = h.index() as u32;
            let n = self.ln as usize;
            if n <= LOOPS_CAP && !self.lh[..n.min(LOOPS_CAP)].contains(&x) {
                if n < LOOPS_CAP {
                    self.lh[n] = x;
                }
                self.ln += 1;
            }
        }
        let x = block.index() as u32;
        let n = self.n as usize;
        if n > 3 || self.b[..n].contains(&x) {
            return;
        }
        if n < 3 {
            self.b[n] = x;
        }
        self.n += 1;
    }

    /// Known to have no use in loop `lp`.
    fn none_in(&self, la: &LoopAnalysis, lp: Loop) -> bool {
        use cranelift_entity::EntityRef;
        // Only for an outermost loop: a value kept out of it runs once per
        // call. Kept out of an inner loop it runs once per outer trip, and
        // that pays only if the inner loop makes more than one (regex's
        // varint loop, one trip a byte: the bound its multi-byte path reads
        // was `exec_byte` +6%).
        if elab_keep_exact_on() && la.loop_parent(lp).is_none() {
            // A use in loop `inner` is a use in `lp` exactly when `inner`
            // nests in `lp`, i.e. when `inner`'s header is in `lp`.
            return self.ln as usize <= LOOPS_CAP
                && self.lh[..self.ln as usize].iter().all(|&h| !la.is_in_loop(Block::new(h as usize), lp));
        }
        self.n <= 3 && self.b[..self.n as usize].iter().all(|&x| !la.is_in_loop(Block::new(x as usize), lp))
    }
}

/// PLIRON: `PLIRON_ELABLOOPS=2` (opt-in) — `=1`, pressure-aware: a cheap
/// invariant is not hoisted out of a loop that contains a call. Hoisted,
/// it is live across the whole loop, so across the call: it takes a
/// callee-saved register for the loop's duration or is spilled and
/// reloaded every iteration, to save one ALU instruction per iteration.
/// (`=1` cost `strwork` spills that way; relax's allocator makes the same
/// trade from the other side, recomputing cheap values after a call
/// instead of keeping them in a callee-saved register.) Loops without
/// calls hoist as under `=1`: caller-saved registers are free there
/// (parse_only's `ptr + len` end pointer). See the hoist-level choice in
/// `Elaborator::process_elab_stack`.
pub(crate) fn elab_loops_pressure() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ELABLOOPS").as_deref() == Ok("2"))
}

/// One instruction with register operands that costs about a cycle:
/// what `PLIRON_ELABLOOPS=2` would rather recompute than keep across a
/// call.
fn cheap_to_recompute(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Iadd
            | Opcode::Isub
            | Opcode::Ineg
            | Opcode::Band
            | Opcode::Bor
            | Opcode::Bxor
            | Opcode::Bnot
            | Opcode::Ishl
            | Opcode::Ushr
            | Opcode::Sshr
            | Opcode::Uextend
            | Opcode::Sextend
            | Opcode::Ireduce
            | Opcode::Icmp
    )
}

pub(crate) struct Elaborator<'a> {
    func: &'a mut Function,
    domtree: &'a DominatorTree,
    loop_analysis: &'a LoopAnalysis,
    /// Map from Value that is produced by a pure Inst (and was thus
    /// not in the side-effecting skeleton) to the value produced by
    /// an elaborated inst (placed in the layout) to whose results we
    /// refer in the final code.
    ///
    /// The first time we use some result of an instruction during
    /// elaboration, we can place it and insert an identity map (inst
    /// results to that same inst's results) in this scoped
    /// map. Within that block and its dom-tree children, that mapping
    /// is visible and we can continue to use it. This allows us to
    /// avoid cloning the instruction. However, if we pop that scope
    /// and use it somewhere else as well, we will need to
    /// duplicate. We detect this case by checking, when a value that
    /// we want is not present in this map, whether the producing inst
    /// is already placed in the Layout. If so, we duplicate, and
    /// insert non-identity mappings from the original inst's results
    /// to the cloned inst's results.
    ///
    /// Note that as values may refer to unions that represent a subset
    /// of a larger eclass, it's not valid to walk towards the root of a
    /// union tree: doing so would potentially equate values that fall
    /// on different branches of the dominator tree.
    /// PLIRON: a per-thread spare table (`super::release_spares`).
    value_to_elaborated_value: crate::scoped_hash_map::spare::Spare<Value, ElaboratedValue>,
    /// Map from Value to the best (lowest-cost) Value in its eclass
    /// (tree of union value-nodes).
    value_to_best_value: SecondaryMap<Value, BestEntry>,
    /// Stack of loops whose headers dominate the current elaboration
    /// path, outermost first.
    loop_stack: SmallVec<[LoopStackEntry; 8]>,
    /// How many of the entries in `loop_stack` actually contain the current
    /// block in their loop.
    ///
    /// Valid LICM hoisting targets are `loop_stack[..active_loop_depth]`.
    ///
    /// This is not *strictly* necessary for correctness, and we could hoist to
    /// anything in `loop_stack` because they all dominate the block we are
    /// currently elaborating, but this prevents us from hoisting instructions
    /// from loop-exit blocks to loop-header blocks, which (1) wouldn't cut down
    /// on the number of times they're executed, and in fact could make them go
    /// from being executed zero times (if we exit the loop through a different
    /// loop-exit block) to executed once in the header, and (2) would make us
    /// hoist cold code out of blocks that terminate with a trap into loop
    /// headers.
    active_loop_depth: usize,
    /// For each loop currently on `loop_stack`, its index in that stack;
    /// `NOT_ON_LOOP_STACK` for every other loop.
    ///
    /// This lets us compute `active_loop_depth` with a single walk up the loop
    /// tree, rather than testing each entry of `loop_stack` for membership in
    /// turn, which would be quadratic in the depth of the loop nest because
    /// `LoopAnalysis::is_in_loop` itself walks the loop tree.
    loop_stack_index: SecondaryMap<Loop, u32>,
    /// PLIRON (`PLIRON_ELABLOOPS=1`): the stack entry of every loop
    /// whose header has been visited, so `start_block` can rebuild
    /// `loop_stack` from a block's loop nest.
    loop_entries: FxHashMap<Loop, LoopStackEntry>,
    /// PLIRON (`PLIRON_ELABKEEP`): where each pure instruction was
    /// before the egraph pass removed it from the layout.
    orig_block: &'a FxHashMap<Inst, (Block, SmallVec<[Value; 3]>)>,
    use_blocks: &'a SecondaryMap<Value, UseBlocks>,
    /// PLIRON (`PLIRON_ELABKEEP_SIB`): pure instructions to keep in
    /// `orig_block` inside the same loop to avoid sibling-branch cloning.
    keep_sib: &'a FxHashSet<Inst>,
    /// PLIRON (`PLIRON_ELABKEEP_SIB`): current `value_to_elaborated_value`
    /// scope depth for each open ancestor block on the domtree DFS path
    /// (`u32::MAX` if not currently open).
    open_scope_depth: SecondaryMap<Block, u32>,
    /// PLIRON (`PLIRON_ELABKEEP_SIB`): stack of currently open domtree
    /// ancestor blocks (`open_blocks[depth - 1]` is the block at `depth`).
    open_blocks: Vec<Block>,
    /// PLIRON (`PLIRON_ELABKEEP_SYM`): the incoming function's
    /// instruction count per loop — the loop-body-size pressure proxy
    /// the symbol keep is capped with.
    loop_insts: &'a FxHashMap<crate::loop_analysis::Loop, u32>,
    /// The current block into which we are elaborating.
    cur_block: Block,
    /// Values that opt rules have indicated should be rematerialized
    /// in every block they are used (e.g., immediates or other
    /// "cheap-to-compute" ops).
    remat_values: &'a FxHashSet<Value>,
    /// Explicitly-unrolled value elaboration stack.
    elab_stack: Vec<ElabStackEntry>,
    /// Results from the elab stack.
    elab_result_stack: Vec<ElaboratedValue>,
    /// Explicitly-unrolled block elaboration stack.
    block_stack: Vec<BlockStackEntry>,
    /// Copies of values that have been rematerialized.
    remat_copies: FxHashMap<(Block, Value), Value>,
    /// PLIRON: under `PLIRON_REMATCALL=1`, the loops whose body (inner
    /// loops included) contains a call. A remat clone into such a loop
    /// costs one cheap instruction per iteration next to a call, while
    /// the hoisted value it replaces lives across that call in a
    /// callee-saved register or a spill slot.
    call_loops: FxHashSet<Loop>,
    /// PLIRON (`PLIRON_ELABHOT`): each loop's latches (in-loop
    /// predecessors of its header).
    loop_latches: FxHashMap<Loop, SmallVec<[Block; 2]>>,
    /// Stats for various events during egraph processing, to help
    /// with optimization of this infrastructure.
    stats: &'a mut Stats,
    /// Chaos-mode control-plane so we can test that we still get
    /// correct results when our heuristics make bad decisions.
    ctrl_plane: &'a mut ControlPlane,
}

/// Sentinel for `Elaborator::loop_stack_index`: this loop is not currently on
/// the loop stack.
const NOT_ON_LOOP_STACK: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BestEntry(Cost, Value);

impl PartialOrd for BestEntry {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BestEntry {
    #[inline]
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.0.cmp(&other.0).then_with(|| {
            // Note that this comparison is reversed. When costs are equal,
            // prefer the value with the bigger index. This is a heuristic that
            // prefers results of rewrites to the original value, since we
            // expect that our rewrites are generally improvements.
            self.1.cmp(&other.1).reverse()
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ElaboratedValue {
    in_block: Block,
    value: Value,
}

#[derive(Clone, Debug)]
struct LoopStackEntry {
    /// The loop identifier.
    lp: Loop,
    /// The hoist point: a block that immediately dominates this
    /// loop. May not be an immediate predecessor, but will be a valid
    /// point to place all loop-invariant ops: they must depend only
    /// on inputs that dominate the loop, so are available at (the end
    /// of) this block.
    hoist_block: Block,
    /// The depth in the scope map.
    scope_depth: u32,
}

#[derive(Clone, Debug)]
enum ElabStackEntry {
    /// Next action is to resolve this value into an elaborated inst
    /// (placed into the layout) that produces the value, and
    /// recursively elaborate the insts that produce its args.
    ///
    /// Any inserted ops should be inserted before `before`, which is
    /// the instruction demanding this value.
    Start { value: Value, before: Inst },
    /// Args have been pushed; waiting for results.
    PendingInst {
        inst: Inst,
        result_idx: usize,
        num_args: usize,
        before: Inst,
    },
}

#[derive(Clone, Debug)]
enum BlockStackEntry {
    /// Elaborate the given block.
    Elaborate { block: Block, idom: Option<Block> },

    /// Leave the subtree we just finished elaborating.
    Pop {
        block: Block,
        /// Truncate `loop_stack` back to `loop_depth`, the depth it had when we
        /// entered this subtree.
        loop_depth: usize,
    },
}

impl<'a> Elaborator<'a> {
    pub(crate) fn new(
        func: &'a mut Function,
        domtree: &'a DominatorTree,
        loop_analysis: &'a LoopAnalysis,
        remat_values: &'a FxHashSet<Value>,
        orig_block: &'a FxHashMap<Inst, (Block, SmallVec<[Value; 3]>)>,
        use_blocks: &'a SecondaryMap<Value, UseBlocks>,
        keep_sib: &'a FxHashSet<Inst>,
        loop_insts: &'a FxHashMap<crate::loop_analysis::Loop, u32>,
        stats: &'a mut Stats,
        ctrl_plane: &'a mut ControlPlane,
    ) -> Self {
        let num_values = func.dfg.num_values();
        let mut value_to_best_value =
            SecondaryMap::with_default(BestEntry(Cost::infinity(), Value::reserved_value()));
        value_to_best_value.resize(num_values);
        let mut call_loops = FxHashSet::default();
        if remat_call_on() || elab_loops_pressure() || elab_keep_vconst_on() || elab_keep_addr_on() {
            for block in func.layout.blocks() {
                let Some(mut lp) = loop_analysis.innermost_loop(block) else {
                    continue;
                };
                if call_loops.contains(&lp)
                    || !func
                        .layout
                        .block_insts(block)
                        .any(|i| func.dfg.insts[i].opcode().is_call())
                {
                    continue;
                }
                loop {
                    if !call_loops.insert(lp) {
                        break;
                    }
                    match loop_analysis.loop_parent(lp) {
                        Some(p) => lp = p,
                        None => break,
                    }
                }
            }
        }
        let mut loop_latches: FxHashMap<Loop, SmallVec<[Block; 2]>> = FxHashMap::default();
        if elab_hot_on() && loop_analysis.loops().next().is_some() {
            for block in func.layout.blocks() {
                if loop_analysis.innermost_loop(block).is_none() {
                    continue;
                }
                let Some(t) = func.layout.last_inst(block) else {
                    continue;
                };
                for bc in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    let dest = bc.block(&func.dfg.value_lists);
                    if let Some(lp) = loop_analysis.is_loop_header(dest)
                        && loop_analysis.is_in_loop(block, lp)
                    {
                        let l = loop_latches.entry(lp).or_default();
                        if !l.contains(&block) {
                            l.push(block);
                        }
                    }
                }
            }
        }
        Self {
            func,
            domtree,
            loop_analysis,
            loop_latches,
            value_to_elaborated_value: crate::scoped_hash_map::spare::take(&super::ELAB_SPARE, num_values),
            value_to_best_value,
            loop_stack: smallvec![],
            active_loop_depth: 0,
            loop_stack_index: SecondaryMap::with_default(NOT_ON_LOOP_STACK),
            loop_entries: FxHashMap::default(),
            orig_block,
            use_blocks,
            keep_sib,
            open_scope_depth: SecondaryMap::with_default(u32::MAX),
            open_blocks: Vec::new(),
            loop_insts,
            cur_block: Block::reserved_value(),
            remat_values,
            elab_stack: vec![],
            elab_result_stack: vec![],
            block_stack: vec![],
            remat_copies: FxHashMap::default(),
            call_loops,
            stats,
            ctrl_plane,
        }
    }

    /// PLIRON (`PLIRON_ELABKEEP`): the entry of the outermost loop that
    /// holds `insert_block`, where elaboration is about to put `inst`,
    /// but did not hold the block the incoming function had `inst` in.
    ///
    /// Elaboration places a pure value at its first use in the domtree
    /// preorder and hoists it as far as `loop_stack` reaches. That stack
    /// loses a loop's entry as soon as the preorder visits a block
    /// outside the loop, and a loop's exit and cold blocks are domtree
    /// children of loop blocks, so they often come before the rest of
    /// the body: every body block visited after them places its
    /// invariants at their use. The pipeline's LICM had put them ahead of
    /// the loop; they came back inside it, once per using block, and
    /// their operands stayed live around the loop instead (a rotated
    /// loop's end pointer `base + len * 8`, recomputed in each latch with
    /// `base` and `len` held in callee-saved registers across the call:
    /// `tests/parity/prog_loop.rs`, why `PLIRON_LOOPROT_MERGE` lost).
    /// `PLIRON_ELABLOOPS=1` restores every entry, which also hoists what
    /// the pipeline deliberately left on a conditional path of a loop
    /// (pulldown-cmark +2.4% instructions); this only refuses to undo a
    /// hoist the pipeline made, and of those only the ones that cost no
    /// register: an instruction with an operand the loop does not use
    /// otherwise (`use_blocks`: the operand had no use inside the loop in
    /// the incoming function). Placed in the loop, the instruction is
    /// what keeps that operand alive through it; hoisted, its result
    /// takes the operand's place. An instruction whose operands the
    /// loop needs anyway (`b as u8` next to tests of `b`) adds a live
    /// value instead, and keeping every hoist cost pulldown-cmark 1.3M
    /// instructions (`parse_block`, +0.9M) for the 0.9M it gained in
    /// `scan_list_marker`. Instructions the rewrite rules created have
    /// no original block and are placed as before.
    ///
    /// The hoist block dominates `insert_block` (it is the immediate
    /// dominator of a header of a loop that holds it) and its scope is
    /// still open; an operand not in that loop is defined on the
    /// dominator chain above the header, as for the stack's own hoists.
    fn keep_out_of_loop(
        func: &Function,
        loop_analysis: &LoopAnalysis,
        orig_block: &FxHashMap<Inst, (Block, SmallVec<[Value; 3]>)>,
        use_blocks: &SecondaryMap<Value, UseBlocks>,
        loop_insts: &FxHashMap<Loop, u32>,
        loop_entries: &FxHashMap<Loop, LoopStackEntry>,
        call_loops: &FxHashSet<Loop>,
        inst: Inst,
        insert_block: Block,
        args: &[ElaboratedValue],
        wide: Option<Value>,
        keep_const: bool,
        keep_sym: bool,
        keep_ld: bool,
        keep_vc: bool,
        keep_addr: bool,
    ) -> Option<LoopStackEntry> {
        static DBG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let dbg = *DBG.get_or_init(|| std::env::var_os("PLIRON_ELABKEEP_DEBUG").is_some());
        let Some((orig, ops)) = orig_block.get(&inst) else {
            if dbg {
                eprintln!("elabkeepdbg {inst}: not recorded in orig_block");
            }
            return None;
        };
        let mut best = None;
        let mut lp = loop_analysis.innermost_loop(insert_block);
        if dbg {
            let op = func.dfg.insts[inst].opcode();
            let uses = func.dfg.inst_results(inst).first().map(|&r| {
                let ub = use_blocks[r];
                let mut out = vec![];
                for k in 0..ub.n.min(3) {
                    out.push(ub.b[k as usize]);
                }
                format!("n{} b{:?}", ub.n, out)
            });
            eprintln!(
                "elabkeepdbg {inst}: {} orig {} insert {} innermost {:?} nargs {} sym {} uses {:?}",
                op,
                orig,
                insert_block,
                lp,
                args.len(),
                keep_sym,
                uses
            );
        }
        // PLIRON_ELABKEEP_SYMU: too few use positions — the keep's upside
        // cannot cover its pressure cost. Full veto, same all-or-nothing
        // reasoning as the size cap.
        if keep_sym
            && !elab_keep_sym_vacuous()
            && elab_keep_sym_uses() > 1
            && func.dfg.inst_results(inst).first().is_some_and(|&r| use_blocks[r].n < elab_keep_sym_uses())
        {
            if dbg {
                eprintln!("elabkeepdbg {inst}: vetoed by use count");
            }
            return None;
        }
        let sym_lim = if keep_sym { elab_keep_sym_lim() } else { 0 };
        let mut sym_capped = false;
        while let Some(l) = lp {
            if (loop_analysis.is_in_loop(*orig, l)
                // PLIRON_ELABKEEP_SYM: the def-placement rule does not
                // apply to a zero-operand symbol materialization. The
                // egraph unions the identical copies licm left ahead of
                // sibling loops into one value, and which copy becomes
                // canonical is arbitrary — it can be one inside a loop
                // even when every input copy sat in a preheader. The
                // materialization is pure and per-use costs a memory
                // load, so keeping the hoist is never worse than the
                // re-materialization the sink would pay per iteration;
                // the register pressure trade is what the knob measures.
                && !keep_sym)
                // PLIRON_ELABKEEP_VCONST: never keep a 128-bit vector
                // constant live across a calling loop (no 128-bit vector
                // register is callee-saved on AAPCS64 or SysV x86-64).
                || ((keep_vc || keep_addr) && call_loops.contains(&l))
                // PLIRON_ELABKEEP_SYMLIM: nor does the keep escape a
                // loop whose body is bigger than the cap. The keep
                // commits a register across every loop it escapes, and
                // escaping a big loop saves little (outer loops iterate
                // less) while the live range spans the hot paths that
                // then spill. Scan loops are small; the cap keeps them
                // and stops the function-sized ones.
                || (keep_sym
                    && !elab_keep_sym_vacuous()
                    && sym_lim != 0
                    && loop_insts.get(&l).copied().unwrap_or(0) > sym_lim)
                || args.iter().any(|a| {
                    let skip_const = (keep_addr && is_iconst_val(func, a.value))
                        || (elab_const_hoist_on() && is_hoistable_const_val(func, a.value));
                    !skip_const && loop_analysis.is_in_loop(a.in_block, l)
                })
                || match wide {
                    _ if keep_const || keep_sym || keep_ld || keep_vc || keep_addr => {
                        // PLIRON_ELABKEEP_C2: a constant whose
                        // materialization is two or more instructions is
                        // not a free remat — uses inside the loop do not
                        // sink it (only the def/arg placement rules above
                        // can).
                        // PLIRON_ELABKEEP_SYM: a zero-operand
                        // symbol/tls/func materialization neither — it has
                        // no operands the rule could measure, and its
                        // per-iteration cost is a load, not an ALU op.
                        // PLIRON_ELABKEEP_LD: a `readonly can_move`
                        // load — regalloc cannot rematerialize it, so
                        // sinking only trades the result register for
                        // per-iteration reloads.
                        false
                    }
                    // A wide constant keeps its hoist only where the
                    // incoming function used it outside the loop alone
                    // (its users were hoisted with it).
                    Some(r) => !use_blocks[r].none_in(loop_analysis, l),
                    None => !ops.iter().any(|&x| use_blocks[x].none_in(loop_analysis, l)),
                }
            {
                if keep_sym
                    && !elab_keep_sym_vacuous()
                    && sym_lim != 0
                    && loop_insts.get(&l).copied().unwrap_or(0) > sym_lim
                {
                    sym_capped = true;
                }
                if dbg {
                    eprintln!(
                        "elabkeepdbg {inst}: break at {:?}: orig_in {} args_in {} size {}",
                        l,
                        loop_analysis.is_in_loop(*orig, l),
                        args.iter().any(|a| loop_analysis.is_in_loop(a.in_block, l)),
                        loop_insts.get(&l).copied().unwrap_or(0)
                    );
                }
                break;
            }
            let Some(e) = loop_entries.get(&l) else {
                if dbg {
                    eprintln!("elabkeepdbg {inst}: no entry for {:?}, break", l);
                }
                break;
            };
            best = Some(e.clone());
            lp = loop_analysis.loop_parent(l);
        }
        // PLIRON_ELABKEEP_SYMLIM, all-or-nothing: a capped walk yields
        // no keep at all. Stopping partway lands the def in a bigger
        // loop's body — live across its hot paths AND still re-
        // materialized once per outer iteration, which measured worse
        // than both baseline and the vacuous keep (`decompress` 529k vs
        // 424k baseline / 475k vacuous, session ed). The escape is only
        // worth its register when every loop it crosses is small: the
        // pressure is bounded by the small nest itself, and the def
        // reaches the preheader of the outermost small loop.
        if sym_capped {
            best = None;
        }
        if dbg {
            eprintln!("elabkeepdbg {inst}: best {:?}", best.as_ref().map(|e| e.hoist_block));
        }
        if dbg && keep_sym {
            // Debug-only loop census: depth of and incoming instruction
            // count of each loop in the insert block's nest (the
            // pressure proxy data).
            let mut lp2 = loop_analysis.innermost_loop(insert_block);
            while let Some(l) = lp2 {
                let hdr = loop_analysis.loop_header(l);
                eprintln!(
                    "elabkeepdbg loop {:?} hdr {} level {} insts {}",
                    l,
                    hdr,
                    loop_analysis.loop_level(hdr).level(),
                    loop_insts.get(&l).copied().unwrap_or(0)
                );
                lp2 = loop_analysis.loop_parent(l);
            }
        }
        best
    }

    fn start_block(&mut self, idom: Option<Block>, block: Block) {
        trace!(
            "start_block: block {:?} with idom {:?} at loop depth {:?} scope depth {}",
            block,
            idom,
            self.loop_stack.len(),
            self.value_to_elaborated_value.depth()
        );

        // PLIRON_ELABLOOPS=1: the loop stack is the loop nest of `block`.
        // Upstream's explicit domtree-subtree truncation still loses a loop's
        // entry when an exit block is visited before the rest of the body.
        // Rebuild from the entries recorded at loop headers when opted in.
        if elab_loops_on() {
            for entry in mem::take(&mut self.loop_stack) {
                self.loop_stack_index[entry.lp] = NOT_ON_LOOP_STACK;
            }
            let mut chain: SmallVec<[Loop; 8]> = smallvec![];
            let mut lp = self.loop_analysis.innermost_loop(block);
            while let Some(l) = lp {
                chain.push(l);
                lp = self.loop_analysis.loop_parent(l);
            }
            for &l in chain.iter().rev() {
                if self.loop_analysis.loop_header(l) == block {
                    if let Some(idom) = idom {
                        let e = LoopStackEntry {
                            lp: l,
                            hoist_block: idom,
                            scope_depth: (self.value_to_elaborated_value.depth() - 1) as u32,
                        };
                        self.loop_entries.insert(l, e.clone());
                        self.loop_stack.push(e);
                    }
                } else if let Some(e) = self.loop_entries.get(&l) {
                    self.loop_stack.push(e.clone());
                }
            }
            for (i, entry) in self.loop_stack.iter().enumerate() {
                self.loop_stack_index[entry.lp] = u32::try_from(i).unwrap();
            }
            self.active_loop_depth = self.find_active_loop_depth(block);
            trace!(
                "block {}: loop stack is {:?}, active depth {}",
                block, self.loop_stack, self.active_loop_depth
            );
            self.cur_block = block;
            return;
        }

        // PLIRON_ELABPOP (default on): pre-0.137 loop-stack lifetime.
        // Pop every entry whose loop does not contain this block. An
        // exit block ordered before the rest of the body in the domtree
        // preorder then costs the remaining body blocks the loop's
        // entry, exactly as upstream behaved before the subtree
        // truncation replaced this lazy pop.
        if elab_pop_on() {
            while let Some(inner_loop) = self.loop_stack.last() {
                if self.loop_analysis.is_in_loop(block, inner_loop.lp) {
                    break;
                }
                self.loop_stack_index[inner_loop.lp] = NOT_ON_LOOP_STACK;
                self.loop_stack.pop();
            }
        }

        // Note that if the *entry* block is a loop header, we will
        // not make note of the loop here because it will not have an
        // immediate dominator. We must disallow this case because we
        // will skip adding the `LoopStackEntry` here but our
        // `LoopAnalysis` will otherwise still make note of this loop
        // and loop depths will not match.
        if let Some(idom) = idom {
            if let Some(lp) = self.loop_analysis.is_loop_header(block) {
                let e = LoopStackEntry {
                    lp,
                    // Any code hoisted out of this loop will have code
                    // placed in `idom`, and will have def mappings
                    // inserted in to the scoped hashmap at that block's
                    // level.
                    hoist_block: idom,
                    scope_depth: (self.value_to_elaborated_value.depth() - 1) as u32,
                };
                if elab_hot_on() || elab_keep_on() {
                    self.loop_entries.insert(lp, e.clone());
                }
                self.loop_stack.push(e);
                debug_assert_eq!(self.loop_stack_index[lp], NOT_ON_LOOP_STACK);
                self.loop_stack_index[lp] = u32::try_from(self.loop_stack.len() - 1).unwrap();

                trace!(
                    " -> loop header, pushing; depth now {}",
                    self.loop_stack.len()
                );
            } else if elab_hot_on()
                && let Some(lp) = self.loop_analysis.innermost_loop(block)
                && self.loop_stack.last().is_none_or(|e| e.lp != lp)
                && !self.call_loops.contains(&lp)
                && let Some(e) = self.loop_entries.get(&lp)
                && self.loop_latches.get(&lp).is_some_and(|ls| {
                    ls.iter().all(|&l| self.domtree.block_dominates(block, l))
                })
            {
                // PLIRON_ELABHOT: the domtree preorder visited one of the
                // loop's exit blocks before `block` and popped the loop
                // (see the `PLIRON_ELABLOOPS=1` note above). `block` runs
                // on every completed iteration of a call-free loop, so an
                // invariant placed here costs an instruction per trip and
                // a register either way: hoist as if the entry were still
                // there. Blocks on conditional paths keep the popped
                // stack — their invariants stay next to their use
                // (`ELABLOOPS=1` hoists those too: pulldown-cmark +2.4%
                // executed instructions). The header dominates `block`,
                // so the hoist block's scope is still open.
                self.loop_stack.push(e.clone());
                self.loop_stack_index[lp] = u32::try_from(self.loop_stack.len() - 1).unwrap();
                trace!(" -> restored popped loop entry; depth now {}", self.loop_stack.len());
            }
        } else {
            debug_assert!(
                self.loop_analysis.is_loop_header(block).is_none(),
                "Entry block (domtree root) cannot be a loop header!"
            );
        }

        self.active_loop_depth = self.find_active_loop_depth(block);

        trace!(
            "block {}: loop stack is {:?}, active depth {}",
            block, self.loop_stack, self.active_loop_depth
        );

        self.cur_block = block;
    }

    /// Find the active loop depth for a new block.
    ///
    /// Not every block dominated by a loop header is inside that loop: a block
    /// that cannot reach the backedge, such as one that only traps or returns,
    /// is dominated by the header but is not a member of the natural loop. This
    /// function finds how much of the loop stack actually contains this block;
    /// the rest is not available to hoist out of.
    ///
    /// Returns `depth` where every loop in `self.loop_stack[..depth]` contains
    /// `block`.
    fn find_active_loop_depth(&self, block: Block) -> usize {
        let mut lp = self.loop_analysis.innermost_loop(block);
        while let Some(l) = lp {
            let index = self.loop_stack_index[l];
            if index != NOT_ON_LOOP_STACK {
                return index as usize + 1;
            }
            lp = self.loop_analysis.loop_parent(l);
        }
        0
    }

    fn topo_sorted_values(&self) -> Vec<Value> {
        #[derive(Debug)]
        enum Event {
            Enter,
            Exit,
        }
        let mut stack = Vec::<(Event, Value)>::new();

        // Traverse the CFG in pre-order so that, when we look at the
        // instructions and operands inside each block, we see value defs before
        // uses.
        for block in crate::traversals::Dfs::new().pre_order_iter(&self.func) {
            for inst in self.func.layout.block_insts(block) {
                stack.extend(self.func.dfg.inst_values(inst).map(|v| (Event::Enter, v)));
            }
        }

        // We pushed in the desired order, so popping would implicitly reverse
        // that. Avoid that by reversing the initial stack before we start
        // traversing the DFG.
        stack.reverse();

        let mut sorted = Vec::with_capacity(self.func.dfg.values().len());
        let mut seen = EntitySet::<Value>::with_capacity(self.func.dfg.values().len());

        // Post-order traversal of the DFG, visiting value defs before uses.
        while let Some((event, value)) = stack.pop() {
            match event {
                Event::Enter => {
                    if seen.insert(value) {
                        stack.push((Event::Exit, value));
                        match self.func.dfg.value_def(value) {
                            ValueDef::Result(inst, _) => {
                                stack.extend(
                                    self.func
                                        .dfg
                                        .inst_values(inst)
                                        .rev()
                                        .filter(|v| !seen.contains(*v))
                                        .map(|v| (Event::Enter, v)),
                                );
                            }
                            ValueDef::Union(a, b) => {
                                if !seen.contains(b) {
                                    stack.push((Event::Enter, b));
                                }
                                if !seen.contains(a) {
                                    stack.push((Event::Enter, a));
                                }
                            }
                            ValueDef::Param(..) => {}
                        }
                    }
                }
                Event::Exit => {
                    sorted.push(value);
                }
            }
        }

        sorted
    }

    fn compute_best_values(&mut self) {
        let sorted_values = self.topo_sorted_values();

        let best = &mut self.value_to_best_value;

        // We can't make random decisions inside the fixpoint loop below because
        // that could cause values to change on every iteration of the loop,
        // which would make the loop never terminate. So in chaos testing
        // mode we need a form of making suboptimal decisions that is fully
        // deterministic. We choose to simply make the worst decision we know
        // how to do instead of the best.
        let use_worst = self.ctrl_plane.get_decision();

        trace!(
            "Computing the {} values for each eclass",
            if use_worst {
                "worst (chaos mode)"
            } else {
                "best"
            }
        );

        // Because the values are topologically sorted, we know that we will see
        // defs before uses, so an instruction's operands' costs will already be
        // computed by the time we are computing the cost for the current value
        // and its instruction.
        for value in sorted_values.iter().copied() {
            let def = self.func.dfg.value_def(value);
            trace!("computing best for value {:?} def {:?}", value, def);

            match def {
                // Pick the best of the two options based on min-cost. This
                // works because each element of `best` is a `(cost, value)`
                // tuple; `cost` comes first so the natural comparison works
                // based on cost, and breaks ties based on value number.
                ValueDef::Union(x, y) => {
                    debug_assert!(!best[x].1.is_reserved_value());
                    debug_assert!(!best[y].1.is_reserved_value());
                    best[value] = if use_worst {
                        core::cmp::max(best[x], best[y])
                    } else {
                        core::cmp::min(best[x], best[y])
                    };
                    trace!(
                        " -> best of union({:?}, {:?}) = {:?}",
                        best[x], best[y], best[value]
                    );
                }

                ValueDef::Param(_, _) => {
                    best[value] = BestEntry(Cost::zero(), value);
                }

                // If the Inst is inserted into the layout (which is,
                // at this point, only the side-effecting skeleton),
                // then it must be computed and thus we give it zero
                // cost.
                ValueDef::Result(inst, _) => {
                    if let Some(_) = self.func.layout.inst_block(inst) {
                        best[value] = BestEntry(Cost::zero(), value);
                    } else {
                        let inst_data = &self.func.dfg.insts[inst];
                        // N.B.: at this point we know that the opcode is
                        // pure, so `pure_op_cost`'s precondition is
                        // satisfied.
                        let cost = Cost::of_pure_op(
                            inst_data.opcode(),
                            self.func.dfg.inst_values(inst).map(|value| {
                                debug_assert!(!best[value].1.is_reserved_value());
                                best[value].0
                            }),
                        );
                        best[value] = BestEntry(cost, value);
                        trace!(" -> cost of value {} = {:?}", value, cost);
                    }
                }
            };

            // You might be expecting an assert that the best cost we just
            // computed is not infinity, however infinite cost *can* happen in
            // practice. First, note that our cost function doesn't know about
            // any shared structure in the dataflow graph, it only sums operand
            // costs. (And trying to avoid that by deduping a single operation's
            // operands is a losing game because you can always just add one
            // indirection and go from `add(x, x)` to `add(foo(x), bar(x))` to
            // hide the shared structure.) Given that blindness to sharing, we
            // can make cost grow exponentially with a linear sequence of
            // operations:
            //
            //     v0 = iconst.i32 1    ;; cost = 1
            //     v1 = iadd v0, v0     ;; cost = 3 + 1 + 1
            //     v2 = iadd v1, v1     ;; cost = 3 + 5 + 5
            //     v3 = iadd v2, v2     ;; cost = 3 + 13 + 13
            //     v4 = iadd v3, v3     ;; cost = 3 + 29 + 29
            //     v5 = iadd v4, v4     ;; cost = 3 + 61 + 61
            //     v6 = iadd v5, v5     ;; cost = 3 + 125 + 125
            //     ;; etc...
            //
            // Such a chain can cause cost to saturate to infinity. How do we
            // choose which e-node is best when there are multiple that have
            // saturated to infinity? It doesn't matter. As long as invariant
            // (2) for optimization rules is upheld by our rule set (see
            // `cranelift/codegen/src/opts/README.md`) it is safe to choose
            // *any* e-node in the e-class. At worst we will produce suboptimal
            // code, but never an incorrectness.
        }
    }

    /// Elaborate use of an eclass, inserting any needed new
    /// instructions before the given inst `before`. Should only be
    /// given values corresponding to results of instructions or
    /// blockparams.
    fn elaborate_eclass_use(&mut self, value: Value, before: Inst) -> ElaboratedValue {
        debug_assert_ne!(value, Value::reserved_value());

        // Kick off the process by requesting this result
        // value.
        self.elab_stack
            .push(ElabStackEntry::Start { value, before });

        // Now run the explicit-stack recursion until we reach
        // the root.
        self.process_elab_stack();
        debug_assert_eq!(self.elab_result_stack.len(), 1);
        self.elab_result_stack.pop().unwrap()
    }

    /// Possibly rematerialize the instruction producing the value in
    /// `arg` and rewrite `arg` to refer to it, if needed. Returns
    /// `true` if a rewrite occurred.
    fn maybe_remat_arg(
        remat_values: &FxHashSet<Value>,
        func: &mut Function,
        remat_copies: &mut FxHashMap<(Block, Value), Value>,
        loop_analysis: &LoopAnalysis,
        call_loops: &FxHashSet<Loop>,
        insert_block: Block,
        before: Inst,
        arg: &mut ElaboratedValue,
        stats: &mut Stats,
        idx_add: bool,
    ) -> bool {
        // TODO (#7313): we may want to consider recursive
        // rematerialization as well. We could process the arguments of
        // the rematerialized instruction up to a certain depth. This
        // would affect, e.g., adds-with-one-constant-arg, which are
        // currently rematerialized. Right now we don't do this, to
        // avoid the need for another fixpoint loop here.
        if arg.in_block != insert_block && remat_values.contains(&arg.value) {
            // PLIRON: never remat into a deeper loop — the clone
            // executes once per iteration, strictly more often than
            // the def, so it loses to keeping the value in a vreg no
            // matter how cheap the materialization (a radix constant
            // deduped above the word loop got re-sunk into every
            // per-digit block).
            //
            // PLIRON_REMATCALL=1: both loop rules give way when the use's
            // loop contains a call — an extra cheap op per iteration next
            // to a call beats the value's trip across it.
            //
            // PLIRON_ELABKEEP_C2: the exception prices a one-instruction
            // remat against a one-instruction reload. A constant needing
            // two or more instructions (a bit-test mask's `movz`+`movk`)
            // costs more per iteration rematerialized than reloaded, so
            // the loop rules apply to it even in a calling loop.
            let expensive_const = func.dfg.value_def(arg.value).inst().is_some_and(|d| {
                keep_c2(func, d) || (idx_add && func.dfg.insts[d].opcode() == Opcode::StackAddr)
            });
            let callful = !expensive_const
                && loop_analysis
                    .innermost_loop(insert_block)
                    .is_some_and(|l| call_loops.contains(&l));
            if !callful
                && loop_analysis.loop_level(insert_block).level()
                    > loop_analysis.loop_level(arg.in_block).level()
            {
                return false;
            }
            // PLIRON_REMATLOOP (default off; `=1` restores): remat into
            // another block of the def's own loop. The def already runs
            // every trip, so the copy is a second execution per iteration
            // to shorten one live range (parse_only's `byte - '0'`
            // recomputed past the digit test). Default-off: parse_only
            // 1.14 → 1.05 with SELCHAIN/MULCARRY/STEPCMP; sieve layout-
            // checked clean (2026-10-27-slow-kernels.md).
            static REMATLOOP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if !callful
                && !*REMATLOOP.get_or_init(|| {
                    std::env::var("PLIRON_REMATLOOP").as_deref() == Ok("1")
                })
                && let Some(lp) = loop_analysis.innermost_loop(arg.in_block)
                && loop_analysis.innermost_loop(insert_block) == Some(lp)
            {
                return false;
            }
            // PLIRON (default since 2026-11-13; `PLIRON_REMAT_CARRIED=1`
            // restores the remat): no remat of a
            // value its own block passes on as a branch argument. Remat
            // pays when it lets the *result* die at the end of its block;
            // a loop counter's step (`i + 1`, handed to the header) is
            // live out regardless, so a clone on the exit edge only keeps
            // the old `i` alive past the step. The two then overlap, the
            // header's parameter cannot share a register with its
            // argument, and every iteration pays a `mov` and a `b`
            // (pulldown-cmark `scan_ch`: 8 instructions a trip, 6 without
            // the clone).
            static CARRIED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if !*CARRIED.get_or_init(|| std::env::var("PLIRON_REMAT_CARRIED").as_deref() == Ok("1"))
                && let Some(def) = func.dfg.value_def(arg.value).inst()
                && !func.dfg.inst_args(def).is_empty()
                && let Some(t) = func.layout.last_inst(arg.in_block)
            {
                let carried = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .any(|bc| {
                        bc.args(&func.dfg.value_lists).any(|a| {
                            matches!(a, crate::ir::BlockArg::Value(v) if func.dfg.resolve_aliases(v) == arg.value)
                        })
                    });
                if carried {
                    return false;
                }
            }
            let new_value = match remat_copies.entry((insert_block, arg.value)) {
                HashEntry::Occupied(o) => *o.get(),
                HashEntry::Vacant(v) => {
                    let inst = func.dfg.value_def(arg.value).inst().unwrap();
                    debug_assert_eq!(func.dfg.inst_results(inst).len(), 1);
                    let new_inst = func.dfg.clone_inst(inst);
                    func.layout.insert_inst(new_inst, before);
                    let new_result = func.dfg.inst_results(new_inst)[0];
                    stats.renames.push((new_result, arg.value, true));
                    *v.insert(new_result)
                }
            };
            trace!("rematerialized {} as {}", arg.value, new_value);
            arg.value = new_value;
            stats.elaborate_remat += 1;
            true
        } else {
            false
        }
    }

    fn process_elab_stack(&mut self) {
        while let Some(entry) = self.elab_stack.pop() {
            match entry {
                ElabStackEntry::Start { value, before } => {
                    debug_assert!(self.func.dfg.value_is_real(value));

                    self.stats.elaborate_visit_node += 1;

                    // Get the best option; we use `value` (latest
                    // value) here so we have a full view of the
                    // eclass.
                    trace!("looking up best value for {}", value);
                    let BestEntry(_, best_value) = self.value_to_best_value[value];
                    trace!("elaborate: value {} -> best {}", value, best_value);
                    debug_assert_ne!(best_value, Value::reserved_value());

                    if let Some(elab_val) =
                        self.value_to_elaborated_value.get(&NullCtx, &best_value)
                    {
                        // Value is available; use it.
                        trace!("elaborate: value {} -> {:?}", value, elab_val);
                        self.stats.elaborate_memoize_hit += 1;
                        self.elab_result_stack.push(*elab_val);
                        continue;
                    }

                    self.stats.elaborate_memoize_miss += 1;

                    // Now resolve the value to its definition to see
                    // how we can compute it.
                    let (inst, result_idx) = match self.func.dfg.value_def(best_value) {
                        ValueDef::Result(inst, result_idx) => {
                            trace!(
                                " -> value {} is result {} of {}",
                                best_value, result_idx, inst
                            );
                            (inst, result_idx)
                        }
                        ValueDef::Param(in_block, _) => {
                            // We don't need to do anything to compute
                            // this value; just push its result on the
                            // result stack (blockparams are already
                            // available).
                            trace!(" -> value {} is a blockparam", best_value);
                            self.elab_result_stack.push(ElaboratedValue {
                                in_block,
                                value: best_value,
                            });
                            continue;
                        }
                        ValueDef::Union(_, _) => {
                            panic!("Should never have a Union value as the best value");
                        }
                    };

                    trace!(
                        " -> result {} of inst {:?}",
                        result_idx, self.func.dfg.insts[inst]
                    );

                    // We're going to need to use this instruction
                    // result, placing the instruction into the
                    // layout. First, enqueue all args to be
                    // elaborated. Push state to receive the results
                    // and later elab this inst.
                    let num_args = self.func.dfg.inst_values(inst).count();
                    self.elab_stack.push(ElabStackEntry::PendingInst {
                        inst,
                        result_idx,
                        num_args,
                        before,
                    });

                    // Push args in reverse order so we process the
                    // first arg first.
                    for arg in self.func.dfg.inst_values(inst).rev() {
                        debug_assert_ne!(arg, Value::reserved_value());
                        self.elab_stack
                            .push(ElabStackEntry::Start { value: arg, before });
                    }
                }

                ElabStackEntry::PendingInst {
                    inst,
                    result_idx,
                    num_args,
                    before,
                } => {
                    trace!(
                        "PendingInst: {} result {} args {} before {}",
                        inst, result_idx, num_args, before
                    );

                    // We should have all args resolved at this
                    // point. Grab them and drain them out, removing
                    // them.
                    let arg_idx = self.elab_result_stack.len() - num_args;
                    let arg_values = &mut self.elab_result_stack[arg_idx..];

                    // Compute max loop depth.
                    //
                    // Note that if there are no arguments then this instruction
                    // is allowed to get hoisted up one loop. This is not
                    // usually used since no-argument values are things like
                    // constants which are typically rematerialized, but for the
                    // `vconst` instruction 128-bit constants aren't as easily
                    // rematerialized. They're hoisted out of inner loops but
                    // not to the function entry which may run the risk of
                    // placing too much register pressure on the entire
                    // function. This is modeled with the `.saturating_sub(1)`
                    // as the default if there's otherwise no maximum.
                    let active_loop_depth = self.active_loop_depth;
                    let loop_hoist_level = if elab_pop_on() {
                        // PLIRON_ELABPOP (default on): the pre-0.137
                        // hoist level computation — full-stack scan with
                        // the loop-membership test and a length-based
                        // fallback, no active-depth restriction.
                        arg_values
                            .iter()
                            .map(|&value| {
                                self.loop_stack
                                    .iter()
                                    .position(|loop_entry| {
                                        !self.loop_analysis.is_in_loop(value.in_block, loop_entry.lp)
                                    })
                                    .unwrap_or(self.loop_stack.len())
                            })
                            .max()
                            .unwrap_or(self.loop_stack.len().saturating_sub(1))
                    } else {
                        arg_values
                            .iter()
                            .map(|&value| {
                                // Find the outermost loop level whose
                                // hoist-block this value is already
                                // available at. This is the loop-nest
                                // level whose hoist-block we hoist to.
                                let hoist_level = self.loop_stack[..active_loop_depth]
                                    .iter()
                                    .position(|loop_entry| {
                                        self.domtree
                                            .block_dominates(value.in_block, loop_entry.hoist_block)
                                    })
                                    .unwrap_or(active_loop_depth);
                                trace!(
                                    " -> arg: elab_value {:?} hoist level {:?}",
                                    value, hoist_level
                                );
                                hoist_level
                            })
                            .max()
                            .unwrap_or(active_loop_depth.saturating_sub(1))
                    };
                    // PLIRON_ELABLOOPS=2: a cheap op stops below the
                    // innermost enclosing loop that has a call.
                    let loop_hoist_level = if elab_loops_pressure()
                        && loop_hoist_level < self.loop_stack.len()
                        && cheap_to_recompute(self.func.dfg.insts[inst].opcode())
                    {
                        let mut k = self.loop_stack.len();
                        while k > loop_hoist_level
                            && !self.call_loops.contains(&self.loop_stack[k - 1].lp)
                        {
                            k -= 1;
                        }
                        k
                    } else {
                        loop_hoist_level
                    };
                    trace!(
                        " -> loop hoist level: {:?}; cur loop depth: {:?}, loop_stack: {:?}",
                        loop_hoist_level, active_loop_depth, self.loop_stack,
                    );

                    // We know that this is a pure inst, because
                    // non-pure roots have already been placed in the
                    // value-to-elab'd-value map, so they will not
                    // reach this stage of processing.
                    //
                    // We now must determine the location at which we
                    // place the instruction. This is the current
                    // block *unless* we hoist above a loop when all
                    // args are loop-invariant (and this op is pure).
                    let (scope_depth, before, insert_block) = if if elab_pop_on() {
                        // PLIRON_ELABPOP (default on): the pre-0.137
                        // no-hoist condition, against the full stack
                        // length.
                        loop_hoist_level == self.loop_stack.len()
                    } else {
                        loop_hoist_level >= active_loop_depth
                    } {
                        // Depends on some value at the current
                        // loop depth, or remat forces it here:
                        // place it at the current location.
                        (
                            self.value_to_elaborated_value.depth(),
                            before,
                            self.func.layout.inst_block(before).unwrap(),
                        )
                    } else {
                        // Does not depend on any args at current
                        // loop depth: hoist out of loop.
                        self.stats.elaborate_licm_hoist += 1;
                        let data = &self.loop_stack[loop_hoist_level];
                        // `data.hoist_block` should dominate `before`'s block.
                        let before_block = self.func.layout.inst_block(before).unwrap();
                        debug_assert!(self.domtree.block_dominates(data.hoist_block, before_block));
                        // Determine the instruction at which we
                        // insert in `data.hoist_block`.
                        let before = self.func.layout.last_inst(data.hoist_block).unwrap();
                        (data.scope_depth as usize, before, data.hoist_block)
                    };

                    // PLIRON_ELABKEEP: not deeper than the pipeline had it.
                    let ka = keep_addr_inst(self.func, inst, arg_values);
                    let mut ka_remat = false;
                    let (scope_depth, before, insert_block) = match Self::keep_out_of_loop(
                        self.func,
                        self.loop_analysis,
                        self.orig_block,
                        self.use_blocks,
                        self.loop_insts,
                        &self.loop_entries,
                        &self.call_loops,
                        inst,
                        insert_block,
                        arg_values,
                        wide_const(self.func, inst).then(|| self.func.dfg.first_result(inst)),
                        keep_c2(self.func, inst),
                        keep_sym_inst(self.func, inst),
                        keep_ld_inst(self.func, inst),
                        keep_vconst(self.func, inst),
                        ka,
                    ) {
                        Some(e) => {
                            self.stats.elaborate_licm_hoist += 1;
                            let before = self.func.layout.last_inst(e.hoist_block).unwrap();
                            let const_hoist = elab_const_hoist_on();
                            if ka || const_hoist {
                                // A constant operand elaborated inside the
                                // loop must be cloned into `e.hoist_block`
                                // so the hoisted instruction stays valid.
                                for a in arg_values.iter_mut() {
                                    let is_c = if const_hoist {
                                        is_hoistable_const_val(self.func, a.value)
                                    } else {
                                        is_iconst_val(self.func, a.value)
                                    };
                                    if is_c
                                        && !self.domtree.block_dominates(a.in_block, e.hoist_block)
                                    {
                                        let ci = self.func.dfg.value_def(a.value).inst().unwrap();
                                        let nci = self.func.dfg.clone_inst(ci);
                                        self.func.layout.insert_inst(nci, before);
                                        let nv = self.func.dfg.first_result(nci);
                                        self.stats.renames.push((nv, a.value, true));
                                        self.value_to_best_value[nv] =
                                            self.value_to_best_value[a.value];
                                        a.value = nv;
                                        a.in_block = e.hoist_block;
                                        ka_remat = true;
                                    }
                                }
                            }
                            (e.scope_depth as usize, before, e.hoist_block)
                        }
                        None => (scope_depth, before, insert_block),
                    };

                    // PLIRON_ELABKEEP_SIB: keep multi-sibling pure subtrees in
                    // the highest valid ancestor block between `orig` and
                    // `insert_block` (clamped by `max_arg_depth`) inside the
                    // same loop so sibling branches share one computation
                    // instead of cloning.
                    let (scope_depth, before, insert_block) = if elab_keep_sib_on()
                        && self.keep_sib.contains(&inst)
                        && let Some(&(orig, _)) = self.orig_block.get(&inst)
                        && orig != insert_block
                        && self.open_scope_depth[orig] != u32::MAX
                        && !self
                            .func
                            .dfg
                            .inst_results(inst)
                            .iter()
                            .any(|r| self.remat_values.contains(r))
                    {
                        let orig_depth = self.open_scope_depth[orig] as usize;
                        let max_arg_depth = arg_values
                            .iter()
                            .map(|a| self.open_scope_depth[a.in_block] as usize)
                            .max()
                            .unwrap_or(0);
                        let target_depth = orig_depth.max(max_arg_depth);
                        if target_depth > 0
                            && target_depth < scope_depth
                            && target_depth <= self.open_blocks.len()
                        {
                            let target_block = self.open_blocks[target_depth - 1];
                            if self.loop_analysis.innermost_loop(target_block)
                                == self.loop_analysis.innermost_loop(insert_block)
                            {
                                let before = self.func.layout.last_inst(target_block).unwrap();
                                (target_depth, before, target_block)
                            } else {
                                (scope_depth, before, insert_block)
                            }
                        } else {
                            (scope_depth, before, insert_block)
                        }
                    } else {
                        (scope_depth, before, insert_block)
                    };

                    trace!(
                        " -> decided to place: before {} insert_block {}",
                        before, insert_block
                    );

                    // Now that we have the location for the
                    // instruction, check if any of its args are remat
                    // values. If so, and if we don't have a copy of
                    // the rematerializing instruction for this block
                    // yet, create one.
                    let mut remat_arg = ka_remat;
                    // `PLIRON_REMAT_SADDR_IDX`: `inst` adds two computed
                    // values (an indexed address).
                    let idx_add = remat_saddr_idx_on()
                        && self.func.dfg.insts[inst].opcode() == Opcode::Iadd
                        && arg_values.len() == 2
                        && arg_values.iter().all(|a| {
                            self.func
                                .dfg
                                .value_def(a.value)
                                .inst()
                                .is_some_and(|d| self.func.dfg.insts[d].opcode() != Opcode::Iconst)
                        });
                    for arg_value in arg_values.iter_mut() {
                        if Self::maybe_remat_arg(
                            &self.remat_values,
                            &mut self.func,
                            &mut self.remat_copies,
                            self.loop_analysis,
                            &self.call_loops,
                            insert_block,
                            before,
                            arg_value,
                            &mut self.stats,
                            idx_add,
                        ) {
                            remat_arg = true;
                        }
                    }

                    // Now we need to place `inst` at the computed
                    // location (just before `before`). Note that
                    // `inst` may already have been placed somewhere
                    // else, because a pure node may be elaborated at
                    // more than one place. In this case, we need to
                    // duplicate the instruction (and return the
                    // `Value`s for that duplicated instance instead).
                    //
                    // Also clone if we rematerialized, because we
                    // don't want to rewrite the args in the original
                    // copy.
                    trace!("need inst {} before {}", inst, before);
                    let inst = if self.func.layout.inst_block(inst).is_some() || remat_arg {
                        // Clone the inst!
                        let new_inst = self.func.dfg.clone_inst(inst);
                        trace!(
                            " -> inst {} already has a location; cloned to {}",
                            inst, new_inst
                        );
                        // Create mappings in the
                        // value-to-elab'd-value map from original
                        // results to cloned results.
                        for (&result, &new_result) in self
                            .func
                            .dfg
                            .inst_results(inst)
                            .iter()
                            .zip(self.func.dfg.inst_results(new_inst).iter())
                        {
                            let elab_value = ElaboratedValue {
                                value: new_result,
                                in_block: insert_block,
                            };
                            let best_result = self.value_to_best_value[result];
                            self.value_to_elaborated_value.insert_if_absent_with_depth(
                                &NullCtx,
                                best_result.1,
                                elab_value,
                                scope_depth,
                            );

                            self.stats.renames.push((new_result, result, true));
                            self.value_to_best_value[new_result] = best_result;

                            trace!(
                                " -> cloned inst has new result {} for orig {}",
                                new_result, result
                            );
                        }
                        new_inst
                    } else {
                        trace!(" -> no location; using original inst");
                        // Create identity mappings from result values
                        // to themselves in this scope, since we're
                        // using the original inst.
                        for &result in self.func.dfg.inst_results(inst) {
                            let elab_value = ElaboratedValue {
                                value: result,
                                in_block: insert_block,
                            };
                            let best_result = self.value_to_best_value[result];
                            self.value_to_elaborated_value.insert_if_absent_with_depth(
                                &NullCtx,
                                best_result.1,
                                elab_value,
                                scope_depth,
                            );
                            trace!(" -> inserting identity mapping for {}", result);
                        }
                        inst
                    };

                    // Place the inst just before `before`.
                    assert!(
                        is_pure_for_egraph(self.func, inst),
                        "something has gone very wrong if we are elaborating effectful \
                         instructions, they should have remained in the skeleton"
                    );
                    self.func.layout.insert_inst(inst, before);

                    // Update the inst's arguments.
                    self.func
                        .dfg
                        .overwrite_inst_values(inst, arg_values.into_iter().map(|ev| ev.value));

                    // Now that we've consumed the arg values, pop
                    // them off the stack.
                    self.elab_result_stack.truncate(arg_idx);

                    // Push the requested result index of the
                    // instruction onto the elab-results stack.
                    self.elab_result_stack.push(ElaboratedValue {
                        in_block: insert_block,
                        value: self.func.dfg.inst_results(inst)[result_idx],
                    });
                }
            }
        }
    }

    fn elaborate_block(&mut self, elab_values: &mut Vec<Value>, idom: Option<Block>, block: Block) {
        trace!("elaborate_block: block {}", block);
        self.start_block(idom, block);

        // Iterate over the side-effecting skeleton using the linked
        // list in Layout. We will insert instructions that are
        // elaborated *before* `inst`, so we can always use its
        // next-link to continue the iteration.
        let mut next_inst = self.func.layout.first_inst(block);
        let mut first_branch = None;
        while let Some(inst) = next_inst {
            trace!(
                "elaborating inst {} with results {:?}",
                inst,
                self.func.dfg.inst_results(inst)
            );
            // Record the first branch we see in the block; all
            // elaboration for args of *any* branch must be inserted
            // before the *first* branch, because the branch group
            // must remain contiguous at the end of the block.
            if self.func.dfg.insts[inst].opcode().is_branch() && first_branch == None {
                first_branch = Some(inst);
            }

            // Determine where elaboration inserts insts.
            let before = first_branch.unwrap_or(inst);
            trace!(" -> inserting before {}", before);

            elab_values.extend(self.func.dfg.inst_values(inst));
            for arg in elab_values.iter_mut() {
                trace!(" -> arg {}", *arg);
                // Elaborate the arg, placing any newly-inserted insts
                // before `before`. Get the updated value, which may
                // be different than the original.
                let mut new_arg = self.elaborate_eclass_use(*arg, before);
                Self::maybe_remat_arg(
                    &self.remat_values,
                    &mut self.func,
                    &mut self.remat_copies,
                    self.loop_analysis,
                    &self.call_loops,
                    block,
                    inst,
                    &mut new_arg,
                    &mut self.stats,
                    false,
                );
                trace!("   -> rewrote arg to {:?}", new_arg);
                *arg = new_arg.value;
            }
            self.func
                .dfg
                .overwrite_inst_values(inst, elab_values.drain(..));

            // We need to put the results of this instruction in the
            // map now.
            for &result in self.func.dfg.inst_results(inst) {
                trace!(" -> result {}", result);
                let best_result = self.value_to_best_value[result];
                self.value_to_elaborated_value.insert_if_absent(
                    &NullCtx,
                    best_result.1,
                    ElaboratedValue {
                        in_block: block,
                        value: result,
                    },
                );
            }

            next_inst = self.func.layout.next_inst(inst);
        }
    }

    fn elaborate_domtree(&mut self, domtree: &DominatorTree) {
        self.block_stack.push(BlockStackEntry::Elaborate {
            block: self.func.layout.entry_block().unwrap(),
            idom: None,
        });

        // A temporary workspace for elaborate_block, allocated here to maximize the use of the
        // allocation.
        let mut elab_values = Vec::new();

        while let Some(top) = self.block_stack.pop() {
            match top {
                BlockStackEntry::Elaborate { block, idom } => {
                    self.block_stack.push(BlockStackEntry::Pop {
                        block,
                        loop_depth: self.loop_stack.len(),
                    });
                    self.value_to_elaborated_value.increment_depth();
                    if elab_keep_sib_on() {
                        self.open_blocks.push(block);
                        self.open_scope_depth[block] =
                            self.value_to_elaborated_value.depth() as u32;
                    }

                    self.elaborate_block(&mut elab_values, idom, block);

                    // Push children. We are doing a preorder
                    // traversal so we do this after processing this
                    // block above.
                    let block_stack_end = self.block_stack.len();
                    for child in self.ctrl_plane.shuffled(domtree.children(block)) {
                        self.block_stack.push(BlockStackEntry::Elaborate {
                            block: child,
                            idom: Some(block),
                        });
                    }
                    // Reverse what we just pushed so we elaborate in
                    // original block order. (The domtree iter is a
                    // single-ended iter over a singly-linked list so
                    // we can't `.rev()` above.)
                    self.block_stack[block_stack_end..].reverse();
                }
                BlockStackEntry::Pop { block, loop_depth } => {
                    if elab_keep_sib_on() {
                        self.open_scope_depth[block] = u32::MAX;
                        self.open_blocks.pop();
                    }
                    self.value_to_elaborated_value.decrement_depth();
                    // PLIRON_ELABLOOPS=1: `start_block` rebuilds the loop
                    // stack from each block's nest rather than maintaining it
                    // as a domtree-subtree stack, so `loop_depth` is not a
                    // valid length to restore here (the rebuilt stack can be
                    // shorter than the depth captured for an ancestor).
                    // PLIRON_ELABPOP (default on): pre-0.137 there was
                    // no truncation at all; the lazy pop in
                    // `start_block` owns entry lifetime in that mode.
                    if !elab_loops_on() && !elab_pop_on() {
                        for entry in &self.loop_stack[loop_depth..] {
                            self.loop_stack_index[entry.lp] = NOT_ON_LOOP_STACK;
                        }
                        self.loop_stack.truncate(loop_depth);
                    }
                }
            }
        }
    }

    pub(crate) fn elaborate(&mut self) {
        self.stats.elaborate_func += 1;
        self.stats.elaborate_func_pre_insts += self.func.dfg.num_insts() as u64;
        self.compute_best_values();
        self.elaborate_domtree(&self.domtree);
        self.stats.elaborate_func_post_insts += self.func.dfg.num_insts() as u64;
    }
}
