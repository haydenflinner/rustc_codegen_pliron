//! Cranelift-IR peepholes its egraph lacks.
//!
//! `(K & (1 << s)) != 0` on i128 constants (rustc's `u128` bitset idiom, e.g.
//! `is_id_continue`'s ASCII mask) becomes an i64 select + shift, like LLVM's
//! lowering, instead of a full i128 shift and mask.
//!
//! `uextend (band|bor|bxor a, b)` on narrow ints becomes the op on extended
//! operands, so `uextend (load.i8)` folds into one `movzx` instead of a byte
//! op followed by another `movzx` (UTF-8 decoding, `u8` flag tests).
//!
//! A `load.i8`/`load.i16`/`load.i32` that is also `uextend`ed becomes one
//! zero-extending `uload` to i64; the narrow value and the extensions
//! become `ireduce`s, which are free. x64 only folds `uextend (load)`
//! when the load has a single use, so otherwise it re-extends the
//! already-`movzx`ed register (`movl` already zeroes the upper bits, so
//! `uload32` and `load.i32` emit the same insn — this just drops the
//! extra vreg regalloc had to coalesce).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::entity::packed_option::ReservedValue;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, FloatCC, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, ExternalName, Function, Inst, InstBuilder, InstructionData,
    LibCall, MemFlagsData, Opcode, Type, Value, ValueDef, types,
};
use crate::vmap::{BMap, BSet, VMap};
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;

/// On an aarch64 target (set by the pipeline from the ISA; `PLIRON_BIGOFF=0`
/// disables): memory offsets the encoder cannot take as an immediate are not
/// folded, and are split into a hoistable `base + hi` plus a small
/// offset (see `amode_off_fits`).
static BIGOFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_bigoff(on: bool) {
    BIGOFF.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn bigoff_on() -> bool {
    BIGOFF.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether an aarch64 load/store of `ty` encodes `[base + off]` without
/// materializing the offset: `ldur`'s signed 9-bit, or the scaled
/// unsigned 12-bit (`off` a multiple of the access size, up to
/// `4095 * size`). Beyond that the lowering spends `mov`+`movk` on the
/// offset at every access (miniz_oxide's `compress_inner` reads three
/// `Box` fields at `d + 0x10018..0x10028` per byte: 224 `movk` in one
/// function, LLVM none).
pub fn amode_off_fits(ty: Type, off: i64) -> bool {
    if (-256..=255).contains(&off) {
        return true;
    }
    let size = i64::from(ty.bytes().max(1));
    off >= 0 && off % size == 0 && off / size <= 4095
}

/// The `(hi, lo)` split of an unencodable offset: `hi` a multiple of
/// 4096 (one `add base, #hi, lsl #12` when it fits 24 bits, hoistable
/// when `base` is), `lo` in `0..4096`.
fn bigoff_split(off: i64) -> (i64, i64) {
    let lo = off.rem_euclid(4096);
    (off - lo, lo)
}

/// Per-rule hit counters (`rule:<name> <k> <fn>` under PLIRON_STATS, taken
/// after each step): the migration criterion for a rule moved into the
/// egraph (`opts/pliron.isle`) is its Rust counter dropping to zero.
pub const RULE_NAMES: [&str; 2] = ["addnorm", "icmpk"];
const R_ADDNORM: usize = 0;
const R_ICMPK: usize = 1;
thread_local! {
    static RULE_HITS: std::cell::Cell<[usize; 2]> = const { std::cell::Cell::new([0; 2]) };
}
fn hit(r: usize) {
    RULE_HITS.with(|h| {
        let mut a = h.get();
        a[r] += 1;
        h.set(a);
    });
}

/// `PLIRON_RULE_TRACE=1`: the instruction a counted rule fires on, as it
/// stands before the rewrite, with its operands' defining instructions
/// (`trace:<rule> <inst> <= [defs]` under `pliron::stats`), so the shapes
/// a migrated rule still leaves for the late sweep can be classified.
fn hit_trace(r: usize, func: &Function, inst: Inst) {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_RULE_TRACE", "1"));
    if *ON && pliron_cfg::tracing_on() {
        let args: Vec<String> = func
            .dfg
            .inst_args(inst)
            .iter()
            .map(|&a| {
                let a = func.dfg.resolve_aliases(a);
                match func.dfg.value_def(a).inst() {
                    Some(d) => format!("{}", func.dfg.display_inst(d)),
                    None => format!("{a} (param)"),
                }
            })
            .collect();
        tracing::info!(
            target: "pliron::stats",
            "trace:{} {} <= [{}]",
            RULE_NAMES[r],
            func.dfg.display_inst(inst),
            args.join(" | ")
        );
    }
}
/// Drain the counters: `(name, hits)` for every rule that fired.
pub fn take_rule_hits() -> Vec<(&'static str, usize)> {
    RULE_HITS.with(|h| {
        let a = h.replace([0; 2]);
        RULE_NAMES.iter().zip(a).filter(|(_, k)| *k > 0).map(|(n, k)| (*n, k)).collect()
    })
}

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// Full-width integer constant: a plain `iconst`, or the `iconcat` of two
/// `iconst`s that ≥65-bit constants arrive as (see `iconst128`).
fn kval(func: &Function, v: Value) -> Option<u128> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits() as u64 as u128),
        InstructionData::Binary {
            opcode: Opcode::Iconcat,
            args,
        } => Some(
            iconst(func, args[0])? as u64 as u128 | (iconst(func, args[1])? as u64 as u128) << 64,
        ),
        _ => None,
    }
}

/// `c` as a `w`-bit integer constant of type `ty` — an `iconcat` pair for
/// i128, a plain `iconst` below.
fn kcon(pos: &mut FuncCursor, ty: Type, w: u32, c: u128) -> Value {
    if w <= 64 {
        pos.ins().iconst(ty, sext(c as u64, w))
    } else {
        let lo = pos.ins().iconst(types::I64, c as u64 as i64);
        let hi = pos.ins().iconst(types::I64, (c >> 64) as u64 as i64);
        pos.ins().iconcat(lo, hi)
    }
}

fn sext(v: u64, bits: u32) -> i64 {
    let sh = 64 - bits.min(64);
    ((v << sh) as i64) >> sh
}

/// `v`'s iconst sign-extended at its own width — `iconst.i32 -1` stores
/// `0xFFFFFFFF`, so raw `iconst()` reads `-1`-in-type as a huge positive
/// and breaks every signed comparison/koff accumulation.
fn sconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let d = func.dfg.value_def(v).inst()?;
    let InstructionData::UnaryImm {
        opcode: Opcode::Iconst,
        imm,
    } = func.dfg.insts[d]
    else {
        return None;
    };
    let w = func.dfg.value_type(func.dfg.first_result(d)).bits();
    Some(sext(imm.bits() as u64, w))
}

/// `i` is a signed-overflow-checked add whose overflow arm cannot
/// continue: the flag branches immediately to a trap (possibly through
/// empty forwarding blocks). The sum result itself is wrapping in CLIF;
/// this control-flow shape is what makes it a monotone signed recurrence.
fn checked_sadd(func: &Function, i: Inst) -> bool {
    let InstructionData::Binary {
        opcode: Opcode::SaddOverflow,
        ..
    } = func.dfg.insts[i]
    else {
        return false;
    };
    let res = func.dfg.inst_results(i);
    if res.len() != 2 {
        return false;
    }
    let flag = func.dfg.resolve_aliases(res[1]);
    let Some(db) = func.layout.inst_block(i) else {
        return false;
    };
    func.layout.block_insts(db).any(|bi| {
        let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[bi] else {
            return false;
        };
        if func.dfg.resolve_aliases(arg) != flag {
            return false;
        }
        let mut ovf = blocks[0].block(&func.dfg.value_lists);
        for _ in 0..4 {
            let Some(t) = func.layout.last_inst(ovf) else {
                return false;
            };
            if func.dfg.insts[t].opcode() == Opcode::Trap {
                return true;
            }
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    ovf = destination.block(&func.dfg.value_lists);
                }
                _ => return false,
            }
        }
        false
    })
}

/// `v` as `h[param] + offset`, following relay block params inside one
/// loop. Unlike a plain dataflow scan this understands the rotated shape
/// where the increment is computed in the body, carried through the
/// latch header, and passed back to the loop header. Arithmetic is
/// accepted only through checked-overflow adds whose overflow path traps.
fn checked_rec_expr(
    func: &Function,
    cfg: &ControlFlowGraph,
    h: Block,
    inset: &FxHashSet<Block>,
    v: Value,
    depth: usize,
) -> Option<(usize, i64)> {
    if depth == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        ValueDef::Param(b, pi) if b == h => Some((pi, 0)),
        ValueDef::Param(b, m) if inset.contains(&b) => {
            let mut out = None;
            for p in cfg.pred_iter(b) {
                if !inset.contains(&p.block) {
                    continue;
                }
                for bc in func.dfg.insts[p.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != b {
                        continue;
                    }
                    let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(m) else {
                        return None;
                    };
                    let e = checked_rec_expr(func, cfg, h, inset, a, depth - 1)?;
                    if out.is_some_and(|o| o != e) {
                        return None;
                    }
                    out = Some(e);
                }
            }
            out
        }
        ValueDef::Result(i, _) => {
            if !checked_sadd(func, i) {
                return None;
            }
            let InstructionData::Binary { args, .. } = func.dfg.insts[i] else {
                return None;
            };
            for (x, c) in [(args[0], args[1]), (args[1], args[0])] {
                if let Some(s) = sconst(func, c)
                    && let Some((k, d)) = checked_rec_expr(func, cfg, h, inset, x, depth - 1)
                {
                    return Some((k, d + s));
                }
            }
            None
        }
        _ => None,
    }
}

/// Values confined to the nonnegative signed half by a monotone checked
/// recurrence. The seed is a natural-loop header parameter whose outside
/// entries are nonnegative constants and whose back-edges all increment
/// that same parameter by a positive constant through trapping
/// `sadd_overflow` sequences. A small forward propagation then covers
/// relay params and the incremented values themselves — importantly the
/// rotated `for _ in 0..3` counter in miniz_oxide's `compress_inner`,
/// where the compare runs on a latch relay of the header IV. Once such a
/// value is known nonnegative, its signed compares against nonnegative
/// constants are exactly the unsigned compares counted-loop unrolling
/// recognizes.
fn nonnegative_ivs(func: &Function) -> FxHashSet<Value> {
    use cranelift_codegen::loop_analysis::LoopAnalysis;

    // A seed needs a back edge whose step `checked_rec_expr` reads as a
    // positive increment, and only a `checked_sadd` result adds one: with
    // no `sadd_overflow` in the layout there is no seed and the set is
    // empty, so skip the CFG, dominator tree and loop analysis.
    let any_sadd = func.layout.blocks().any(|b| {
        func.layout
            .block_insts(b)
            .any(|i| func.dfg.insts[i].opcode() == Opcode::SaddOverflow)
    });
    if !any_sadd {
        return FxHashSet::default();
    }

    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(func, &cfg, &dt);
    let mut out = FxHashSet::default();

    // Seed the header params of monotone checked recurrences.
    for lp in la.loops() {
        let h = la.loop_header(lp);
        let inset: FxHashSet<Block> = func
            .layout
            .blocks()
            .filter(|&b| la.is_in_loop(b, lp))
            .collect();
        if inset.len() > 64 {
            continue;
        }
        for (pi, &hp) in func.dfg.block_params(h).iter().enumerate() {
            let ty = func.dfg.value_type(hp);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                continue;
            }
            let mut entries = 0usize;
            let mut steps = 0usize;
            let mut ok = true;
            for pred in cfg.pred_iter(h) {
                for bc in func.dfg.insts[pred.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .filter(|bc| bc.block(&func.dfg.value_lists) == h)
                {
                    let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(pi) else {
                        ok = false;
                        continue;
                    };
                    let a = func.dfg.resolve_aliases(a);
                    if inset.contains(&pred.block) {
                        match checked_rec_expr(func, &cfg, h, &inset, a, 8) {
                            Some((k, s)) if k == pi && s > 0 => steps += 1,
                            _ => ok = false,
                        }
                    } else if sconst(func, a).is_some_and(|k| k >= 0) {
                        entries += 1;
                    } else {
                        ok = false;
                    }
                }
            }
            if ok && entries > 0 && steps > 0 {
                out.insert(hp);
            }
        }
    }
    if out.is_empty() {
        return out;
    }

    // Propagate across checked increments and block params. Cyclic
    // self-justification cannot start: every seed above has a concrete
    // nonnegative outside entry, and each propagation uses an already
    // proven value.
    for _ in 0..16 {
        let mut changed = false;
        for b in func.layout.blocks().collect::<Vec<_>>() {
            for i in func.layout.block_insts(b).collect::<Vec<_>>() {
                if !checked_sadd(func, i) {
                    continue;
                }
                let InstructionData::Binary { args, .. } = func.dfg.insts[i] else {
                    continue;
                };
                let good = [(args[0], args[1]), (args[1], args[0])].iter().any(|&(x, c)| {
                    out.contains(&func.dfg.resolve_aliases(x)) && sconst(func, c).is_some_and(|s| s > 0)
                });
                if good {
                    let r = func.dfg.inst_results(i)[0];
                    changed |= out.insert(r);
                }
            }
            for (pi, &p) in func.dfg.block_params(b).iter().enumerate() {
                if out.contains(&p) {
                    continue;
                }
                let mut edges = 0usize;
                let mut ok = true;
                for pred in cfg.pred_iter(b) {
                    for bc in func.dfg.insts[pred.inst]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .filter(|bc| bc.block(&func.dfg.value_lists) == b)
                    {
                        let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(pi) else {
                            ok = false;
                            continue;
                        };
                        let a = func.dfg.resolve_aliases(a);
                        if out.contains(&a) || sconst(func, a).is_some_and(|k| k >= 0) {
                            edges += 1;
                        } else {
                            ok = false;
                        }
                    }
                }
                if ok && edges > 0 {
                    changed |= out.insert(p);
                }
            }
        }
        if !changed {
            break;
        }
    }
    out
}

/// Rewrite signed compares of the proven-nonnegative recurrence values
/// above against positive constants to the equivalent unsigned compares.
/// Kept separate from the main peephole scan so `loadfwd`'s first,
/// pre-rotation run can expose counted loops to `bunroll`.
pub(crate) fn canon_nonneg_iv_compares(func: &mut Function) -> usize {
    let nn = nonnegative_ivs(func);
    if nn.is_empty() {
        return 0;
    }
    let mut edits: Vec<(Inst, IntCC)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let ucc = match cond {
                IntCC::SignedLessThan => IntCC::UnsignedLessThan,
                IntCC::SignedLessThanOrEqual => IntCC::UnsignedLessThanOrEqual,
                IntCC::SignedGreaterThan => IntCC::UnsignedGreaterThan,
                IntCC::SignedGreaterThanOrEqual => IntCC::UnsignedGreaterThanOrEqual,
                _ => continue,
            };
            let ty = func.dfg.value_type(args[0]);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                continue;
            }
            let Some(k) = iconst(func, args[1]) else {
                continue;
            };
            let bits = ty.bits();
            let um = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let k = sext((k as u64) & um, bits);
            if k > 0 && nn.contains(&func.dfg.resolve_aliases(args[0])) {
                edits.push((i, ucc));
            }
        }
    }
    let n = edits.len();
    for (i, ucc) in edits {
        if let InstructionData::IntCompare { cond: ccp, .. } = &mut func.dfg.insts[i] {
            *ccp = ucc;
        }
    }
    n
}

/// `v` as `base + k` through `iadd`/`isub` of constants, with every
/// `symbol_value` of one global as the same base (GVN keeps them apart).
fn sym_base(func: &Function, v: Value) -> (Result<Value, cranelift_codegen::ir::GlobalValue>, i64) {
    let mut v = func.dfg.resolve_aliases(v);
    let mut k: i64 = 0;
    for _ in 0..8 {
        let Some(d) = func.dfg.value_def(v).inst() else { break };
        match func.dfg.insts[d] {
            InstructionData::UnaryGlobalValue { opcode: Opcode::SymbolValue, global_value } => {
                return (Err(global_value), k);
            }
            InstructionData::Binary { opcode: op @ (Opcode::Iadd | Opcode::Isub), args } => {
                if let Some(c) = sconst(func, args[1]) {
                    k = if op == Opcode::Iadd { k.wrapping_add(c) } else { k.wrapping_sub(c) };
                    v = func.dfg.resolve_aliases(args[0]);
                } else if op == Opcode::Iadd
                    && let Some(c) = sconst(func, args[0])
                {
                    k = k.wrapping_add(c);
                    v = func.dfg.resolve_aliases(args[1]);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (Ok(v), k)
}

/// `a - b` as a constant when both are offsets from one base
/// (`PLIRON_SYMSUB`): a `&'static str`'s length arrives as `(sym + n) -
/// sym` from two `symbol_value`s, so `push_str("<p>")`'s memcpy kept a
/// runtime length and stayed a libc call (pulldown's `HtmlWriter::run`:
/// ~22k extra memcpy calls of 1-14 bytes).
fn sym_delta(func: &Function, a: Value, b: Value) -> Option<i64> {
    let ty = func.dfg.value_type(a);
    if !ty.is_int() || ty.bits() != 64 {
        return None;
    }
    let (ba, ka) = sym_base(func, a);
    let (bb, kb) = sym_base(func, b);
    (ba == bb).then(|| ka.wrapping_sub(kb))
}

/// `v` is `iconst` of all-ones in `ty` — the width-aware `-1`.
fn allones(func: &Function, v: Value, ty: Type) -> bool {
    let m = if ty.bits() >= 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    iconst(func, v).is_some_and(|k| (k as u64) & m == m)
}

/// Tight unsigned ceiling on `v` — its proven maximum value. Defaults to the
/// type's max; narrower through `uextend` (a `u8` index extended to i64 is at
/// most 255), `band` masks, `ushr`, `urem`, and narrow `uload*`. Used to fold
/// `icmp`s whose constant bound lies outside the operand's range
/// (`x8 < 0x100000`); `bcheck` also calls it for bounded-index versioning.
pub fn vmax(func: &Function, v: Value) -> u64 {
    vmax_d(func, v, 8)
}

fn vmax_d(func: &Function, v: Value, depth: usize) -> u64 {
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    let ty_umax = if ty.bits() >= 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    if !ty.is_int() || ty.is_vector() || depth == 0 {
        return ty_umax;
    }
    let mut hi = ty_umax;
    let Some(d) = func.dfg.value_def(v).inst() else {
        return hi;
    };
    match func.dfg.insts[d] {
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => hi = hi.min(vmax_d(func, arg, depth - 1)),
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => hi = hi.min(imm.bits() as u64 & ty_umax),
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => {
            // `a & b`'s set bits are a subset of each operand's, so the
            // value is <= each side's own bound — recurse both.
            for a in args {
                hi = hi.min(vmax_d(func, a, depth - 1));
            }
        }
        InstructionData::Load { opcode, .. } => {
            let bits = match opcode {
                Opcode::Uload8 => 8,
                Opcode::Uload16 => 16,
                Opcode::Uload32 => 32,
                _ => 0,
            };
            if bits > 0 {
                hi = hi.min((1u64 << bits) - 1);
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Ushr,
            args,
        } => {
            // A type wider than 64 bits has no `u64` bound to shift: its
            // `ty_umax` is the "unknown" `u64::MAX`, and `x >>u 1` of an
            // `i128` can be 2^127 (an `i128` reaches here once the egraph
            // takes such functions, `PLIRON_EGSAFE_I128`; a shift of 64 or
            // more overflowed in a debug build: fuzz seeds 1276, 30177).
            if let Some(s) = iconst(func, args[1])
                && ty.bits() <= 64
            {
                // CLIF masks the shift amount to the operand width.
                let s = (s as u64) % (ty.bits() as u64);
                hi = hi.min(ty_umax >> s);
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Urem,
            args,
        } => {
            if let Some(d) = iconst(func, args[1])
                && d > 0
            {
                hi = hi.min(d as u64 - 1);
            }
        }
        // `a + b` is at most the sum of the operand bounds — the u128
        // div/rem fold's limb sum (`band`-masked chunks) lands a tight
        // bound on its `urem` dividend, unlocking divconst's lz-magic.
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } => {
            let m =
                vmax_d(func, args[0], depth - 1).saturating_add(vmax_d(func, args[1], depth - 1));
            hi = hi.min(m);
        }
        // `icmp` yields 0/1; `a ^ b` sets no bit clear in both operands.
        InstructionData::IntCompare { .. } => hi = hi.min(1),
        // `a * b` is at most the product of the operand bounds —
        // saturating keeps a wrapped product conservative.
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args,
        } => {
            let m =
                vmax_d(func, args[0], depth - 1).saturating_mul(vmax_d(func, args[1], depth - 1));
            hi = hi.min(m);
        }
        InstructionData::Unary { opcode, .. }
            if matches!(opcode, Opcode::Clz | Opcode::Ctz | Opcode::Popcnt) =>
        {
            hi = hi.min(u64::from(ty.bits()));
        }
        InstructionData::Binary {
            opcode: Opcode::Bxor | Opcode::Bor,
            args,
        } => {
            let m = vmax_d(func, args[0], depth - 1) | vmax_d(func, args[1], depth - 1);
            hi = hi.min(
                m.checked_add(1)
                    .and_then(|x| x.checked_next_power_of_two())
                    .map_or(u64::MAX, |p| p - 1),
            );
        }
        // `a << s` shifts the bound while it stays in range — the UTF-8
        // decode trees (`ishl (band x, 63), 6`) bound under the char
        // ceiling, not the type's.
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args,
        } => {
            // As `ushr`: no `u64` bound for a type wider than 64 bits
            // (`1 << (w - s)` overflowed for an `i128`: seeds 2542, 5042).
            if let Some(s) = iconst(func, args[1])
                && ty.bits() <= 64
            {
                let w = u64::from(ty.bits());
                let s = (s as u64) % w;
                let a = vmax_d(func, args[0], depth - 1);
                // The shifted-out bits are lost: `x <= a` only bounds
                // `x << s` by `a << s` while `a` has no bits at/above
                // position `w - s`.
                hi = hi.min(if s == 0 {
                    a
                } else if a < (1u64 << (w - s)) {
                    a << s
                } else {
                    ty_umax
                });
            }
        }
        // Narrowing keeps the tighter of the two bounds.
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => hi = hi.min(vmax_d(func, arg, depth - 1)),
        // `select`'s ceiling is the looser arm — the pick can't grow.
        InstructionData::Ternary {
            opcode: Opcode::Select | Opcode::SelectSpectreGuard,
            args,
        } => {
            let m = vmax_d(func, args[1], depth - 1).max(vmax_d(func, args[2], depth - 1));
            hi = hi.min(m);
        }
        _ => {}
    }
    hi
}

fn const128(func: &Function, v: Value) -> Option<(i64, i64)> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::Binary {
            opcode: Opcode::Iconcat,
            args,
        } => Some((iconst(func, args[0])?, iconst(func, args[1])?)),
        _ => None,
    }
}

/// `(K, s)` if `v` is `band K, (ishl 1, s)` with a constant i128 `K`.
fn bit_test(func: &Function, v: Value) -> Option<((i64, i64), Value)> {
    let v = func.dfg.resolve_aliases(v);
    let InstructionData::Binary {
        opcode: Opcode::Band,
        args,
    } = func.dfg.insts[func.dfg.value_def(v).inst()?]
    else {
        return None;
    };
    for (k, sh) in [(args[0], args[1]), (args[1], args[0])] {
        let Some(k) = const128(func, k) else { continue };
        let sh = func.dfg.resolve_aliases(sh);
        let Some(i) = func.dfg.value_def(sh).inst() else {
            continue;
        };
        if let InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [one, amt],
        } = func.dfg.insts[i]
            && const128(func, one) == Some((1, 0))
        {
            return Some((k, func.dfg.resolve_aliases(amt)));
        }
    }
    None
}

/// `amt` as i64 when it is `uextend x` or `uextend x & m` (`m` < 2^63).
fn narrow(pos: &mut FuncCursor, amt: Value) -> Option<Value> {
    let f = &*pos.func;
    let (a, m) = match f.dfg.insts[f.dfg.value_def(amt).inst()?] {
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => {
            let (a, b) = (
                f.dfg.resolve_aliases(args[0]),
                f.dfg.resolve_aliases(args[1]),
            );
            match (const128(f, a), const128(f, b)) {
                (_, Some((m, 0))) => (a, Some(m)),
                (Some((m, 0)), _) => (b, Some(m)),
                _ => return None,
            }
        }
        _ => (amt, None),
    };
    let InstructionData::Unary {
        opcode: Opcode::Uextend,
        arg,
    } = f.dfg.insts[f.dfg.value_def(a).inst()?]
    else {
        return None;
    };
    let x = f.dfg.resolve_aliases(arg);
    let xt = f.dfg.value_type(x);
    if xt.is_vector() || !xt.is_int() || xt.bits() > 64 {
        return None;
    }
    let x64 = if xt == types::I64 {
        x
    } else {
        pos.ins().uextend(types::I64, x)
    };
    Some(match m {
        Some(m) => {
            let c = pos.ins().iconst(types::I64, m);
            pos.ins().band(x64, c)
        }
        None => x64,
    })
}

/// `uextend`/`sextend` of a narrow `Load` emitted as the fused widening
/// load: `uextend.i32 (load.i8 p)` → `uload8.i32 p`, with the narrow
/// load rewritten to `ireduce` for its other uses — `uloads`' move
/// applied where `widen`/`dem64` mint the pair after `uloads` ran
/// (UTF-8 continuation bytes: `load.i8`+`uextend` is two wasm ops where
/// `i32.load8_u` is one). The wide load emits at the narrow load's site
/// so it inherits its dominance; the caller substitutes the returned
/// value for the extend it was about to emit.
fn ext_load(func: &mut Function, signed: bool, to: Type, v: Value) -> Option<Value> {
    let v = func.dfg.resolve_aliases(v);
    let d = func.dfg.value_def(v).inst()?;
    let InstructionData::Load {
        opcode: Opcode::Load,
        flags,
        arg,
        offset,
    } = func.dfg.insts[d]
    else {
        return None;
    };
    let nt = func.dfg.value_type(v);
    if !to.is_int()
        || to.is_vector()
        || !nt.is_int()
        || nt.is_vector()
        || nt.bits() >= to.bits()
        || to.bits() > 64
    {
        return None;
    }
    if nt.bits() == 32 && to != types::I64 {
        return None;
    }
    let flags = func.dfg.mem_flags[flags].clone();
    let mut pos = FuncCursor::new(func).at_inst(d);
    // `uload32`/`sload32` results are i64-only; the narrow loads take
    // the target type.
    let wide = match (signed, nt.bits()) {
        (false, 8) => pos.ins().uload8(to, flags, arg, offset),
        (false, 16) => pos.ins().uload16(to, flags, arg, offset),
        (false, 32) => pos.ins().uload32(flags, arg, offset),
        (true, 8) => pos.ins().sload8(to, flags, arg, offset),
        (true, 16) => pos.ins().sload16(to, flags, arg, offset),
        (true, 32) => pos.ins().sload32(flags, arg, offset),
        _ => return None,
    };
    pos.func.replace(d).ireduce(nt, wide);
    Some(wide)
}

fn widen(pos: &mut FuncCursor, inst: Inst, arg: Value) -> bool {
    let f = &*pos.func;
    let to = f.dfg.value_type(f.dfg.first_result(inst));
    if to.is_vector() || !to.is_int() || to.bits() > 64 {
        return false;
    }
    let arg = f.dfg.resolve_aliases(arg);
    let Some(d) = f.dfg.value_def(arg).inst() else {
        return false;
    };
    let InstructionData::Binary { opcode, args } = f.dfg.insts[d] else {
        return false;
    };
    if !matches!(opcode, Opcode::Band | Opcode::Bor | Opcode::Bxor) {
        return false;
    }
    // An `uextend` of a narrow `load` fuses to the widening load instead
    // of widening in two ops (`&63` continuation-byte masks read
    // `uload8.i32` directly).
    let xa = pos.func.dfg.resolve_aliases(args[0]);
    let xb = pos.func.dfg.resolve_aliases(args[1]);
    let a = ext_load(pos.func, false, to, xa).unwrap_or_else(|| pos.ins().uextend(to, xa));
    let b = ext_load(pos.func, false, to, xb).unwrap_or_else(|| pos.ins().uextend(to, xb));
    let r = pos.func.replace(inst);
    match opcode {
        Opcode::Band => r.band(a, b),
        Opcode::Bor => r.bor(a, b),
        _ => r.bxor(a, b),
    };
    true
}

fn widen_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| crate::pass_enabled("PLIRON_WIDEN"));
    *ON
}

fn uloads(func: &mut Function) -> usize {
    let mut users: rustc_hash::FxHashMap<Value, Vec<Inst>> = Default::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } = func.dfg.insts[i]
            {
                let a = func.dfg.resolve_aliases(arg);
                if let Some(d) = func.dfg.value_def(a).inst()
                    && let InstructionData::Load {
                        opcode: Opcode::Load,
                        ..
                    } = func.dfg.insts[d]
                    && matches!(func.dfg.value_type(a), types::I8 | types::I16)
                {
                    users.entry(a).or_default().push(i);
                }
            }
        }
    }
    let n = users.len();
    let mut pos = FuncCursor::new(func);
    for (r, exts) in users {
        let l = pos.func.dfg.value_def(r).inst().unwrap();
        let InstructionData::Load {
            flags, arg, offset, ..
        } = pos.func.dfg.insts[l]
        else {
            unreachable!()
        };
        let nt = pos.func.dfg.value_type(r);
        let flags = pos.func.dfg.mem_flags[flags].clone();
        pos.goto_inst(l);
        let wide = if nt == types::I8 {
            pos.ins().uload8(types::I64, flags, arg, offset)
        } else {
            pos.ins().uload16(types::I64, flags, arg, offset)
        };
        pos.func.replace(l).ireduce(nt, wide);
        for u in exts {
            let res = pos.func.dfg.first_result(u);
            let to = pos.func.dfg.value_type(res);
            if to == types::I64 {
                pos.func.dfg.clear_results(u);
                pos.func.layout.remove_inst(u);
                pos.func.dfg.change_to_alias(res, wide);
            } else if to.bits() > 64 {
                pos.func.replace(u).uextend(to, wide);
            } else {
                pos.func.replace(u).ireduce(to, wide);
            }
        }
    }
    n
}

/// Late `uload32` fold: `uextend.i64 (load.i32)` becomes one `uload32`
/// to i64, the i32 uses become an `ireduce` — x64 emits `movl` either
/// way, so this only drops the extra vreg regalloc must coalesce (the
/// `movq` it sometimes inserts between the load's reg and the extended
/// value's reg). Runs in the final-CLIF chain only: early passes
/// (licm/loadfwd/dse/bcheck/celim) match `Opcode::Load` and would lose
/// sight of the load if it were rewritten sooner.
pub fn uloads32(func: &mut Function) -> usize {
    let mut users: rustc_hash::FxHashMap<Value, Vec<Inst>> = Default::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } = func.dfg.insts[i]
                && func.dfg.value_type(func.dfg.first_result(i)) == types::I64
            {
                let a = func.dfg.resolve_aliases(arg);
                if let Some(d) = func.dfg.value_def(a).inst()
                    && let InstructionData::Load {
                        opcode: Opcode::Load,
                        ..
                    } = func.dfg.insts[d]
                    && func.dfg.value_type(a) == types::I32
                {
                    users.entry(a).or_default().push(i);
                }
            }
        }
    }
    let n = users.len();
    let mut pos = FuncCursor::new(func);
    for (r, exts) in users {
        let l = pos.func.dfg.value_def(r).inst().unwrap();
        let InstructionData::Load {
            flags, arg, offset, ..
        } = pos.func.dfg.insts[l]
        else {
            unreachable!()
        };
        let flags = pos.func.dfg.mem_flags[flags].clone();
        pos.goto_inst(l);
        let wide = pos.ins().uload32(flags, arg, offset);
        pos.func.replace(l).ireduce(types::I32, wide);
        for u in exts {
            let res = pos.func.dfg.first_result(u);
            pos.func.dfg.clear_results(u);
            pos.func.layout.remove_inst(u);
            pos.func.dfg.change_to_alias(res, wide);
        }
    }
    n
}

/// Comparisons of two values already known to be unsigned bytes are byte
/// comparisons. rustc's byte scans keep `u8`s zero-extended to word width
/// for indexing arithmetic, and the compare then emits `movzx` + word
/// `cmp` where LLVM emits an 8-bit compare (often with the table/predicate
/// byte as a memory operand). Only equality and unsigned order narrow:
/// signed order changes above 127.
pub fn icmp_u8narrow(func: &mut Function) -> usize {
    enum ByteVal {
        Wide(Value),
        Narrow(Value),
        Const(i64),
    }
    let byte_val = |func: &Function, v: Value| -> Option<ByteVal> {
        let v = func.dfg.resolve_aliases(v);
        let Some(d) = func.dfg.value_def(v).inst() else { return None };
        match func.dfg.insts[d] {
            InstructionData::Load { opcode: Opcode::Uload8, .. } => Some(ByteVal::Wide(v)),
            InstructionData::Unary { opcode: Opcode::Uextend, arg }
                if func.dfg.value_type(func.dfg.resolve_aliases(arg)) == types::I8 =>
            {
                Some(ByteVal::Narrow(func.dfg.resolve_aliases(arg)))
            }
            InstructionData::Binary { opcode: Opcode::Band, args }
                if iconst(func, args[0]) == Some(0xff) || iconst(func, args[1]) == Some(0xff) =>
            {
                Some(ByteVal::Wide(v))
            }
            InstructionData::UnaryImm { opcode: Opcode::Iconst, .. } => {
                let k = iconst(func, v)?;
                (0..=0xff).contains(&k).then_some(ByteVal::Const(k))
            }
            _ => None,
        }
    };
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let InstructionData::IntCompare { cond: cc, args, .. } = func.dfg.insts[i] else {
                continue;
            };
            let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
            if !matches!(ty, types::I16 | types::I32 | types::I64)
                || func.dfg.value_type(func.dfg.resolve_aliases(args[1])) != ty
            {
                continue;
            }
            let unsigned = matches!(
                cc,
                IntCC::Equal
                    | IntCC::NotEqual
                    | IntCC::UnsignedLessThan
                    | IntCC::UnsignedLessThanOrEqual
                    | IntCC::UnsignedGreaterThan
                    | IntCC::UnsignedGreaterThanOrEqual
            );
            if !unsigned {
                continue;
            }
            let (Some(x), Some(y)) = (byte_val(func, args[0]), byte_val(func, args[1])) else {
                continue;
            };
            let mut cur = FuncCursor::new(func).at_inst(i);
            let mut mk = |v: ByteVal| match v {
                ByteVal::Narrow(v) => v,
                ByteVal::Wide(v) => cur.ins().ireduce(types::I8, v),
                ByteVal::Const(k) => cur.ins().iconst(types::I8, k),
            };
            let x = mk(x);
            let y = mk(y);
            let InstructionData::IntCompare { args, .. } = &mut cur.func.dfg.insts[i] else {
                unreachable!()
            };
            args[0] = x;
            args[1] = y;
            n += 1;
        }
    }
    n
}

/// `PLIRON_LDNARROW=1` (opt-in): a `notrap` integer load whose every use
/// is an `ireduce` reads only its low bytes, so it becomes a load of the
/// widest reduced type at the same address (every supported target is
/// little-endian: the low bytes are at the lowest address). The reduces
/// to that type become the new load; narrower ones reduce it. The shape
/// comes from `loadfwd` forwarding a byte read of a copied aggregate
/// (an enum's tag) out of a wider copy word, `ireduce.i8 (load.i64)`,
/// which `dem64` turns into `load.i32`: wasm then emits `i32.load` plus
/// `i32.const 255; i32.and` where LLVM loads the byte (`i32.load8_u`),
/// and TurboFan keeps the `ldr` + `and`. One pass over the
/// instructions to classify the loads' uses, one over the candidates.
pub fn ldnarrow(func: &mut Function) -> usize {
    // load result -> widest reduced type so far; `None` = a use that is
    // not an `ireduce` (or a load that cannot narrow).
    let mut want: FxHashMap<Value, Option<Type>> = FxHashMap::default();
    let is_cand = |func: &Function, v: Value| -> bool {
        let Some(d) = func.dfg.value_def(v).inst() else { return false };
        let InstructionData::Load { opcode, flags, .. } = func.dfg.insts[d] else {
            return false;
        };
        if opcode != Opcode::Load && opcode != Opcode::Uload8 {
            return false;
        }
        let ty = func.dfg.value_type(v);
        ty.is_int() && ty.bits() > 8 && ty.bits() <= 64 && func.dfg.mem_flags[flags].notrap()
    };
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let reduce_to = match func.dfg.insts[i] {
                InstructionData::Unary { opcode: Opcode::Ireduce, .. } => {
                    Some(func.dfg.value_type(func.dfg.first_result(i)))
                }
                _ => None,
            };
            for v in func.dfg.inst_values(i) {
                let v = func.dfg.resolve_aliases(v);
                if !is_cand(func, v) {
                    continue;
                }
                let e = want.entry(v).or_insert(reduce_to);
                *e = match (*e, reduce_to) {
                    (Some(a), Some(r)) => Some(if r.bits() > a.bits() { r } else { a }),
                    _ => None,
                };
            }
        }
    }
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    let mut cands: Vec<(Value, Type)> =
        want.into_iter().filter_map(|(v, t)| t.map(|t| (v, t))).collect();
    // Deterministic order (the map is hashed).
    cands.sort_by_key(|&(v, _)| v.index());
    let mut retarget: FxHashMap<Value, (Value, Type)> = FxHashMap::default();
    for (v, nt) in cands {
        let l = pos.func.dfg.value_def(v).inst().unwrap();
        let InstructionData::Load { opcode, flags, arg, offset, .. } = pos.func.dfg.insts[l] else {
            unreachable!()
        };
        // A zero-extending byte load only reads one byte. Its wide result
        // can narrow to i8, but never to i16/i32: the upper bits are zeros,
        // not the following bytes of memory (which a plain wider load would
        // have read).
        if opcode == Opcode::Uload8 && nt != types::I8 {
            continue;
        }
        let flags = pos.func.dfg.mem_flags[flags].clone();
        pos.goto_inst(l);
        let nl = pos.ins().load(nt, flags, arg, offset);
        retarget.insert(v, (nl, nt));
        n += 1;
    }
    if n == 0 {
        return 0;
    }
    // Rewrite the reduces, then drop the wide loads (no uses left).
    let mut dead = Vec::new();
    for b in pos.func.layout.blocks().collect::<Vec<_>>() {
        let mut cur = pos.func.layout.first_inst(b);
        while let Some(i) = cur {
            cur = pos.func.layout.next_inst(i);
            let InstructionData::Unary { opcode: Opcode::Ireduce, arg } = pos.func.dfg.insts[i] else {
                continue;
            };
            let a = pos.func.dfg.resolve_aliases(arg);
            let Some(&(nl, nt)) = retarget.get(&a) else { continue };
            let res = pos.func.dfg.first_result(i);
            if pos.func.dfg.value_type(res) == nt {
                pos.func.dfg.clear_results(i);
                pos.func.layout.remove_inst(i);
                pos.func.dfg.change_to_alias(res, nl);
            } else {
                pos.func.dfg.inst_args_mut(i)[0] = nl;
            }
        }
    }
    for (v, _) in retarget.iter() {
        if let Some(l) = pos.func.dfg.value_def(*v).inst() {
            dead.push(l);
        }
    }
    dead.sort_by_key(|i| i.index());
    reap_dead(pos.func, &dead);
    n
}

/// `PLIRON_I128ID=1` (opt-in): identities on 128-bit integers, whose
/// constants arrive as `iconcat` of two `iconst`s that the egraph does not
/// see as one constant. `x | 0`, `x ^ 0`, `x + 0`, `x - 0`, `0 + x` and
/// `0 | x` become `x`, and `x & 0` becomes the zero. foldhash's `u128`
/// sponge starts at zero (`sponge |= x << len`): lol_html's
/// `Stack::build_state` kept an `orr` with a zero register on every hash,
/// and the zero itself live (and spilled) across the whole function. One
/// pass over the instructions.
pub fn i128_identities(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::Binary { opcode, args } = pos.func.dfg.insts[inst] else {
                continue;
            };
            let res = pos.func.dfg.first_result(inst);
            if pos.func.dfg.value_type(res) != types::I128 {
                continue;
            }
            let z = |v: Value| kval(pos.func, v) == Some(0);
            let keep = match opcode {
                Opcode::Bor | Opcode::Bxor | Opcode::Iadd if z(args[1]) => Some(args[0]),
                Opcode::Bor | Opcode::Bxor | Opcode::Iadd if z(args[0]) => Some(args[1]),
                Opcode::Isub if z(args[1]) => Some(args[0]),
                Opcode::Band if z(args[1]) => Some(args[1]),
                Opcode::Band if z(args[0]) => Some(args[0]),
                _ => None,
            };
            if let Some(v) = keep {
                let v = pos.func.dfg.resolve_aliases(v);
                pos.func.dfg.clear_results(inst);
                pos.remove_inst_and_step_back();
                pos.func.dfg.change_to_alias(res, v);
                n += 1;
            }
        }
    }
    n
}

/// One i64 value's use in `dem64`'s web.
#[derive(Clone, Copy)]
enum Dem64Use {
    /// `ireduce` — reads only the low bits; always a safe sink.
    Reduce,
    /// `brif` condition — safe when the value stays < 2^32.
    Cond,
    /// `icmp.i64` operand — safe when the compare narrows exactly.
    Cmp(Inst),
    /// Operand of another demotion candidate — safe iff the
    /// consuming inst is itself demoted.
    Web(Inst),
    /// Anything else (edge args, calls, returns, stores, high-half
    /// reads, load addresses) — escapes the web, blocking demotion.
    Hard,
}

/// Whether `inst`'s i64 result can be re-emitted as the i32 op that
/// produces the same low 32 bits: widenings, u32 loads, constants,
/// low-half-only binops (`band`/`iadd`/`ishl`…), selects.
///
/// `ushr` needs the shifted operand < 2^32 (high-half bits otherwise
/// reach into the low word); `ishl`/`ushr` need the amount < 32 (CLIF
/// masks i64 shifts to 63, i32 to 31). `sshr` and the signed min/maxes
/// are out: an operand in [2^31, 2^32) flips sign under i32. `umin`/
/// `umax` of sub-2^32 operands are exact.
fn dem64_op(func: &Function, inst: Inst) -> bool {
    if func.dfg.inst_results(inst).len() != 1
        || func.dfg.value_type(func.dfg.first_result(inst)) != types::I64
    {
        return false;
    }
    let lt32 = |a: Value| {
        let a = func.dfg.resolve_aliases(a);
        iconst(func, a).is_some_and(|k| (k as u64) < 32) || vmax(func, a) < 32
    };
    let hi0 = |a: Value| vmax(func, a) <= u32::MAX as u64;
    match func.dfg.insts[inst] {
        InstructionData::Unary { opcode, arg } => match opcode {
            Opcode::Uextend | Opcode::Sextend | Opcode::Bmask => {
                let at = func.dfg.value_type(func.dfg.resolve_aliases(arg));
                at.is_int() && !at.is_vector() && at.bits() <= 32
            }
            Opcode::Ireduce => {
                func.dfg.value_type(func.dfg.resolve_aliases(arg)) == types::I128
            }
            Opcode::Bnot | Opcode::Ineg => true,
            _ => false,
        },
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            ..
        } => true,
        InstructionData::Binary { opcode, args } => match opcode {
            Opcode::Band
            | Opcode::Bor
            | Opcode::Bxor
            | Opcode::Iadd
            | Opcode::Isub
            | Opcode::Imul
            | Opcode::Iconcat => true,
            Opcode::Ishl => lt32(args[1]),
            Opcode::Ushr => lt32(args[1]) && hi0(args[0]),
            Opcode::Umin | Opcode::Umax => hi0(args[0]) && hi0(args[1]),
            _ => false,
        },
        InstructionData::Ternary { opcode, .. } => matches!(
            opcode,
            Opcode::Select | Opcode::SelectSpectreGuard | Opcode::Bitselect
        ),
        InstructionData::Load { opcode, .. } => matches!(
            opcode,
            Opcode::Load
                | Opcode::Uload8
                | Opcode::Uload16
                | Opcode::Uload32
                | Opcode::Sload8
                | Opcode::Sload16
                | Opcode::Sload32
        ),
        // `LoadNoOffset` is a shared format: `bitcast` and
        // `atomic_load` live here too. `bitcast`'s operand is not a
        // memory address, and an `atomic_load` twin emitted as a
        // plain `load.i32` would drop atomicity — neither demotes.
        InstructionData::LoadNoOffset { .. } => false,
        _ => false,
    }
}

/// `icmp.i64 cc a, b` narrows to `icmp.i32` when each operand fits the
/// compare's bound — u32 for `eq`/`ne`/unsigned tests, i32 for signed
/// (a possibly-negative operand fails `vmax`, so signed operands here
/// are provably non-negative and the i32 compare is exact).
fn dem64_cmp(func: &Function, cond: IntCC, args: [Value; 2]) -> bool {
    let signed = matches!(
        cond,
        IntCC::SignedLessThan
            | IntCC::SignedLessThanOrEqual
            | IntCC::SignedGreaterThan
            | IntCC::SignedGreaterThanOrEqual
    );
    let bound = if signed {
        i32::MAX as u64
    } else {
        u32::MAX as u64
    };
    args.iter().all(|&a| {
        let a = func.dfg.resolve_aliases(a);
        match iconst(func, a) {
            Some(k) if signed => k as i32 as i64 == k,
            Some(k) => k as u64 <= u32::MAX as u64,
            None => vmax(func, a) <= bound,
        }
    })
}

/// `v`'s i32 low word at the cursor: the demoted twin when `v` is in
/// the web, else a free extraction through the def's own wrapper
/// (`uextend`/`sextend` → the arg, `iconcat` → the low half, `iconst`
/// → the truncated const), else a plain `ireduce.i32`.
fn dem64_m32(pos: &mut FuncCursor, v32: &FxHashMap<Value, Value>, v: Value) -> Value {
    let f = &*pos.func;
    let v = f.dfg.resolve_aliases(v);
    if let Some(&x) = v32.get(&v) {
        return x;
    }
    let vt = f.dfg.value_type(v);
    if vt == types::I32 {
        return v;
    }
    if vt.is_int() && !vt.is_vector() && vt.bits() < 32 {
        return pos.ins().uextend(types::I32, v);
    }
    if let Some(d) = f.dfg.value_def(v).inst() {
        match f.dfg.insts[d] {
            InstructionData::Unary {
                opcode: op @ (Opcode::Uextend | Opcode::Sextend),
                arg,
            } => {
                let a = f.dfg.resolve_aliases(arg);
                let at = f.dfg.value_type(a);
                if at == types::I32 {
                    return a;
                }
                if at.is_int() && !at.is_vector() && at.bits() < 32 {
                    return match op {
                        Opcode::Uextend => ext_load(pos.func, false, types::I32, a)
                            .unwrap_or_else(|| pos.ins().uextend(types::I32, a)),
                        _ => ext_load(pos.func, true, types::I32, a)
                            .unwrap_or_else(|| pos.ins().sextend(types::I32, a)),
                    };
                }
            }
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } => {
                let a = f.dfg.resolve_aliases(arg);
                return pos.ins().ireduce(types::I32, a);
            }
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => {
                return pos.ins().iconst(types::I32, imm.bits() as i32 as i64);
            }
            InstructionData::Binary {
                opcode: Opcode::Iconcat,
                args,
            } => {
                return f.dfg.resolve_aliases(args[0]);
            }
            _ => {}
        }
    }
    pos.ins().ireduce(types::I32, v)
}

/// Emit the i32 twin of demoted def `d` immediately before it (same
/// dominance as `d`'s result) and record `v32[result]`. Dem operands
/// arrive through `dem64_m32`, which the `unready` worklist has
/// already emitted; anything else degrades to `ireduce.i32` of the
/// surviving i64 def — always a valid low-word read.
fn dem64_emit(func: &mut Function, v32: &mut FxHashMap<Value, Value>, v: Value) {
    let Some(d) = func.dfg.value_def(v).inst() else {
        return;
    };
    let data = func.dfg.insts[d];
    let mut pos = FuncCursor::new(func).at_inst(d);
    let val = match data {
        InstructionData::Unary { opcode, arg } => {
            let a = pos.func.dfg.resolve_aliases(arg);
            match opcode {
                // `uextend.i64`/`sextend.i64` of an i32 arg is the arg
                // itself in the low word — no inst at all.
                Opcode::Uextend | Opcode::Sextend
                    if pos.func.dfg.value_type(a) == types::I32 =>
                {
                    a
                }
                Opcode::Uextend => ext_load(pos.func, false, types::I32, a)
                    .unwrap_or_else(|| pos.ins().uextend(types::I32, a)),
                Opcode::Sextend => ext_load(pos.func, true, types::I32, a)
                    .unwrap_or_else(|| pos.ins().sextend(types::I32, a)),
                Opcode::Bmask => pos.ins().bmask(types::I32, a),
                Opcode::Ireduce => pos.ins().ireduce(types::I32, a),
                Opcode::Bnot => {
                    let m = dem64_m32(&mut pos, v32, a);
                    pos.ins().bnot(m)
                }
                Opcode::Ineg => {
                    let m = dem64_m32(&mut pos, v32, a);
                    pos.ins().ineg(m)
                }
                _ => return,
            }
        }
        InstructionData::UnaryImm { imm, .. } => {
            pos.ins().iconst(types::I32, imm.bits() as i32 as i64)
        }
        InstructionData::Binary { opcode, args } => {
            if opcode == Opcode::Iconcat {
                // `iconcat(lo, hi)` packs i32 halves — the low word
                // is `lo` verbatim.
                pos.func.dfg.resolve_aliases(args[0])
            } else if matches!(opcode, Opcode::Ishl | Opcode::Ushr) {
                let a = dem64_m32(&mut pos, v32, args[0]);
                // Shift counts in CLIF may already be narrow (i8/i16/i32);
                // keep them as-is rather than emitting an invalid ireduce.i32.
                let raw_b = pos.func.dfg.resolve_aliases(args[1]);
                let b = if pos.func.dfg.value_type(raw_b).bits() <= 32 {
                    raw_b
                } else {
                    dem64_m32(&mut pos, v32, raw_b)
                };
                match opcode {
                    Opcode::Ishl => pos.ins().ishl(a, b),
                    _ => pos.ins().ushr(a, b),
                }
            } else {
                let a = dem64_m32(&mut pos, v32, args[0]);
                let b = dem64_m32(&mut pos, v32, args[1]);
                match opcode {
                    Opcode::Band => pos.ins().band(a, b),
                    Opcode::Bor => pos.ins().bor(a, b),
                    Opcode::Bxor => pos.ins().bxor(a, b),
                    Opcode::Iadd => pos.ins().iadd(a, b),
                    Opcode::Isub => pos.ins().isub(a, b),
                    Opcode::Imul => pos.ins().imul(a, b),
                    Opcode::Umin => pos.ins().umin(a, b),
                    Opcode::Umax => pos.ins().umax(a, b),
                    _ => return,
                }
            }
        }
        InstructionData::Ternary { opcode, args } => {
            if opcode == Opcode::Bitselect {
                let c = dem64_m32(&mut pos, v32, args[0]);
                let a = dem64_m32(&mut pos, v32, args[1]);
                let b = dem64_m32(&mut pos, v32, args[2]);
                pos.ins().bitselect(c, a, b)
            } else {
                // A demoted cond is sub-2^32 (`Dem64Use::Cond`), so its
                // twin tests the same truth; otherwise keep the i64 cond.
                let c = pos.func.dfg.resolve_aliases(args[0]);
                let c = v32.get(&c).copied().unwrap_or(c);
                let t = dem64_m32(&mut pos, v32, args[1]);
                let f = dem64_m32(&mut pos, v32, args[2]);
                if opcode == Opcode::Select {
                    pos.ins().select(c, t, f)
                } else {
                    pos.ins().select_spectre_guard(c, t, f)
                }
            }
        }
        InstructionData::Load {
            opcode,
            flags,
            arg,
            offset,
        } => {
            // The address operand stays i64 — it is a pointer, not a
            // low-word value (its own use is `Hard` and never demoted).
            let flags = pos.func.dfg.mem_flags[flags].clone();
            match opcode {
                Opcode::Uload8 => pos.ins().uload8(types::I32, flags, arg, offset),
                Opcode::Uload16 => pos.ins().uload16(types::I32, flags, arg, offset),
                Opcode::Sload8 => pos.ins().sload8(types::I32, flags, arg, offset),
                Opcode::Sload16 => pos.ins().sload16(types::I32, flags, arg, offset),
                // `uload32`/`sload32`/`load` to i32 are plain loads.
                _ => pos.ins().load(types::I32, flags, arg, offset),
            }
        }
        // `LoadNoOffset` insts (`bitcast`, `atomic_load`) never
        // reach here — `dem64_op` admits none of them — and none of
        // them could emit a plain-load twin anyway.
        _ => return,
    };
    v32.insert(v, val);
}

/// Demote i64 value webs that only ever produce/consume the low 32
/// bits to i32.
///
/// rustc's `Option<u32>`/`char`/`usize` packing and `uloads`' i64
/// widening leave `uextend`/`uload8`/`band`/`icmp`/`brif` webs where
/// every consumer is a low-word read — on wasm each is a 64-bit op
/// plus an `i32.wrap_i64` per read where LLVM emits `i32.*`, and on
/// x64 each is a regalloc vreg that exists only to be truncated.
///
/// The web is a greatest fixpoint: seed every i64 def whose op has an
/// exact low-32 rewrite (`dem64_op`), then drop any value with a use
/// that escapes the web — edge/call/return/store args, high-half
/// reads (`ushr ≥32`, `isplit`, wider extends), shifts by ≥32, or
/// compares the bound check can't narrow. Survivors are re-emitted as
/// i32 at their def sites; `ireduce`/`icmp`/`brif` sinks are rewritten
/// to match, and non-dem i64 operands reach the i32 ops through a
/// wrapper look-through or a fresh `ireduce`.
///
/// A final sweep also narrows standalone `icmp.i64`s whose operands
/// are sub-2^32 extractable even when their producers stay i64 —
/// `icmp.i64 eq (uextend x), 0` becomes `icmp.i32 eq x, 0` with the
/// `uextend` left for its wider consumers.
/// `uextend.i64` of a narrowing chain — `ireduce`, `band` by a constant,
/// `uextend` — back to an i64 source collapses to one `band` with the
/// chain's combined mask: each step only keeps or clears low bits, so the
/// result is `src & M`. `dem64` leaves these behind when a demoted web
/// re-widens (hashbrown's control byte `(h >> 25) & 127`, byte-broadcast
/// by an i64 multiply: wrap + `i32.and` + extend → one `i64.and`).
/// `PLIRON_ZXCHAIN=0` off.
pub fn zext_chain(func: &mut Function) -> usize {
    let iconst = |func: &Function, v: Value| -> Option<u64> {
        let i = func.dfg.resolved_value_def(v).inst()?;
        match func.dfg.insts[i] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some(imm.bits() as u64),
            _ => None,
        }
    };
    let width = |t: Type| -> u64 {
        if t.bits() >= 64 { u64::MAX } else { (1u64 << t.bits()) - 1 }
    };
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let out = func.dfg.first_result(i);
            if func.dfg.value_type(out) != types::I64 {
                continue;
            }
            let mut v = func.dfg.resolve_aliases(arg);
            let mut m = width(func.dfg.value_type(v));
            let mut steps = 0;
            loop {
                let Some(d) = func.dfg.value_def(v).inst() else { break };
                match func.dfg.insts[d] {
                    InstructionData::Unary {
                        opcode: Opcode::Ireduce | Opcode::Uextend,
                        arg,
                    } => {
                        v = func.dfg.resolve_aliases(arg);
                        m &= width(func.dfg.value_type(v));
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Band,
                        args,
                    } => {
                        let (x, k) = match (iconst(func, args[0]), iconst(func, args[1])) {
                            (_, Some(k)) => (args[0], k),
                            (Some(k), None) => (args[1], k),
                            _ => break,
                        };
                        m &= k & width(func.dfg.value_type(v));
                        v = func.dfg.resolve_aliases(x);
                    }
                    _ => break,
                }
                steps += 1;
                if func.dfg.value_type(v) == types::I64 {
                    break;
                }
            }
            if func.dfg.value_type(v) != types::I64 || steps < 2 {
                continue;
            }
            let mut cur = FuncCursor::new(func).at_inst(i);
            let k = cur.ins().iconst(types::I64, m as i64);
            let r = cur.ins().band(v, k);
            func.dfg.clear_results(i);
            func.dfg.change_to_alias(out, r);
            func.layout.remove_inst(i);
            n += 1;
        }
    }
    n
}

pub fn dem64(func: &mut Function) -> usize {
    // Use index: inst args classified by position (a load's address is
    // a full-width use even though the load's *result* demotes), plus
    // edge/exception args, which are always `Hard`.
    let mut uses: FxHashMap<Value, Vec<Dem64Use>> = Default::default();
    let mut dem: FxHashSet<Value> = Default::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let web = dem64_op(func, i);
            let op = func.dfg.insts[i].opcode();
            if web {
                let res = func.dfg.first_result(i);
                dem.insert(res);
            }
            // A load's address operand reads the pointer's full width —
            // never a low-32 use, whatever the load opcode.
            let is_load = matches!(
                func.dfg.insts[i],
                InstructionData::Load { .. } | InstructionData::LoadNoOffset { .. }
            );
            let sel = matches!(op, Opcode::Select | Opcode::SelectSpectreGuard);
            for (ai, &a) in func.dfg.inst_args(i).iter().enumerate() {
                let a = func.dfg.resolve_aliases(a);
                if func.dfg.value_type(a) != types::I64 {
                    continue;
                }
                let k = match op {
                    Opcode::Ireduce => Dem64Use::Reduce,
                    // A select's condition is a truth test like `brif`'s,
                    // not a low-word data read (tokio `ScheduledIo::wake`:
                    // the demoted select kept reading the removed i64 cond).
                    Opcode::Brif => Dem64Use::Cond,
                    _ if sel && ai == 0 => Dem64Use::Cond,
                    Opcode::Icmp => Dem64Use::Cmp(i),
                    _ if web && !is_load => Dem64Use::Web(i),
                    _ => Dem64Use::Hard,
                };
                uses.entry(a).or_default().push(k);
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(x) = a {
                        let x = func.dfg.resolve_aliases(x);
                        uses.entry(x).or_default().push(Dem64Use::Hard);
                    }
                }
            }
            if let Some(et) = func.dfg.insts[i].exception_table() {
                for item in func.dfg.exception_tables[et].items() {
                    if let cranelift_codegen::ir::ExceptionTableItem::Context(x) = item {
                        let x = func.dfg.resolve_aliases(x);
                        uses.entry(x).or_default().push(Dem64Use::Hard);
                    }
                }
            }
        }
    }
    // Zero-use defs are dead code — leave them for the DCE steps
    // rather than churning a demoted twin nobody reads.
    dem.retain(|v| uses.contains_key(v));
    if dem.is_empty() {
        return 0;
    }
    // Greatest fixpoint: drop candidates with a non-sink use. `Web`
    // uses are safe exactly while the consumer stays demoted, so this
    // iterates to convergence (only ever shrinks).
    loop {
        let mut drop = Vec::new();
        for &v in &dem {
            let ok = uses.get(&v).is_none_or(|us| {
                us.iter().all(|&k| match k {
                    Dem64Use::Reduce => true,
                    Dem64Use::Cond => vmax(func, v) <= u32::MAX as u64,
                    Dem64Use::Cmp(u) => match func.dfg.insts[u] {
                        InstructionData::IntCompare { cond, args, .. } => {
                            dem64_cmp(func, cond, args)
                        }
                        _ => false,
                    },
                    Dem64Use::Web(u) => {
                        func.dfg.has_results(u) && dem.contains(&func.dfg.first_result(u))
                    }
                    Dem64Use::Hard => false,
                })
            });
            if !ok {
                drop.push(v);
            }
        }
        if drop.is_empty() {
            break;
        }
        for v in drop {
            dem.remove(&v);
        }
    }
    // Emit i32 twins dependency-first: a dem value's dem operands get
    // their twins before the consumer emits (`feed`/`unready` — the
    // web is a DAG since cycles would need a non-dem block param).
    let mut feed: FxHashMap<Value, Vec<Value>> = Default::default();
    let mut unready: FxHashMap<Value, u32> = Default::default();
    for &v in &dem {
        let Some(d) = func.dfg.value_def(v).inst() else {
            continue;
        };
        for &a in func.dfg.inst_args(d) {
            let a = func.dfg.resolve_aliases(a);
            if dem.contains(&a) {
                feed.entry(a).or_default().push(v);
                *unready.entry(v).or_default() += 1;
            }
        }
    }
    let mut ready: Vec<Value> = dem
        .iter()
        .copied()
        .filter(|v| !unready.contains_key(v))
        .collect();
    let mut v32: FxHashMap<Value, Value> = Default::default();
    while let Some(v) = ready.pop() {
        dem64_emit(func, &mut v32, v);
        if let Some(cs) = feed.get(&v) {
            for &c in cs {
                if let Some(u) = unready.get_mut(&c) {
                    *u -= 1;
                    if *u == 0 {
                        ready.push(c);
                    }
                }
            }
        }
    }
    // Sink sweep — every `ireduce`/`icmp`/`brif` over an i64 operand,
    // the web's own uses and standalone wrapper look-throughs alike.
    // Runs before the old defs come out so `dem64_m32` sees the whole
    // web; dedup is free since each sink rewrites itself once.
    let mut n = v32.len();
    let mut dead: Vec<(Inst, Value, Value)> = Vec::new();
    let mut sinks: Vec<Inst> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg,
                } if func.dfg.value_type(func.dfg.resolve_aliases(arg)) == types::I64 => {
                    sinks.push(i)
                }
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } if func.dfg.value_type(args[0]) == types::I64
                    && dem64_cmp(func, cond, args) =>
                {
                    sinks.push(i)
                }
                InstructionData::Brif { arg, .. }
                    if func.dfg.value_type(func.dfg.resolve_aliases(arg)) == types::I64 =>
                {
                    sinks.push(i)
                }
                // A select left i64 whose cond demoted (a `Cond` use).
                InstructionData::Ternary {
                    opcode: Opcode::Select | Opcode::SelectSpectreGuard,
                    args,
                } if v32.contains_key(&func.dfg.resolve_aliases(args[0])) => sinks.push(i),
                _ => {}
            }
        }
    }
    for u in sinks {
        match func.dfg.insts[u] {
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                ..
            } => {
                n += dem64_reduce_sink(func, &v32, u, &mut dead);
            }
            InstructionData::IntCompare { args, .. } => {
                let mut pos = FuncCursor::new(func).at_inst(u);
                let a = dem64_m32(&mut pos, &v32, args[0]);
                let b = dem64_m32(&mut pos, &v32, args[1]);
                if let InstructionData::IntCompare { args: a2, .. } =
                    &mut pos.func.dfg.insts[u]
                {
                    *a2 = [a, b];
                    n += 1;
                }
            }
            InstructionData::Ternary { args, .. } => {
                let m = v32[&func.dfg.resolve_aliases(args[0])];
                if let InstructionData::Ternary { args: a2, .. } = &mut func.dfg.insts[u] {
                    a2[0] = m;
                    n += 1;
                }
            }
            InstructionData::Brif { arg, .. } => {
                let mut pos = FuncCursor::new(func).at_inst(u);
                if let Some(m) = dem64_cond_arg(&mut pos, &v32, arg)
                    && let InstructionData::Brif { arg: a, .. } =
                        &mut pos.func.dfg.insts[u]
                {
                    *a = m;
                    n += 1;
                }
            }
            _ => {}
        }
    }
    for (i, res, m) in dead {
        func.dfg.clear_results(i);
        func.layout.remove_inst(i);
        func.dfg.change_to_alias(res, m);
    }
    // Remove the old i64 defs — every use was a rewritten sink or a
    // demoted (and itself removed) web member. Unemitted leftovers
    // (a `feed` cycle is impossible, but stay conservative) keep
    // their i64 defs so `mat32` fallbacks stay valid.
    for &v in &dem {
        if !v32.contains_key(&v) {
            continue;
        }
        if let Some(d) = func.dfg.value_def(v).inst() {
            func.dfg.clear_results(d);
            func.layout.remove_inst(d);
        }
    }
    n
}

/// `ireduce.T (i64 v)` narrowed through `v`'s def: extend/reduce
/// chains collapse to the source width, `iconcat` peels the low
/// half, consts truncate, and demoted web values read their i32
/// twin. `T == i32` aliases the result outright; `T < i32` keeps a
/// narrower `ireduce` or re-extends the source.
fn dem64_reduce_sink(
    func: &mut Function,
    v32: &FxHashMap<Value, Value>,
    u: Inst,
    dead: &mut Vec<(Inst, Value, Value)>,
) -> usize {
    let InstructionData::Unary {
        opcode: Opcode::Ireduce,
        arg,
    } = func.dfg.insts[u]
    else {
        return 0;
    };
    let rt = func.dfg.value_type(func.dfg.first_result(u));
    let res = func.dfg.first_result(u);
    let v = func.dfg.resolve_aliases(arg);
    let Some(d) = func.dfg.value_def(v).inst() else {
        return 0;
    };
    enum Fold {
        /// Result is `m` — the ireduce inst dies.
        Alias(Value),
        /// `ireduce.T m` — same shape, narrower source.
        Arg(Value),
        /// Re-extend the extend's source to `T` (same op).
        Extend(Opcode, Value),
        /// `iconst.T` of the low bits.
        K(i64),
    }
    let fold = if let Some(&m) = v32.get(&v) {
        // Demoted web value: the i32 twin is the exact low word.
        if rt == types::I32 {
            Fold::Alias(m)
        } else {
            Fold::Arg(m)
        }
    } else {
        match func.dfg.insts[d] {
            // `ireduce.T (ext.W a)` reads `a` directly: alias at the
            // same width, a narrower `ireduce` above it, or the same
            // extend replayed to `T` below it.
            InstructionData::Unary {
                opcode: op @ (Opcode::Uextend | Opcode::Sextend),
                arg: a,
            } => {
                let a = func.dfg.resolve_aliases(a);
                let at = func.dfg.value_type(a);
                if !at.is_int() || at.is_vector() || at.bits() > 32 {
                    return 0;
                }
                if at == rt {
                    Fold::Alias(a)
                } else if at.bits() > rt.bits() {
                    Fold::Arg(a)
                } else {
                    Fold::Extend(op, a)
                }
            }
            // `ireduce.T (ireduce.i64 x128)` — straight to `x128`.
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg: a,
            } => Fold::Arg(func.dfg.resolve_aliases(a)),
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Fold::K(imm.bits()),
            InstructionData::Binary {
                opcode: Opcode::Iconcat,
                args,
            } => {
                let lo = func.dfg.resolve_aliases(args[0]);
                if rt == types::I32 {
                    Fold::Alias(lo)
                } else {
                    Fold::Arg(lo)
                }
            }
            _ => return 0,
        }
    };
    match fold {
        Fold::Alias(m) => dead.push((u, res, m)),
        Fold::Arg(m) => {
            func.replace(u).ireduce(rt, m);
        }
        Fold::Extend(op, a) => {
            if op == Opcode::Uextend {
                func.replace(u).uextend(rt, a);
            } else {
                func.replace(u).sextend(rt, a);
            }
        }
        Fold::K(k) => {
            let mask = if rt.bits() >= 64 {
                u64::MAX
            } else {
                (1u64 << rt.bits()) - 1
            };
            let k = sext(k as u64 & mask, rt.bits().min(64));
            func.replace(u).iconst(rt, k);
        }
    }
    1
}

/// `brif`'s i64 arg as an equivalent narrow `!= 0` test: the demoted
/// i32 twin (the `Cond` gate proved `v < 2^32` before letting it
/// reach here), an `uextend`/`sextend`'s arg — `ext(x) != 0` is
/// `x != 0` at any width — or an `iconcat`'s `lo | hi` test.
fn dem64_cond_arg(
    pos: &mut FuncCursor,
    v32: &FxHashMap<Value, Value>,
    arg: Value,
) -> Option<Value> {
    let f = &*pos.func;
    let v = f.dfg.resolve_aliases(arg);
    if let Some(&m) = v32.get(&v) {
        return Some(m);
    }
    match f.dfg.insts[f.dfg.value_def(v).inst()?] {
        InstructionData::Unary {
            opcode: Opcode::Uextend | Opcode::Sextend,
            arg: a,
        } => Some(f.dfg.resolve_aliases(a)),
        // `iconcat(lo, hi) != 0` is `lo | hi` in i32.
        InstructionData::Binary {
            opcode: Opcode::Iconcat,
            args,
        } => {
            let (lo, hi) = (
                f.dfg.resolve_aliases(args[0]),
                f.dfg.resolve_aliases(args[1]),
            );
            Some(pos.ins().bor(lo, hi))
        }
        _ => None,
    }
}

/// The `(op, x, k)` of `v = op x, k` for constant `k` (either operand).
fn bin_k(func: &Function, v: Value, op: Opcode) -> Option<(Value, i64)> {
    let i = func.dfg.value_def(v).inst()?;
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return None;
    };
    if opcode != op {
        return None;
    }
    bin_k_data(func, args)
}

/// `(non_const, imm)` when the `iadd`/`isub`-shaped args hold a constant —
/// the constant's position doesn't matter to callers.
fn bin_k_data(func: &Function, args: [Value; 2]) -> Option<(Value, i64)> {
    let a = args.map(|a| func.dfg.resolve_aliases(a));
    iconst(func, a[1])
        .map(|k| (a[0], k))
        .or_else(|| iconst(func, a[0]).map(|k| (a[1], k)))
}

/// `v` decomposed as `x + a`: an `iadd`/`isub` with a constant gives the
/// base and signed addend; anything else is `x + 0`.
fn addend(func: &Function, v: Value) -> Option<(Value, i64)> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return Some((v, 0));
    };
    match opcode {
        Opcode::Iadd => bin_k_data(func, args),
        Opcode::Isub => {
            iconst(func, args[1]).map(|k| (func.dfg.resolve_aliases(args[0]), k.wrapping_neg()))
        }
        _ => Some((v, 0)),
    }
}

/// Node-visit budget for [`lin_flat`]'s tree walk.
const LIN_FLAT_VISITS: usize = 64;

/// `v`'s additive decomposition `Σ sᵢ·tᵢ + K` through `iadd`/`isub`/
/// `ineg`/`imul x,-1`/`iconst` — the `icmp eq/ne` linear fold moves the
/// negated half to the rhs. `(terms, koff, consumed)` — `consumed` counts
/// the op nodes folded away, so a bare operand reports 0 and callers can
/// tell a real rewrite from a no-op. `None` past 8 tree nodes (bounded
/// peel) — wider trees stay put — or past [`LIN_FLAT_VISITS`] visits: the
/// 8-node bound is on *pending* nodes, and unreachable code may be cyclic
/// (the verifier skips dominance there). A dead loop whose header param
/// was aliased to its back-edge arg — `v6 -> v15`, `v15 = iadd v6, 16` —
/// kept the stack at two while the walk ran forever (a 20-line `--test`
/// UI program hung rustc here).
pub(crate) fn lin_flat(
    func: &Function,
    v: Value,
    mut koff: i64,
) -> Option<(Vec<(Value, i64)>, i64, usize)> {
    let mut terms: Vec<(Value, i64)> = Vec::new();
    let mut consumed = 0usize;
    let mut stack = vec![(func.dfg.resolve_aliases(v), 1i64)];
    let mut visits = 0usize;
    while let Some((x, s)) = stack.pop() {
        visits += 1;
        if visits > LIN_FLAT_VISITS {
            return None;
        }
        if let Some(k) = sconst(func, x) {
            koff = koff.wrapping_add(s.wrapping_mul(k));
        } else {
            let d = match func.dfg.value_def(x).inst() {
                Some(d) => d,
                None => {
                    terms.push((x, s));
                    continue;
                }
            };
            match func.dfg.insts[d] {
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } => {
                    consumed += 1;
                    stack.push((func.dfg.resolve_aliases(args[0]), s));
                    stack.push((func.dfg.resolve_aliases(args[1]), s));
                }
                InstructionData::Binary {
                    opcode: Opcode::Isub,
                    args,
                } => {
                    consumed += 1;
                    stack.push((func.dfg.resolve_aliases(args[0]), s));
                    stack.push((func.dfg.resolve_aliases(args[1]), -s));
                }
                InstructionData::Binary {
                    opcode: Opcode::Imul,
                    args,
                } if sconst(func, args[0]) == Some(-1)
                    || sconst(func, args[1]) == Some(-1) =>
                {
                    consumed += 1;
                    let y = if sconst(func, args[0]) == Some(-1) {
                        args[1]
                    } else {
                        args[0]
                    };
                    stack.push((func.dfg.resolve_aliases(y), -s));
                }
                InstructionData::Unary {
                    opcode: Opcode::Ineg,
                    arg,
                } => {
                    consumed += 1;
                    stack.push((func.dfg.resolve_aliases(arg), -s));
                }
                _ => terms.push((x, s)),
            }
        }
        if stack.len() + terms.len() > 8 {
            return None;
        }
    }
    Some((terms, koff, consumed))
}

/// Definition-local proof that an integer value cannot be zero. This is
/// intentionally shallow: it exists for arithmetic identities that need a
/// no-wrap fact, not as a second range analysis.
fn nonzero_def(func: &Function, v: Value, depth: u32) -> bool {
    if depth == 0 {
        return false;
    }
    let v = func.dfg.resolve_aliases(v);
    if iconst(func, v).is_some_and(|k| k != 0) {
        return true;
    }
    let Some(d) = func.dfg.value_def(v).inst() else {
        return false;
    };
    match func.dfg.insts[d] {
        InstructionData::Binary { opcode, args } => match opcode {
            // max_u(x, 1) and x | 1 are nonzero no matter what x is.
            Opcode::Umax | Opcode::Bor => {
                nonzero_def(func, args[0], depth - 1) || nonzero_def(func, args[1], depth - 1)
            }
            // min_u(x, y) is nonzero only when both inputs are. (band is
            // not here: nonzero operands can have disjoint bits.)
            Opcode::Umin => {
                nonzero_def(func, args[0], depth - 1) && nonzero_def(func, args[1], depth - 1)
            }
            _ => false,
        },
        InstructionData::Unary {
            opcode: Opcode::Uextend | Opcode::Sextend,
            arg,
        } => nonzero_def(func, arg, depth - 1),
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args: [c, x, y],
        } => {
            // The obvious proof: both arms nonzero. Also recognize the
            // clamp shape `select (x != 0), x, K` / `select (x >u 0), x, K`
            // with nonzero K: the variable arm is selected only under the
            // compare that proves it nonzero. This is what `max(x, 1)`
            // looks like before min/max canonicalization.
            if nonzero_def(func, x, depth - 1) && nonzero_def(func, y, depth - 1) {
                return true;
            }
            let implies_nonzero = |c: Value, x: Value| {
                let c = func.dfg.resolve_aliases(c);
                let x = func.dfg.resolve_aliases(x);
                let Some(ci) = func.dfg.value_def(c).inst() else {
                    return false;
                };
                let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } = func.dfg.insts[ci]
                else {
                    return false;
                };
                let (a, b) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                );
                let zero_a = iconst(func, a) == Some(0);
                let zero_b = iconst(func, b) == Some(0);
                (a == x
                    && zero_b
                    && matches!(
                        cond,
                        IntCC::NotEqual | IntCC::UnsignedGreaterThan | IntCC::SignedGreaterThan
                    ))
                    || (b == x
                        && zero_a
                        && matches!(
                            cond,
                            IntCC::NotEqual | IntCC::UnsignedLessThan | IntCC::SignedLessThan
                        ))
                    || (a == x
                        && iconst(func, b) == Some(1)
                        && matches!(
                            cond,
                            IntCC::UnsignedGreaterThanOrEqual | IntCC::SignedGreaterThanOrEqual
                        ))
            };
            let false_implies_nonzero = |c: Value, x: Value| {
                let c = func.dfg.resolve_aliases(c);
                let x = func.dfg.resolve_aliases(x);
                let Some(ci) = func.dfg.value_def(c).inst() else {
                    return false;
                };
                let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } = func.dfg.insts[ci]
                else {
                    return false;
                };
                let (a, b) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                );
                (a == x
                    && iconst(func, b) == Some(0)
                    && matches!(
                        cond,
                        IntCC::Equal
                            | IntCC::UnsignedLessThanOrEqual
                            | IntCC::SignedLessThanOrEqual
                    ))
                    || (a == x && iconst(func, b) == Some(1) && cond == IntCC::UnsignedLessThan)
                    || (b == x
                        && iconst(func, a) == Some(0)
                        && matches!(
                            cond,
                            IntCC::Equal
                                | IntCC::UnsignedGreaterThanOrEqual
                                | IntCC::SignedGreaterThanOrEqual
                        ))
                    || (b == x && iconst(func, a) == Some(1) && cond == IntCC::UnsignedGreaterThan)
            };
            (nonzero_def(func, y, depth - 1) && implies_nonzero(c, x))
                || (nonzero_def(func, x, depth - 1) && false_implies_nonzero(c, y))
        }
        _ => false,
    }
}

/// Cheap whole-function gate for the range-backed form of `icmpoff`:
/// an unsigned compare of a constant with a syntactic `x ± const`
/// (the exact ±1 check happens in the rewrite itself).
fn icmpoff_candidate(func: &Function, inst: Inst) -> bool {
    let InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args } = func.dfg.insts[inst] else {
        return false;
    };
    if !matches!(
        cond,
        IntCC::UnsignedLessThan
            | IntCC::UnsignedLessThanOrEqual
            | IntCC::UnsignedGreaterThan
            | IntCC::UnsignedGreaterThanOrEqual
    ) {
        return false;
    }
    let const_on_left = iconst(func, args[0]).is_some();
    let (x, k) = if const_on_left { (args[1], args[0]) } else { (args[0], args[1]) };
    if iconst(func, k).is_none() {
        return false;
    }
    let x = func.dfg.resolve_aliases(x);
    let Some(d) = func.dfg.value_def(x).inst() else { return false };
    matches!(
        func.dfg.insts[d],
        InstructionData::Binary { opcode: Opcode::Isub | Opcode::Iadd, .. }
    )
}

/// `icmp unsigned-cc (x - 1), K` → `icmp cc x, K + 1` when `x` is
/// provably nonzero. The subtraction cannot then wrap, so unsigned order
/// is preserved exactly. Besides removing the decrement, this shortens
/// the live range of values rustc materializes only for a boundary test
/// (miniz_oxide's probe loop carried `match_len - 1` solely for
/// `match_len - 1 >= MAX_MATCH_LEN`).
fn icmpoff(
    pos: &mut FuncCursor,
    inst: Inst,
    cc: IntCC,
    args: [Value; 2],
    ranges: Option<(
        &ControlFlowGraph,
        &DominatorTree,
        &mut crate::ranges::Ranges,
    )>,
) -> bool {
    if !matches!(
        cc,
        IntCC::UnsignedLessThan
            | IntCC::UnsignedLessThanOrEqual
            | IntCC::UnsignedGreaterThan
            | IntCC::UnsignedGreaterThanOrEqual
    ) {
        return false;
    }
    let (cc, xv, kv) = if iconst(pos.func, args[0]).is_some() {
        (cc.swap_args(), args[1], args[0])
    } else {
        (cc, args[0], args[1])
    };
    let Some(k) = iconst(pos.func, kv) else {
        return false;
    };
    let ty = pos.func.dfg.value_type(xv);
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return false;
    }
    let bits = ty.bits();
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let ku = (k as u64) & mask;
    // `K + 1` must stay representable; the wrapped constant is not the
    // same unbounded-integer bound.
    if ku == mask {
        return false;
    }
    let x = pos.func.dfg.resolve_aliases(xv);
    let Some(xi) = pos.func.dfg.value_def(x).inst() else {
        return false;
    };
    let base = match pos.func.dfg.insts[xi] {
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [a, b],
        } => (iconst(pos.func, b) == Some(1)).then(|| pos.func.dfg.resolve_aliases(a)),
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            let one_side = |v: Value, other: Value| {
                iconst(pos.func, v).and_then(|k| {
                    let sk = sext((k as u64) & mask, bits);
                    (sk == -1).then_some(pos.func.dfg.resolve_aliases(other))
                })
            };
            one_side(b, a).or_else(|| one_side(a, b))
        }
        _ => None,
    };
    let Some(base) = base else { return false };
    let nonzero = nonzero_def(pos.func, base, 8)
        || ranges.is_some_and(|(cfg, dt, rs)| {
            let _ = cfg;
            pos.func
                .layout
                .inst_block(inst)
                .is_some_and(|b| rs.nonzero_at(pos.func, dt, base, b))
        });
    if !nonzero {
        return false;
    }
    let nk = pos.ins().iconst(ty, (ku + 1) as i64);
    pos.func.replace(inst).icmp(cc, base, nk);
    true
}

/// `icmp {eq,ne} X, C` where `X` is an `iadd`/`isub`/`ineg`/`imul -1`
/// tree — `x + k != C` → `x != C - k`, `a - b != 0` → `a != b`, and the
/// `len - (-ptr) - d - 1 != 0` chains rustc's parse/decode loops build
/// become `a + K != b`: one compare, no negation plumbing.
fn icmpk(
    pos: &mut FuncCursor,
    inst: Inst,
    cc: IntCC,
    x: Value,
    c: i64,
    shared_isub: Option<&FxHashSet<Value>>,
) -> bool {
    if !matches!(cc, IntCC::Equal | IntCC::NotEqual) {
        return false;
    }
    let x = pos.func.dfg.resolve_aliases(x);
    let ty = pos.func.dfg.value_type(x);
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return false;
    }
    // `c` comes in as the raw `iconst` bits — sign-extend at `ty`.
    let c = sext(c as u64, ty.bits());
    // Opt-in `PLIRON_ICMPK_KEEP_SHARED=1`: keep `icmp eq/ne (isub a, b), c`
    // when `c != 0` and the `isub` has >= 2 uses (e.g. multi-arm slice length
    // dispatch `len == 2`, `len == 4`, `len == 3`), rather than turning one
    // shared `sub` into N unshared `lea [a - c]` instructions.
    if c != 0
        && let Some(shared) = shared_isub
        && shared.contains(&x)
        && pos
            .func
            .dfg
            .value_def(x)
            .inst()
            .is_some_and(|d| pos.func.dfg.insts[d].opcode() == Opcode::Isub)
    {
        return false;
    }
    let Some((terms, mut koff, consumed)) = lin_flat(pos.func, x, c.wrapping_neg()) else {
        return false;
    };
    if consumed == 0 {
        return false;
    }
    hit_trace(R_ICMPK, pos.func, inst);
    let bits = ty.bits().min(64);
    if bits < 64 {
        koff = ((koff as u64) & ((1u64 << bits) - 1)) as i64;
        koff = (koff << (64 - bits)) >> (64 - bits);
    }
    // Everything folded to a constant: `K == 0` decides the compare.
    if terms.is_empty() {
        let v = i64::from((koff == 0) == (cc == IntCC::Equal));
        pos.func.replace(inst).iconst(types::I8, v);
        hit(R_ICMPK);
        return true;
    }
    // `K - x == 0` → `x == K`; `x + K == 0` → `x == -K`.
    if terms.len() == 1 {
        let (t, s) = terms[0];
        let k = pos.ins().iconst(ty, if s > 0 { koff.wrapping_neg() } else { koff });
        pos.func.replace(inst).icmp(cc, t, k);
        hit(R_ICMPK);
        return true;
    }
    // Two-sided: positives stay on the left with the const, negatives
    // sum on the right — `a - b - 1 != 0` → `a - 1 != b`.
    let (mut pl, mut nl) = (Vec::new(), Vec::new());
    for (t, s) in terms {
        if s > 0 {
            pl.push(t);
        } else {
            nl.push(t);
        }
    }
    if pl.is_empty() || nl.is_empty() {
        return false;
    }
    let mut lhs = pl[0];
    for &t in &pl[1..] {
        lhs = pos.ins().iadd(lhs, t);
    }
    if koff != 0 {
        let k = pos.ins().iconst(ty, koff);
        lhs = pos.ins().iadd(lhs, k);
    }
    let mut rhs = nl[0];
    for &t in &nl[1..] {
        rhs = pos.ins().iadd(rhs, t);
    }
    pos.func.replace(inst).icmp(cc, lhs, rhs);
    hit(R_ICMPK);
    true
}

/// `icmp cc.T (ireduce x), y` widened back to `x`'s source type —
/// `icmp.i8` on `uload8`/`band`-bounded values pays a `&255` norm per
/// operand plus the `ireduce` itself at wasm emission, while `x`
/// already sits in an i32 local.
///
/// Unsigned ccs and `eq`/`ne` widen freely when `cover(x)` fits in `T`
/// (then `x == zext(ireduce x)`); signed ccs need `x`'s sign bit provably
/// clear (`cover(x) >> (T-1) == 0`). Both-`ireduce` compares fold when
/// both sources fit; a const operand widens `zext`/`sext` by the cc.
fn icmpred(pos: &mut FuncCursor, inst: Inst, cc: IntCC, args: [Value; 2]) -> bool {
    let ty = pos.func.dfg.value_type(args[0]);
    if !ty.is_int() || ty.is_vector() || ty.bits() >= 64 {
        return false;
    }
    let signed = matches!(
        cc,
        IntCC::SignedGreaterThan
            | IntCC::SignedGreaterThanOrEqual
            | IntCC::SignedLessThan
            | IntCC::SignedLessThanOrEqual
    );
    let nb = ty.bits();
    let fits = |f: &Function, x: Value| -> bool {
        let c = cover(f, x, 6);
        if signed {
            c >> (nb - 1) == 0
        } else {
            c >> nb == 0
        }
    };
    let mut wide: Vec<Option<Value>> = Vec::with_capacity(2);
    let mut wide_ty = None;
    for (i, a) in args.iter().enumerate() {
        let a = pos.func.dfg.resolve_aliases(*a);
        if let Some(d) = pos.func.dfg.value_def(a).inst()
            && let InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg: x,
            } = pos.func.dfg.insts[d]
        {
            let x = pos.func.dfg.resolve_aliases(x);
            let xt = pos.func.dfg.value_type(x);
            if xt.is_vector() || !xt.is_int() || xt.bits() <= nb {
                return false;
            }
            match wide_ty {
                None => wide_ty = Some(xt),
                Some(t) if t == xt => {}
                _ => return false,
            }
            if !fits(pos.func, x) {
                return false;
            }
            wide.push(Some(x));
            continue;
        }
        if let Some(k) = iconst(pos.func, a) {
            wide.push(None);
            let _ = (i, k);
            continue;
        }
        return false;
    }
    if wide.iter().all(|w| w.is_none()) {
        return false;
    }
    let wt = wide_ty.unwrap();
    let mut ops = [None; 2];
    for (i, a) in args.iter().enumerate() {
        if let Some(x) = wide[i] {
            ops[i] = Some(x);
        } else {
            let k = iconst(pos.func, *a).unwrap();
            let kk = if signed {
                sext(k as u64, nb)
            } else {
                (k as u64 & ((1u64 << nb) - 1)) as i64
            };
            ops[i] = Some(pos.ins().iconst(wt, kk));
        }
    }
    pos.func.replace(inst).icmp(cc, ops[0].unwrap(), ops[1].unwrap());
    true
}

/// `v` as `y + K` (`iadd`/`isub` with a constant, either side) or
/// `K - y`: the inner node's pieces for `addnorm`'s const reassoc.
enum LinK {
    /// `y + K`.
    YK(Value, i64),
    /// `K - y`.
    KY(i64, Value),
}

fn inner_lin(func: &Function, v: Value) -> Option<LinK> {
    let v = func.dfg.resolve_aliases(v);
    let d = func.dfg.value_def(v).inst()?;
    let InstructionData::Binary { opcode, args } = func.dfg.insts[d] else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
    match opcode {
        Opcode::Iadd => {
            if let Some(k) = sconst(func, b) {
                Some(LinK::YK(a, k))
            } else {
                sconst(func, a).map(|k| LinK::YK(b, k))
            }
        }
        Opcode::Isub => {
            if let Some(k) = sconst(func, b) {
                Some(LinK::YK(a, k.wrapping_neg()))
            } else {
                sconst(func, a).map(|k| LinK::KY(k, b))
            }
        }
        _ => None,
    }
}

/// `(x ± k1) ± k2` → `x ± (k1±k2)` — const chains on an `iadd`/`isub`
/// spine re-associate so the combined offset folds in once (the decode
/// `ptr+1+1`s, `x+8 == 0`-style leftovers), and `a ± (x·-1)` → `a ∓ x`
/// merges rustc's negate-by-multiply into the add.
fn addnorm(pos: &mut FuncCursor, inst: Inst) -> bool {
    let InstructionData::Binary { opcode, args } = pos.func.dfg.insts[inst] else {
        return false;
    };
    if !matches!(opcode, Opcode::Iadd | Opcode::Isub) {
        return false;
    }
    let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return false;
    }
    // `a + (x·-1)` → `a - x`; `a - (x·-1)` → `a + x`. For `isub` only
    // the rhs can be the product — `-x - a` is `-(x+a)`, a worse shape.
    let isub_rhs = opcode == Opcode::Isub;
    for i in usize::from(isub_rhs)..2 {
        let v = pos.func.dfg.resolve_aliases(args[i]);
        let Some(d) = pos.func.dfg.value_def(v).inst() else {
            continue;
        };
        let InstructionData::Binary {
            opcode: Opcode::Imul,
            args: ia,
        } = pos.func.dfg.insts[d]
        else {
            continue;
        };
        let (a0, a1) = (
            pos.func.dfg.resolve_aliases(ia[0]),
            pos.func.dfg.resolve_aliases(ia[1]),
        );
        let y = if sconst(pos.func, a1) == Some(-1) {
            a0
        } else if sconst(pos.func, a0) == Some(-1) {
            a1
        } else {
            continue;
        };
        let rest = args[1 - i];
        hit_trace(R_ADDNORM, pos.func, inst);
        match opcode {
            Opcode::Iadd => {
                pos.func.replace(inst).isub(rest, y);
            }
            _ => {
                pos.func.replace(inst).iadd(rest, y);
            }
        }
        hit(R_ADDNORM);
        return true;
    }
    // Const reassoc on the additive spine: `iadd (y+k1), k2` and
    // `isub (y+k1), k2` → `y + (k1±k2)`; `isub k2, (y+k1)` → `(k2-k1) - y`.
    enum Outer {
        /// `X + K2` — `iadd`, or `isub X, K2`'s lhs position.
        AddK,
        /// `X - K2`.
        SubK,
        /// `K2 - X`.
        KSub,
    }
    let mut forms: Vec<(Outer, usize, i64)> = Vec::with_capacity(2);
    if opcode == Opcode::Iadd {
        if let Some(k) = sconst(pos.func, args[1]) {
            forms.push((Outer::AddK, 0, k));
        }
        if let Some(k) = sconst(pos.func, args[0]) {
            forms.push((Outer::AddK, 1, k));
        }
    } else {
        if let Some(k) = sconst(pos.func, args[1]) {
            forms.push((Outer::SubK, 0, k));
        }
        if let Some(k) = sconst(pos.func, args[0]) {
            forms.push((Outer::KSub, 1, k));
        }
    }
    for (form, xi, k2) in forms {
        let Some(l) = inner_lin(pos.func, args[xi]) else {
            continue;
        };
        hit_trace(R_ADDNORM, pos.func, inst);
        match (l, form) {
            // `(y+k1) + k2` / `(y+k1) - k2` → `y + (k1±k2)`
            (LinK::YK(y, k1), Outer::AddK) => {
                let kk = pos.ins().iconst(ty, k1.wrapping_add(k2));
                pos.func.replace(inst).iadd(y, kk);
            }
            (LinK::YK(y, k1), Outer::SubK) => {
                let kk = pos.ins().iconst(ty, k1.wrapping_sub(k2));
                pos.func.replace(inst).iadd(y, kk);
            }
            // `(k1-y) + k2` / `(k1-y) - k2` → `(k1±k2) - y`
            (LinK::KY(k1, y), Outer::AddK) => {
                let kk = pos.ins().iconst(ty, k1.wrapping_add(k2));
                pos.func.replace(inst).isub(kk, y);
            }
            (LinK::KY(k1, y), Outer::SubK) => {
                let kk = pos.ins().iconst(ty, k1.wrapping_sub(k2));
                pos.func.replace(inst).isub(kk, y);
            }
            // `k2 - (y+k1)` → `(k2-k1) - y`
            (LinK::YK(y, k1), Outer::KSub) => {
                let kk = pos.ins().iconst(ty, k2.wrapping_sub(k1));
                pos.func.replace(inst).isub(kk, y);
            }
            // `k2 - (k1-y)` → `(k2-k1) + y`
            (LinK::KY(k1, y), Outer::KSub) => {
                let kk = pos.ins().iconst(ty, k2.wrapping_sub(k1));
                pos.func.replace(inst).iadd(y, kk);
            }
        }
        hit(R_ADDNORM);
        return true;
    }
    false
}

/// `icmp eq|ne` normalized to `(x + a) cc k`: `eq` is whether the
/// equality holds when the compare is true (false for `ne`), `x`/`a`
/// come from the add-chain operand — a bare operand is `x + 0` — and `k`
/// is whatever the other operand is.
fn icmp_chain(func: &Function, c: Value) -> Option<(bool, Value, i64, Value)> {
    let i = func.dfg.resolved_value_def(c).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args,
    } = func.dfg.insts[i]
    else {
        return None;
    };
    let eq = match cond {
        IntCC::Equal => true,
        IntCC::NotEqual => false,
        _ => return None,
    };
    // Prefer a side whose addend is non-zero so two compares share the
    // `(x, k)` normal form; fall back to `args[0] + 0`.
    let pick = |a: Value, b: Value| {
        addend(func, a)
            .filter(|&(_, a)| a != 0)
            .map(|(x, a)| (x, a, b))
    };
    pick(args[0], args[1])
        .or_else(|| pick(args[1], args[0]))
        .or_else(|| addend(func, args[0]).map(|(x, a)| (x, a, args[1])))
        .map(|(x, a, k)| (eq, x, a, k))
}

/// `v` as a constant: a plain `iconst`, or `x ± k` over a constant base
/// — select arms arrive as `iadd 0, 1` before `lcse`/`sameargs` fold
/// them to `iconst`.
fn keval(func: &Function, v: Value) -> Option<i64> {
    iconst(func, v)
        .or_else(|| addend(func, v).and_then(|(x, a)| iconst(func, x).map(|k| k.wrapping_add(a))))
}

/// Depth-bounded constant evaluator: through `uextend`/`sext`/`ireduce`
/// and the arithmetic/bitwise binops — enough for field-merge chains
/// whose `ishl`/`band`/`bor` operands never reached an `iconst`
/// (`ishl (uextend 1), 8` building a packed-enum tag byte).
fn ceval(func: &Function, v: Value, d: u32) -> Option<u128> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    let w = func.dfg.value_type(func.dfg.first_result(i)).bits();
    let m = u128::MAX >> (128 - w.min(128));
    let arg_w = |a: Value| {
        let a = func.dfg.resolve_aliases(a);
        func.dfg.value_type(a).bits()
    };
    // Every result is masked to its own width: an `ireduce` keeps only
    // the low bits and a `sextend` fills only up to its type, so bits
    // above it never reach a later `sshr`/`ushr` (fuzz seed 24242:
    // `sshr (ireduce.i32 0x2e65_5ce0_781c), 28` read as 0x2e655).
    let r = match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => imm.bits() as u64 as u128,
        InstructionData::Unary {
            opcode: Opcode::Uextend | Opcode::Ireduce,
            arg,
        } if d > 0 => {
            let sw = arg_w(arg);
            ceval(func, arg, d - 1)? & (u128::MAX >> (128 - sw.min(128)))
        }
        InstructionData::Unary {
            opcode: Opcode::Sextend,
            arg,
        } if d > 0 => {
            let sw = arg_w(arg);
            let sm = u128::MAX >> (128 - sw.min(128));
            let b = ceval(func, arg, d - 1)? & sm;
            if sw < 128 && b >> (sw - 1) & 1 == 1 {
                b | !sm
            } else {
                b
            }
        }
        InstructionData::Binary { opcode, args } if d > 0 => {
            let a = ceval(func, args[0], d - 1)?;
            let b = ceval(func, args[1], d - 1)?;
            let r = match opcode {
                Opcode::Iadd => a.wrapping_add(b),
                Opcode::Isub => a.wrapping_sub(b),
                Opcode::Imul => a.wrapping_mul(b),
                Opcode::Umulhi if w <= 64 => (a * b) >> w,
                Opcode::Smulhi if w <= 64 => {
                    let ext = |x: u128| -> i128 {
                        let sh = 128 - w;
                        ((x << sh) as i128) >> sh
                    };
                    ((ext(a) * ext(b)) >> w) as u128
                }
                Opcode::Band => a & b,
                Opcode::Bor => a | b,
                Opcode::Bxor => a ^ b,
                Opcode::Ishl if b < w as u128 => a.wrapping_shl(b as u32),
                Opcode::Ushr if b < w as u128 => a >> b,
                Opcode::Sshr if b < w as u128 => {
                    let sa = if w < 128 && a >> (w - 1) & 1 == 1 {
                        a | !m
                    } else {
                        a
                    };
                    (sa as i128 >> b) as u128
                }
                _ => return None,
            };
            r
        }
        _ => return None,
    };
    Some(r & m)
}

/// Given `x + a2 == k2` for certain, is `x + a1 == k1` decided?
/// `⟺ a1 - a2 ≡ k1 - k2 (mod 2^bits)` — known when `k1`/`k2` are the
/// same value or both constants.
fn eq_decided(func: &Function, bits: u32, a1: i64, k1: Value, a2: i64, k2: Value) -> Option<bool> {
    let mask = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    if func.dfg.resolve_aliases(k1) == func.dfg.resolve_aliases(k2) {
        return Some(a1.wrapping_sub(a2) as u64 & mask == 0);
    }
    match (iconst(func, k1), iconst(func, k2)) {
        (Some(k1), Some(k2)) => Some(
            (k1 as u64).wrapping_sub(k2 as u64) & mask
                == (a1 as u64).wrapping_sub(a2 as u64) & mask,
        ),
        _ => None,
    }
}

/// `v` as `uextend b` where `b` is an i8 provably in {0,1} — returns `b`,
/// usable as a `select` condition.
fn uext01(func: &Function, v: Value) -> Option<Value> {
    let d = func.dfg.resolved_value_def(v).inst()?;
    if let InstructionData::Unary {
        opcode: Opcode::Uextend,
        arg,
    } = func.dfg.insts[d]
        && func.dfg.value_type(arg) == types::I8
        && is01(func, arg, 4)
    {
        return Some(arg);
    }
    None
}

/// `v` is a scalar `icmp` boolean with an unsigned condition — on x64
/// these fuse into the `cmp`'s CF for `adc`/`sbb` consumers.
fn ucmp_bool(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let Some(i) = func.dfg.value_def(v).inst() else {
        return false;
    };
    matches!(
        func.dfg.insts[i],
        InstructionData::IntCompare { cond, .. }
            if matches!(
                cond,
                IntCC::UnsignedLessThan
                    | IntCC::UnsignedGreaterThan
                    | IntCC::UnsignedLessThanOrEqual
                    | IntCC::UnsignedGreaterThanOrEqual
            )
    )
}

/// Whether `v` is always 0 or 1.
fn is01(func: &Function, v: Value, depth: u32) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if iconst(func, v).is_some_and(|k| matches!(k, 0 | 1)) {
        return true;
    }
    if let Some(i) = func.dfg.value_def(v).inst() {
        match func.dfg.insts[i] {
            _ if matches!(func.dfg.insts[i].opcode(), Opcode::Icmp | Opcode::Fcmp) => {
                return true;
            }
            InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::Ireduce,
                arg,
            } if depth > 0 => return is01(func, arg, depth - 1),
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } if depth > 0 => {
                return is01(func, args[1], depth - 1) && is01(func, args[2], depth - 1);
            }
            _ => {}
        }
    }
    bin_k(func, v, Opcode::Band).is_some_and(|(_, k)| k == 1)
        || (depth > 0
            && bin_k(func, v, Opcode::Bxor)
                .is_some_and(|(x, k)| k == 1 && is01(func, x, depth - 1)))
}

/// Bitmask of `v`'s possibly-set bits — `v & cover(v) == v` always.
/// Tight through `band`/`ushr`/`uextend`/narrow loads; the type's
/// all-ones otherwise.
fn cover(func: &Function, v: Value, depth: usize) -> u64 {
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    let all = if ty.bits() >= 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    // A mask of 64 bits says nothing about a wider value: an `i128`
    // shifted right by 64 or more would shift the mask by that much
    // (an overflow, or `>> 0` once wrapped, keeping the low word's bits for
    // what are the high word's).
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 || depth == 0 {
        return all;
    }
    let Some(d) = func.dfg.value_def(v).inst() else {
        return all;
    };
    match func.dfg.insts[d] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => imm.bits() as u64 & all,
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => cover(func, arg, depth - 1),
        // `ireduce` keeps the arg's low bits — the result-width mask
        // already bounds them.
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => cover(func, arg, depth - 1) & all,
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => cover(func, args[0], depth - 1) & cover(func, args[1], depth - 1),
        InstructionData::Binary {
            opcode: Opcode::Bor,
            args,
        } => (cover(func, args[0], depth - 1) | cover(func, args[1], depth - 1)) & all,
        InstructionData::Binary {
            opcode: Opcode::Ushr,
            args,
        } => match iconst(func, args[1]) {
            Some(s) => cover(func, args[0], depth - 1) >> (s as u64 % ty.bits() as u64),
            None => all,
        },
        // `select c, a, b`: result's bits ⊆ a|b.
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => (cover(func, args[1], depth - 1) | cover(func, args[2], depth - 1)) & all,
        InstructionData::Load { opcode, .. } => match opcode {
            Opcode::Uload8 => 0xff,
            Opcode::Uload16 => 0xffff,
            Opcode::Uload32 => 0xffff_ffff,
            _ => all,
        },
        _ => all,
    }
}

/// `v` as a constant lane: `iconst` or `splat (iconst)`, sign-extended.
fn lane_const(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        InstructionData::Unary {
            opcode: Opcode::Splat,
            arg,
        } => iconst(func, arg),
        _ => None,
    }
}

/// Same value, or same constant bit-pattern in `w` bits.
fn same_lane(func: &Function, a: Value, b: Value, w: u32) -> bool {
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    if a == b {
        return true;
    }
    let mask = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
    match (lane_const(func, a), lane_const(func, b)) {
        (Some(x), Some(y)) => (x as u64 & mask) == (y as u64 & mask),
        _ => false,
    }
}

/// `v` as `min_or_max(x, k)` → `(op, x, k)` with the constant second.
fn minmax_k(func: &Function, v: Value) -> Option<(Opcode, Value, i64)> {
    let i = func.dfg.resolved_value_def(v).inst()?;
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return None;
    };
    if !matches!(
        opcode,
        Opcode::Umin | Opcode::Umax | Opcode::Smin | Opcode::Smax
    ) {
        return None;
    }
    let (a, b) = (args[0], args[1]);
    if let Some(k) = lane_const(func, b) {
        Some((opcode, a, k))
    } else {
        lane_const(func, a).map(|k| (opcode, b, k))
    }
}

/// `select|bitselect (icmp cc x, y) t, f` folds to integer min/max — the
/// vendored egraph knows the one-level forms but not the nested clamp idiom
/// `x < lo ? lo : min(x, hi)` (needs a `lo <= hi` proof), and folding here
/// lets loopvec emit `umin`/`umax` directly instead of `icmp`+`bitselect`.
fn minmax(pos: &mut FuncCursor, inst: Inst) -> bool {
    let f = &*pos.func;
    let InstructionData::Ternary { opcode, args } = f.dfg.insts[inst] else {
        return false;
    };
    if !matches!(opcode, Opcode::Select | Opcode::Bitselect) {
        return false;
    }
    let ty = f.dfg.value_type(f.dfg.first_result(inst));
    if opcode == Opcode::Bitselect && !ty.is_vector() {
        return false;
    }
    let w = if ty.is_vector() {
        ty.lane_bits()
    } else {
        ty.bits()
    };
    if !ty.lane_type().is_int() || w > 64 {
        return false;
    }
    let [c, t, fv] = args;
    let Some(ci) = f.dfg.resolved_value_def(c).inst() else {
        return false;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: cc,
        args: [a, b],
    } = f.dfg.insts[ci]
    else {
        return false;
    };
    let mask = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
    let ku = |k: i64| k as u64 & mask;
    let ks = |k: i64| -> i64 { (((k as u64 & mask) << (64 - w)) as i64) >> (64 - w) };

    // select(icmp cc a b, t, f): try both arm orders — swapping arms and
    // complementing cc is the same function.
    for (tt, ff, cc) in [(t, fv, cc), (fv, t, cc.complement())] {
        // select(x < y ? x : y) = min etc.
        let direct = if same_lane(f, tt, a, w) && same_lane(f, ff, b, w) {
            Some(match cc {
                IntCC::UnsignedLessThan | IntCC::UnsignedLessThanOrEqual => Opcode::Umin,
                IntCC::UnsignedGreaterThan | IntCC::UnsignedGreaterThanOrEqual => Opcode::Umax,
                IntCC::SignedLessThan | IntCC::SignedLessThanOrEqual => Opcode::Smin,
                IntCC::SignedGreaterThan | IntCC::SignedGreaterThanOrEqual => Opcode::Smax,
                _ => continue,
            })
        } else {
            None
        };
        if let Some(op) = direct {
            let (a, b) = (a, b);
            let r = pos.func.replace(inst);
            match op {
                Opcode::Umin => r.umin(a, b),
                Opcode::Umax => r.umax(a, b),
                Opcode::Smin => r.smin(a, b),
                _ => r.smax(a, b),
            };
            return true;
        }
    }

    // Nested clamp: select(icmp cc x, K1) K1, minmax(x, K2).
    // Normalize so the icmp's constant is the rhs.
    let (mut x, mut k1v, mut cc) = (a, b, cc);
    if lane_const(f, x).is_some() && lane_const(f, k1v).is_none() {
        (x, k1v) = (k1v, x);
        cc = cc.swap_args();
    }
    let Some(k1) = lane_const(f, k1v) else {
        return false;
    };
    for (tt, ff, cc) in [(t, fv, cc), (fv, t, cc.complement())] {
        if lane_const(f, tt).map_or(true, |k| ku(k) != ku(k1)) {
            continue;
        }
        let Some((mop, mx, k2)) = minmax_k(f, ff) else {
            continue;
        };
        if f.dfg.resolve_aliases(mx) != f.dfg.resolve_aliases(x) {
            continue;
        }
        // `x < K1 ? K1 : min(x, K2)` = max(min(x,K2), K1) iff K1 <= K2, etc.
        // The inner min/max must share the icmp's signedness — a mixed
        // signedness changes the result for negative or high-bit lanes.
        let signed = matches!(
            cc,
            IntCC::SignedLessThan
                | IntCC::SignedLessThanOrEqual
                | IntCC::SignedGreaterThan
                | IntCC::SignedGreaterThanOrEqual
        );
        if signed != matches!(mop, Opcode::Smin | Opcode::Smax) {
            continue;
        }
        let less = match cc {
            IntCC::UnsignedLessThan
            | IntCC::UnsignedLessThanOrEqual
            | IntCC::SignedLessThan
            | IntCC::SignedLessThanOrEqual => true,
            IntCC::UnsignedGreaterThan
            | IntCC::UnsignedGreaterThanOrEqual
            | IntCC::SignedGreaterThan
            | IntCC::SignedGreaterThanOrEqual => false,
            _ => continue,
        };
        let (le12, ge12) = if signed {
            (ks(k1) <= ks(k2), ks(k1) >= ks(k2))
        } else {
            (ku(k1) <= ku(k2), ku(k1) >= ku(k2))
        };
        let (min_op, max_op) = if signed {
            (Opcode::Smin, Opcode::Smax)
        } else {
            (Opcode::Umin, Opcode::Umax)
        };
        let want_min = mop == min_op;
        // x<K ? K : min(x,K2) -> max(inner,K)   [K<=K2]
        // x>K ? K : min(x,K2) -> min(x,K)      [K<=K2]
        // x<K ? K : max(x,K2) -> max(x,K)      [K>=K2]
        // x>K ? K : max(x,K2) -> min(inner,K)  [K>=K2]
        let new = if less && want_min && le12 {
            Some((max_op, ff, tt))
        } else if !less && want_min && le12 {
            Some((min_op, x, tt))
        } else if less && !want_min && ge12 {
            Some((max_op, x, tt))
        } else if !less && !want_min && ge12 {
            Some((min_op, ff, tt))
        } else {
            None
        };
        let Some((op, a1, a2)) = new else { continue };
        let r = pos.func.replace(inst);
        match op {
            Opcode::Umin => r.umin(a1, a2),
            Opcode::Umax => r.umax(a1, a2),
            Opcode::Smin => r.smin(a1, a2),
            _ => r.smax(a1, a2),
        };
        return true;
    }
    false
}

/// Peel rustc's `!bool` spellings off a branch/select condition —
/// `bxor x, 1` and `band x, 1` over known 0/1 values, `ireduce`, the
/// `select c, 0, 1` (`!c`) / `select c, 1, 0` residues, and
/// `icmp eq/ne (0/1 x), 0/1` tests. Returns the stripped value and
/// whether the chain logically negates it. When `chain` is given it
/// receives each intermediate `(value, negated-vs-arg)` — an arg whose
/// select on an intermediate condition is decided edge-side.
fn un_not_chain(
    func: &Function,
    arg: Value,
    mut chain: Option<&mut Vec<(Value, bool)>>,
) -> (Value, bool) {
    static EQ01: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::pass_enabled("PLIRON_EQ01"));
    let eq01 = *EQ01;
    let (mut v, mut neg) = (func.dfg.resolve_aliases(arg), false);
    for _ in 0..8 {
        if let Some(c) = chain.as_deref_mut() {
            c.push((v, neg));
        }
        match (bin_k(func, v, Opcode::Band), bin_k(func, v, Opcode::Bxor)) {
            (Some((x, 1)), _) if is01(func, x, 4) => v = x,
            (_, Some((x, 1))) if is01(func, x, 4) => {
                v = x;
                neg = !neg;
            }
            _ => {
                // `ireduce` of a 0/1 value is free and `select c, 0, 1`
                // is `!c` while `select c, 1, 0` is `c != 0` — the
                // `Option`-select residue `brif (zext !c) & 1`.
                let Some(i) = func.dfg.value_def(v).inst() else {
                    break;
                };
                match func.dfg.insts[i] {
                    InstructionData::Unary {
                        opcode: Opcode::Ireduce,
                        arg: x,
                    } if is01(func, x, 4) => v = x,
                    InstructionData::Ternary {
                        opcode: Opcode::Select,
                        args,
                    } => {
                        let a = iconst(func, func.dfg.resolve_aliases(args[1]));
                        let b = iconst(func, func.dfg.resolve_aliases(args[2]));
                        match (a, b) {
                            (Some(0), Some(1)) => {
                                v = args[0];
                                neg = !neg;
                            }
                            (Some(1), Some(0)) => v = args[0],
                            _ => break,
                        }
                    }
                    // `icmp eq/ne x, k` on a 0/1 `x` is `x` or `!x` —
                    // `icmp eq (select c, 0, 1), 1` style residue.
                    InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond,
                        args,
                        ..
                    } if eq01
                        && matches!(cond, IntCC::Equal | IntCC::NotEqual) =>
                    {
                        let (x, k) = if let Some(k) =
                            iconst(func, func.dfg.resolve_aliases(args[1]))
                        {
                            (args[0], k)
                        } else if let Some(k) = iconst(func, func.dfg.resolve_aliases(args[0])) {
                            (args[1], k)
                        } else {
                            break;
                        };
                        if !matches!(k, 0 | 1) || !is01(func, x, 4) {
                            break;
                        }
                        v = x;
                        neg ^= (cond == IntCC::Equal) == (k == 0);
                    }
                    _ => break,
                }
            }
        }
    }
    (v, neg)
}

fn un_not(func: &Function, arg: Value) -> (Value, bool) {
    un_not_chain(func, arg, None)
}

/// `brif (bxor (band c, 1), 1), a, b` (rustc's `!bool` after `i1`
/// normalization) becomes `brif c, b, a`.
pub fn brif_not(func: &mut Function, inst: Inst) -> bool {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[inst] else {
        return false;
    };
    let (v, neg) = un_not(func, arg);
    if v == func.dfg.resolve_aliases(arg) {
        return false;
    }
    let blocks = if neg { [blocks[1], blocks[0]] } else { blocks };
    if let InstructionData::Brif {
        arg: a, blocks: bs, ..
    } = &mut func.dfg.insts[inst]
    {
        *a = v;
        *bs = blocks;
    }
    true
}

/// `brif c, T(targs), E(eargs)` where T and E each hold only a `return`
/// whose operands — substituted through each arm's block params with its
/// edge args — are pairwise identical: both edges compute the same
/// result, so the branch collapses to `jump`. Catches the emulated-EH
/// `eh_check` shape `brif flag, return, return` where an early-exit arm
/// and the normal path are the same `return`, freeing the TLS chain +
/// flag load feeding the condition. `PLIRON_COMMONRET`.
pub fn brif_commondest(func: &mut Function, inst: Inst) -> bool {
    let InstructionData::Brif { blocks, .. } = func.dfg.insts[inst] else {
        return false;
    };
    let mut rets: [Vec<Value>; 2] = [Vec::new(), Vec::new()];
    for k in 0..2 {
        let b = blocks[k].block(&func.dfg.value_lists);
        let mut args = Vec::new();
        for a in blocks[k].args(&func.dfg.value_lists) {
            let BlockArg::Value(v) = a else { return false };
            args.push(v);
        }
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        if insts.len() != 1 || func.dfg.insts[insts[0]].opcode() != Opcode::Return {
            return false;
        }
        let params = func.dfg.block_params(b);
        for &a in func.dfg.inst_args(insts[0]) {
            let a = func.dfg.resolve_aliases(a);
            let v = params
                .iter()
                .position(|&p| p == a)
                .map(|i| args[i])
                .unwrap_or(a);
            rets[k].push(func.dfg.resolve_aliases(v));
        }
    }
    if rets[0] != rets[1] {
        return false;
    }
    // Jump to the warmer arm.
    let (t, e) = (
        blocks[0].block(&func.dfg.value_lists),
        blocks[1].block(&func.dfg.value_lists),
    );
    let pick = if func.layout.is_cold(t) && !func.layout.is_cold(e) {
        1
    } else {
        0
    };
    let mut args = Vec::new();
    for a in blocks[pick].args(&func.dfg.value_lists) {
        let BlockArg::Value(v) = a else { return false };
        args.push(BlockArg::Value(v));
    }
    let b = if pick == 0 { t } else { e };
    let bc = BlockCall::new(b, args, &mut func.dfg.value_lists);
    func.dfg.insts[inst] = InstructionData::Jump {
        opcode: Opcode::Jump,
        destination: bc,
    };
    true
}

/// `brif c, T(.., select c', t, e, ..), E(..)` — an edge arg built on a
/// condition the `un_not` chain equates with the branch's own is decided
/// per edge: `c'` is known-true on the taken arm's edge, known-false on
/// the other. Peel `ireduce`/`uextend`/`sextend` wrappers around a
/// `select c', t, e` (and a bare chain value `c'` itself) and substitute
/// what each edge picks — enum discriminants rematerialized ahead of a
/// dispatch block fold to the edge's constant.
pub fn brif_argspec(func: &mut Function, inst: Inst) -> usize {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[inst] else {
        return 0;
    };
    let mut chain = Vec::with_capacity(8);
    un_not_chain(func, arg, Some(&mut chain));
    /// What `v` becomes on an edge where the chain intermediates take the
    /// values in `tset` — either a decided `iconst` (`K`), or the arm a
    /// decided `select` forwards re-wrapped in `v`'s extends (`W`).
    enum Pick {
        K(i64),
        W(Value, Vec<(Opcode, Type)>),
    }
    fn spec_of(func: &Function, tset: &FxHashMap<Value, bool>, v: Value) -> Option<Pick> {
        let mut ops = Vec::new();
        let mut v = func.dfg.resolve_aliases(v);
        for _ in 0..4 {
            if let Some(&t) = tset.get(&v) {
                // A chain intermediate used as an edge arg: the edge
                // decides it 0 outright (the falsy arm means `v == 0`),
                // or 1 when `v` is a canonical boolean — `brif` only
                // proves nonzero, and the raw `arg` or a peeled `select`
                // condition can be wider than 0/1 (e.g. a call result
                // threaded to a return).
                if !t || is01(func, v, 4) {
                    return Some(Pick::K(t as i64));
                }
                return None;
            }
            let i = func.dfg.value_def(v).inst()?;
            match func.dfg.insts[i] {
                InstructionData::Unary {
                    opcode: op @ (Opcode::Ireduce | Opcode::Uextend | Opcode::Sextend),
                    arg: x,
                } => {
                    ops.push((op, func.dfg.value_type(v)));
                    v = func.dfg.resolve_aliases(x);
                }
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } => {
                    let &t = tset.get(&func.dfg.resolve_aliases(args[0]))?;
                    return Some(Pick::W(args[2 - usize::from(t)], ops));
                }
                _ => return None,
            }
        }
        None
    }
    let mut n = 0;
    for (d, &bc) in blocks.iter().enumerate() {
        // truth[x]: value chain value `x` takes on this edge — on the
        // then-edge `arg` is nonzero and each intermediate applies its
        // recorded parity; the else-edge flips it.
        let tset: FxHashMap<Value, bool> =
            chain.iter().map(|&(x, neg)| (x, (d == 0) != neg)).collect();
        let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
        let mut repl = Vec::new();
        for (ai, a) in args.iter().enumerate() {
            let BlockArg::Value(a) = a else {
                continue;
            };
            let ty = func.dfg.value_type(*a);
            let Some(pick) = spec_of(func, &tset, *a) else {
                continue;
            };
            let mut cur = FuncCursor::new(func).at_inst(inst);
            let val = match pick {
                Pick::K(k) => cur.ins().iconst(ty, k),
                Pick::W(base, ops) => {
                    let mut v = cur.func.dfg.resolve_aliases(base);
                    // `ops` were peeled outside-in; replay them
                    // inside-out (innermost first). Const arms fold.
                    for &(op, oty) in ops.iter().rev() {
                        if let Some(k) = iconst(cur.func, v) {
                            let bits = match op {
                                Opcode::Ireduce if oty.bits() < 64 => {
                                    k & ((1i64 << oty.bits()) - 1)
                                }
                                Opcode::Sextend => {
                                    let w = cur.func.dfg.value_type(v).bits();
                                    (k << (64 - w)) >> (64 - w)
                                }
                                _ => k,
                            };
                            v = cur.ins().iconst(oty, bits);
                        } else {
                            v = match op {
                                Opcode::Ireduce => cur.ins().ireduce(oty, v),
                                Opcode::Uextend => cur.ins().uextend(oty, v),
                                _ => cur.ins().sextend(oty, v),
                            };
                        }
                    }
                    v
                }
            };
            repl.push((ai, val));
        }
        if repl.is_empty() {
            continue;
        }
        n += repl.len();
        let mut repl = repl.into_iter().peekable();
        let dfg = &mut func.dfg;
        let bc_mut = &mut dfg.insts[inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[d];
        let mut ai = 0;
        bc_mut.update_args(&mut dfg.value_lists, |a| {
            let a = match repl.peek() {
                Some(&(i, v)) if i == ai => {
                    repl.next();
                    BlockArg::Value(v)
                }
                _ => a,
            };
            ai += 1;
            a
        });
    }
    n
}

/// Sweep every `brif` applying `brif_not` (`PLIRON_BRIFNOT`) and
/// `brif_argspec` (`PLIRON_ARGSPEC`) — the late pipeline step's driver
/// after `merge_chains` remerged a dispatch block into its pred.
pub fn brif_fold(func: &mut Function) -> usize {
    let mut n = 0;
    let argspec = crate::pass_enabled("PLIRON_ARGSPEC");
    let brifnot = crate::pass_enabled("PLIRON_BRIFNOT");
    let commonret = crate::env_is("PLIRON_COMMONRET", "1");
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            if pos.func.dfg.insts[inst].opcode() != Opcode::Brif {
                continue;
            }
            if commonret && brif_commondest(pos.func, inst) {
                n += 1;
                continue;
            }
            if argspec {
                n += brif_argspec(pos.func, inst);
            }
            if brifnot && brif_not(pos.func, inst) {
                n += 1;
            }
        }
    }
    n
}
/// becomes `select (icmp cc a b) f, t`: the icmp's own flags then feed the
/// `csel`, instead of materializing the negation with `eor`+`tst` — the
/// shape LLVM emits for partition/insertion-sort inner loops.
/// `select c2, .., select(c1, t, e)`: the arm reached under `c2`'s
/// equality outcome carries the fact `x + a2 == k`, which decides a nested
/// compare `x + a1 == k` on the same `x`/`k` — `x+3==k` and `x-5==k` can't
/// co-hold, so `if x+3==k {a+=1} if x-5!=k {a+=2}` only ever applies `+2`.
/// Rewrites the outer arm to the nested select's dead arm.
fn sel_eqchain(func: &mut Function, inst: Inst, args: [Value; 3]) -> bool {
    let Some((eq2, x2, a2, k2)) = icmp_chain(func, args[0]) else {
        return false;
    };
    let arm_i = if eq2 { 1 } else { 2 };
    let inner = func.dfg.resolve_aliases(args[arm_i]);
    if let Some(si) = func.dfg.value_def(inner).inst()
        && let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: sa,
        } = func.dfg.insts[si]
        && let Some((eq1, x1, a1, k1)) = icmp_chain(func, sa[0])
        && func.dfg.resolve_aliases(x1) == x2
        && let Some(v) = eq_decided(func, func.dfg.value_type(k1).bits(), a1, k1, a2, k2)
    {
        let arm = sa[if v == eq1 { 1 } else { 2 }];
        if let InstructionData::Ternary { args, .. } = &mut func.dfg.insts[inst] {
            args[arm_i] = arm;
        }
        return true;
    }
    // `PLIRON_SELEQ_EXT`: the arm is the compare itself as a value,
    // `uextend (icmp ..)` or the bare `icmp`: the same fact decides it, and
    // the arm becomes its constant. eqbug's `if x+3==k {a+=1} if x-5!=k
    // {a+=2}` is `select (x-5 != k), (e + 2), e` with `e = zext(x+3 == k)`,
    // and `e` is 0 where `x-5 == k`; with the arm a constant `e` has one
    // use left and `e + 2` lowers as `cinc` (LLVM's `cinc; csel xzr`).
    if seleq_ext_on() {
        let ty = func.dfg.value_type(inner);
        let c1 = match func.dfg.value_def(inner).inst().map(|i| func.dfg.insts[i]) {
            Some(InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            }) => func.dfg.resolve_aliases(arg),
            Some(InstructionData::IntCompare { .. }) => inner,
            _ => return false,
        };
        if ty.is_int()
            && !ty.is_vector()
            && let Some((eq1, x1, a1, k1)) = icmp_chain(func, c1)
            && func.dfg.resolve_aliases(x1) == x2
            && let Some(v) = eq_decided(func, func.dfg.value_type(k1).bits(), a1, k1, a2, k2)
        {
            let kv = FuncCursor::new(func).at_inst(inst).ins().iconst(ty, (v == eq1) as i64);
            if let InstructionData::Ternary { args, .. } = &mut func.dfg.insts[inst] {
                args[arm_i] = kv;
            }
            return true;
        }
    }
    false
}

/// `PLIRON_SELEQ_EXT` (opt-in): `sel_eqchain` decides an arm that is a
/// compare as a value, and `selchain` turns `uextend(b) + K` into
/// `select b, K+1, K` (aarch64 `cinc`). Read once.
fn seleq_ext_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SELEQ_EXT", "1"));
    *ON
}

/// Late select folds, after `mergechain` joins the blocks that kept a
/// select's arms behind block params during `clifpeep` (jumpthread turns
/// eqbug's `if .. {a += k}` chains into selects across blocks):
/// `sel_eqchain`, then `select c, (x + a), (x + b)` → `x + select c, a, b`
/// (LLVM's foldSelectOpOp) — a select on a loop-carried `acc + a` chain
/// costs add+add+csel per trip where `acc + select` costs one add.
pub fn selchain(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while let Some(_) = pos.next_block() {
        while let Some(inst) = pos.next_inst() {
            if let InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } = pos.func.dfg.insts[inst]
                && sel_eqchain(pos.func, inst, args)
            {
                n += 1;
            }
        }
    }
    // Use counts after the eqchain rewrites: they free the `select c, 1, 0`
    // that `seladd` needs single-use.
    let mut uses = None;
    let mut pos = FuncCursor::new(func);
    while let Some(_) = pos.next_block() {
        while let Some(inst) = pos.next_inst() {
            match pos.func.dfg.insts[inst] {
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } => {
                    if let Some((x, ra, rb)) = sel_common_add(pos.func, args, &mut uses) {
                        let sv = pos.ins().select(args[0], ra, rb);
                        pos.func.replace(inst).iadd(x, sv);
                        n += 1;
                    }
                }
                // `iadd (select c, k1, k2), K` → `select c, k1+K, k2+K`
                // for a single-use select: adjacent arms lower to `csinc`.
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } => {
                    let u = uses.get_or_insert_with(|| use_counts(pos.func));
                    let hit = (0..2).find_map(|i| {
                        let k = keval(pos.func, args[i ^ 1])?;
                        let sv = pos.func.dfg.resolve_aliases(args[i]);
                        if u.get(&sv).copied().unwrap_or(0) != 1 {
                            return None;
                        }
                        let si = pos.func.dfg.value_def(sv).inst()?;
                        let InstructionData::Ternary {
                            opcode: Opcode::Select,
                            args: sa,
                        } = pos.func.dfg.insts[si]
                        else {
                            return None;
                        };
                        let (k1, k2) = (keval(pos.func, sa[1])?, keval(pos.func, sa[2])?);
                        Some((sa[0], k1.wrapping_add(k), k2.wrapping_add(k)))
                    });
                    // `PLIRON_SELEQ_EXT`: `iadd (uextend b), K`, `b` a
                    // 0/1 `i8` and the extension used only here, is
                    // `select b, K+1, K`: one `csinc` on aarch64 instead
                    // of `cset; add`.
                    let hit = hit.or_else(|| {
                        if !seleq_ext_on() {
                            return None;
                        }
                        (0..2).find_map(|i| {
                            let k = keval(pos.func, args[i ^ 1])?;
                            let ev = pos.func.dfg.resolve_aliases(args[i]);
                            if u.get(&ev).copied().unwrap_or(0) != 1 {
                                return None;
                            }
                            let b = uext01(pos.func, ev)?;
                            Some((b, k.wrapping_add(1), k))
                        })
                    });
                    if let Some((c, a, b)) = hit {
                        let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                        let ka = pos.ins().iconst(ty, a);
                        let kb = pos.ins().iconst(ty, b);
                        pos.func.replace(inst).select(c, ka, kb);
                        n += 1;
                    }
                }
                _ => {}
            }
        }
    }
    n
}

/// A block param `p` whose every incoming value is `imul x, K` (or `0`)
/// and whose one use is `iadd p, d` carries `x` instead, with `imul p, K`
/// recomputed right before the add. Same mul count, but the mul now sits
/// in the add's block where isel fuses `madd`: digit parsers' rotated
/// `acc = (acc + d) * 10` latch (core's `from_ascii_bytes_radix`) put the
/// loop-carried chain through add+mul (4 cycles on aarch64) where `madd`
/// takes 3 — parse_only's per-digit bound.
pub fn mulcarry(func: &mut Function) -> usize {
    let uses = use_counts(func);
    // Incoming edges per block: (branch inst, dest slot). Blocks reached by
    // anything but `jump`/`brif` (br_table, try_call) are left alone.
    let mut edges: FxHashMap<Block, Vec<(Inst, usize)>> = FxHashMap::default();
    let mut opaque: FxHashSet<Block> = FxHashSet::default();
    // The sole non-branch user of each value with one use.
    let mut user: FxHashMap<Value, Inst> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                user.insert(func.dfg.resolve_aliases(a), i);
            }
            let plain = matches!(func.dfg.insts[i].opcode(), Opcode::Jump | Opcode::Brif);
            for (di, bc) in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .enumerate()
            {
                let d = bc.block(&func.dfg.value_lists);
                if plain {
                    edges.entry(d).or_default().push((i, di));
                } else {
                    opaque.insert(d);
                }
            }
        }
    }
    let entry = func.layout.entry_block();
    let mut n = 0;
    for (b, es) in edges {
        if Some(b) == entry || opaque.contains(&b) {
            continue;
        }
        for pi in 0..func.dfg.block_params(b).len() {
            let p = func.dfg.block_params(b)[pi];
            let ty = func.dfg.value_type(p);
            if !ty.is_int() || ty.is_vector() || uses.get(&p).copied() != Some(1) {
                continue;
            }
            let Some(&ui) = user.get(&p) else { continue };
            if func.dfg.insts[ui].opcode() != Opcode::Iadd {
                continue;
            }
            // Each edge's arg as `x` with `arg = x * K` (`None` for 0).
            let mut k = None;
            let mut xs = Vec::with_capacity(es.len());
            let ok = es.iter().all(|&(t, di)| {
                let bc = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[di];
                let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(pi) else {
                    return false;
                };
                let a = func.dfg.resolve_aliases(a);
                if iconst(func, a) == Some(0) {
                    xs.push(None);
                    return true;
                }
                let Some(di2) = func.dfg.value_def(a).inst() else {
                    return false;
                };
                let InstructionData::Binary {
                    opcode: Opcode::Imul,
                    args: [x, kv],
                } = func.dfg.insts[di2]
                else {
                    return false;
                };
                let Some(kk) = iconst(func, kv) else { return false };
                // The edge's mul must die with the rewrite, or the
                // per-use mul is an extra one.
                if uses.get(&a).copied() != Some(1) || *k.get_or_insert(kk) != kk {
                    return false;
                }
                xs.push(Some(x));
                true
            });
            let Some(kk) = k else { continue };
            if !ok {
                continue;
            }
            for (&(t, di), x) in es.iter().zip(&xs) {
                let Some(x) = *x else { continue };
                let dfg = &mut func.dfg;
                let bc = dfg.insts[t]
                    .branch_destination(&dfg.jump_tables, &dfg.exception_tables)[di];
                let dest = bc.block(&dfg.value_lists);
                let mut args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
                args[pi] = BlockArg::Value(x);
                let nc = BlockCall::new(dest, args, &mut dfg.value_lists);
                dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                    [di] = nc;
            }
            let mut pos = FuncCursor::new(func).at_inst(ui);
            let kc = pos.ins().iconst(ty, kk);
            let m = pos.ins().imul(p, kc);
            let hit: Vec<bool> =
                pos.func.dfg.inst_args(ui).iter().map(|&a| pos.func.dfg.resolve_aliases(a) == p).collect();
            for (a, h) in pos.func.dfg.inst_args_mut(ui).iter_mut().zip(hit) {
                if h {
                    *a = m;
                }
            }
            n += 1;
        }
    }
    n
}

/// `icmp eq/ne a, b` with `s = iadd a, K` earlier in the same block and
/// `b = iadd e, -K` (or a constant) → `icmp eq/ne s, e` (`b + K`): equality
/// survives the shift mod 2^w, so this always holds. A pointer loop testing
/// `p != end-1` while stepping `p + 1` then tests the stepped register and
/// `p` dies at the load, which isel folds into a post-indexed `ldrb` —
/// otherwise the old `p` is rebuilt (`sub x, p', #1`) for the compare
/// (parse_only's digit loop).
pub fn stepcmp(func: &mut Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        // `a -> (s, K)` for `s = iadd a, K` seen so far in this block.
        let mut steps: FxHashMap<Value, (Value, i64)> = FxHashMap::default();
        let mut cur = func.layout.first_inst(b);
        while let Some(i) = cur {
            cur = func.layout.next_inst(i);
            match func.dfg.insts[i] {
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } => {
                    let r = func.dfg.first_result(i);
                    for j in 0..2 {
                        if let Some(k) = iconst(func, args[j ^ 1]) {
                            steps.entry(func.dfg.resolve_aliases(args[j])).or_insert((r, k));
                        }
                    }
                }
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cond @ (IntCC::Equal | IntCC::NotEqual),
                    args,
                } => {
                    let args = args.map(|a| func.dfg.resolve_aliases(a));
                    let hit = (0..2).find_map(|j| {
                        let (sv, k) = *steps.get(&args[j])?;
                        let bv = args[j ^ 1];
                        let di = func.dfg.value_def(bv).inst()?;
                        if let InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: [e, kv],
                        } = func.dfg.insts[di]
                            && iconst(func, kv).is_some_and(|k2| k2.wrapping_add(k) == 0)
                        {
                            return Some((sv, func.dfg.resolve_aliases(e)));
                        }
                        None
                    });
                    if let Some((sv, e)) = hit {
                        func.dfg.insts[i] = InstructionData::IntCompare {
                            opcode: Opcode::Icmp,
                            cond,
                            args: [sv, e],
                        };
                        n += 1;
                    }
                }
                _ => {}
            }
        }
    }
    n
}

/// `select c, (x + a), (x + b)` with both adds single-use: `(x, a, b)`.
fn sel_common_add(
    func: &Function,
    args: [Value; 3],
    uses: &mut Option<FxHashMap<Value, usize>>,
) -> Option<(Value, Value, Value)> {
    let ty = func.dfg.value_type(args[1]);
    if !ty.is_int() || ty.is_vector() {
        return None;
    }
    let add_of = |v: Value| -> Option<[Value; 2]> {
        let v = func.dfg.resolve_aliases(v);
        match func.dfg.insts[func.dfg.value_def(v).inst()?] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => Some(args.map(|a| func.dfg.resolve_aliases(a))),
            _ => None,
        }
    };
    let (pa, pb) = (add_of(args[1])?, add_of(args[2])?);
    let u = uses.get_or_insert_with(|| use_counts(func));
    for a in [args[1], args[2]] {
        if u.get(&func.dfg.resolve_aliases(a)).copied().unwrap_or(0) != 1 {
            return None;
        }
    }
    [(0, 0), (0, 1), (1, 0), (1, 1)]
        .into_iter()
        .find(|&(i, j)| pa[i] == pb[j])
        .map(|(i, j)| (pa[i], pa[1 - i], pb[1 - j]))
}

fn sel_not(func: &mut Function, inst: Inst) -> bool {
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args,
    } = func.dfg.insts[inst]
    else {
        return false;
    };
    let (v, neg) = un_not(func, args[0]);
    if v == func.dfg.resolve_aliases(args[0]) {
        return false;
    }
    let (t, f) = if neg {
        (args[2], args[1])
    } else {
        (args[1], args[2])
    };
    if let InstructionData::Ternary { args: a, .. } = &mut func.dfg.insts[inst] {
        a[0] = v;
        a[1] = t;
        a[2] = f;
    }
    true
}

/// rustc lowers `CheckedBinaryOp` (integer ops under `overflow-checks`) to
/// two-result `*overflow` CLIF ops; when the `Assert` on the flag is later
/// optimized away the flag result stays dead, but the checked op still
/// defeats op-level matching (loopvec reductions, idioms) and pays for the
/// flag test in scalar code. Rewrite dead-flag overflow ops to the plain
/// wrapping op — identical first-result semantics.
fn deflag(func: &mut Function) -> usize {
    // A value is used iff it appears in some inst's args or in a branch
    // destination's args (block-call args aren't part of `inst_args`).
    let mut used: FxHashSet<Value> = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                used.insert(func.dfg.resolve_aliases(a));
            }
            for a in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .flat_map(|bc| bc.args(&func.dfg.value_lists))
            {
                if let BlockArg::Value(v) = a {
                    used.insert(func.dfg.resolve_aliases(v));
                }
            }
        }
    }
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let plain = match func.dfg.insts[i].opcode() {
                Opcode::SaddOverflow | Opcode::UaddOverflow => Opcode::Iadd,
                Opcode::SsubOverflow | Opcode::UsubOverflow => Opcode::Isub,
                Opcode::SmulOverflow | Opcode::UmulOverflow => Opcode::Imul,
                _ => continue,
            };
            let res = func.dfg.inst_results(i).to_vec();
            let InstructionData::Binary { args, .. } = func.dfg.insts[i] else {
                continue;
            };
            if res.len() != 2 || used.contains(&func.dfg.resolve_aliases(res[1])) {
                continue;
            }
            let fty = func.dfg.value_type(res[1]);
            let mut pos = FuncCursor::new(func).at_inst(i);
            let nv = match plain {
                Opcode::Iadd => pos.ins().iadd(args[0], args[1]),
                Opcode::Isub => pos.ins().isub(args[0], args[1]),
                _ => pos.ins().imul(args[0], args[1]),
            };
            // Detach the old results before aliasing (`change_to_alias`
            // requires unattached values); point the dead flag at a zero
            // const so it isn't left dangling on a removed inst.
            let z = pos.ins().iconst(fty, 0);
            pos.func.dfg.clear_results(i);
            pos.func.dfg.change_to_alias(res[0], nv);
            pos.func.dfg.change_to_alias(res[1], z);
            pos.func.layout.remove_inst(i);
            n += 1;
        }
    }
    n
}

/// A shared cold block with block params makes its incoming edge copies
/// unconditional: regalloc can't place the parallel copy inside the cold
/// successor (other preds feed different values), so every hot
/// predecessor's tail pays the moves — executed even when the cold path
/// is never taken (e.g. punroll's shared `block21(v46) cold` panic
/// blocks). Give each hot->cold param edge a cold adapter block
/// `a: jump C(args)`: the same parallel copy then materializes inside
/// cold code, while the arg vregs are merely live-in to the adapter and
/// the hot edge carries no args at all.
/// Mark short `Result::Err` / `Option::None` tails cold: a single-pred
/// CondBr arm whose body is only rematerializable constants and whose
/// terminator jumps to a multi-pred join with const-only args. Layout
/// sinks them out of the hot region; `coldedges` can then bare any
/// param'd hot→tail edge; wasm `COLDBR` keeps them labeled instead of
/// inlining into an `if` arm. Runs before `coldedges`.
pub fn errcold(func: &mut Function) -> usize {
    let mut npred: FxHashMap<Block, u32> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            *npred
                .entry(bc.block(&func.dfg.value_lists))
                .or_default() += 1;
        }
    }
    let entry = func.layout.entry_block();
    let mut mark = Vec::new();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        if func.dfg.insts[t].opcode() != Opcode::Brif {
            continue;
        }
        for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            let arm = bc.block(&func.dfg.value_lists);
            if Some(arm) == entry || func.layout.is_cold(arm) {
                continue;
            }
            if npred.get(&arm).copied().unwrap_or(0) != 1 {
                continue;
            }
            if is_err_tail(func, arm, &npred) {
                mark.push(arm);
            }
        }
    }
    mark.sort_unstable();
    mark.dedup();
    let n = mark.len();
    for b in mark {
        func.layout.set_cold(b);
    }
    n
}

fn is_err_tail(func: &Function, b: Block, npred: &FxHashMap<Block, u32>) -> bool {
    let Some(term) = func.layout.last_inst(b) else {
        return false;
    };
    let mut n_inst = 0usize;
    for inst in func.layout.block_insts(b) {
        if inst == term {
            break;
        }
        n_inst += 1;
        if n_inst > 8 || !inst_is_remat_const(func, inst) {
            return false;
        }
    }
    if func.dfg.insts[term].opcode() != Opcode::Jump {
        return false;
    }
    let dests = func.dfg.insts[term]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
    let Some(jc) = dests.first() else {
        return false;
    };
    let join = jc.block(&func.dfg.value_lists);
    if npred.get(&join).copied().unwrap_or(0) < 2 {
        return false;
    }
    // Const-only edge args (Err tag), not a live Ok payload.
    jc.args(&func.dfg.value_lists)
        .all(|a| matches!(a, BlockArg::Value(v) if value_is_remat_const(func, v)))
}

fn inst_is_remat_const(func: &Function, inst: Inst) -> bool {
    matches!(
        func.dfg.insts[inst].opcode(),
        Opcode::Iconst | Opcode::F32const | Opcode::F64const | Opcode::Vconst
    )
}

fn value_is_remat_const(func: &Function, v: Value) -> bool {
    match func.dfg.value_def(v) {
        ValueDef::Result(i, _) => inst_is_remat_const(func, i),
        _ => false,
    }
}

pub fn coldedges(func: &mut Function) -> usize {
    // Collect (pred terminator, edge index, cold target, edge args)
    // first: new blocks are appended while rewriting.
    let mut edges = vec![];
    for b in func.layout.blocks() {
        if func.layout.is_cold(b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        for (di, bc) in func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            let c = bc.block(&func.dfg.value_lists);
            if !func.layout.is_cold(c) || func.dfg.block_params(c).is_empty() {
                continue;
            }
            let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            if args.iter().all(|a| matches!(a, BlockArg::Value(_)))
                && args.len() == func.dfg.block_params(c).len()
            {
                edges.push((t, di, c, args));
            }
        }
    }
    let mut n = 0;
    for (t, di, c, args) in edges {
        let a = func.dfg.make_block();
        func.layout.set_cold(a);
        func.layout.insert_block(a, c);
        FuncCursor::new(func).at_bottom(a).ins().jump(c, &args);
        let bc = func.dfg.block_call(a, &[]);
        let dfg = &mut func.dfg;
        let dests =
            dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
        if let Some(d) = dests.get_mut(di) {
            *d = bc;
        }
        n += 1;
    }
    n
}

/// An integer argument of a call in a cold block that is defined in a hot
/// block pins its virtual register to a fixed ABI register across the whole
/// hot region: the register allocator honors the call's operand constraint
/// at the value's only fixed use, so loop-carried operands like a
/// bounds-check `idx`/`len` get permanently assigned to x0/x1 and every
/// other user — and every backedge — pays a move to shuffle them. Rebind
/// each such arg to a fresh identity def inside the cold block: the copy
/// is still emitted, but at the call site in cold code instead of at
/// every hot use (LLVM places the same `mov`s in the panic block).
///
/// The wrap can't be `iadd x, 0`: cranelift's egraph folds it back to
/// `x` (`iadd_x_plus_zero`), re-attaching the fixed use to the hot
/// range. Instead each cold block materializes one disguised zero per
/// int type — `umulhi x, 0` has no `simplify`/`simplify_skeleton` rule
/// so it survives as an unprovable runtime-0 (`umulh` on aarch64) — and
/// every arg rebinds as `iadd x, z`, a single flagless `add` where the
/// old `sadd_overflow` scheme paid `adds` + a dead flag materialization
/// (`cset`/`seto`) per arg.
///
/// `copy` (`PLIRON_COLDCOPY=1`) builds the zero as `umulhi 0, 1` instead.
/// The aarch64 backend lowers `iadd x, (umulhi 0, 1)` to a plain
/// register copy into a fresh vreg (`mov`, dropped at emission when
/// regalloc gives both sides the same register), so neither the `umulh`
/// nor the `add` reaches the object: on regex-syntax these were 1,396 of
/// pliron's 1,427 `umulh`s. Other ISAs lower it like the `umulhi a, 0`
/// form, at the same cost. The `1` (rather than a second `0`) keeps the
/// pattern distinct from the default form when `a` is itself a zero.
pub fn coldargs(func: &mut Function, copy: bool) -> usize {
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        if !func.layout.is_cold(b) {
            continue;
        }
        // Lazily-built `umulhi` zero per int type, shared by all calls
        // in the block.
        let mut zeros: FxHashMap<cranelift_codegen::ir::Type, Value> = FxHashMap::default();
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            if !func.dfg.insts[i].opcode().is_call() {
                continue;
            }
            let mut reb = vec![];
            for &a in func.dfg.inst_args(i) {
                let ty = func.dfg.value_type(a);
                if !ty.is_int() {
                    continue;
                }
                let hot = match func.dfg.value_def(a) {
                    ValueDef::Result(di, _) => func
                        .layout
                        .inst_block(di)
                        .is_some_and(|db| !func.layout.is_cold(db)),
                    // A block param's bundle merges with its incoming
                    // edge sources (typically hot values), so a
                    // fixed-reg call use on the param reaches back
                    // into the hot source bundle and fragments it.
                    ValueDef::Param(..) => true,
                    _ => false,
                };
                if hot {
                    reb.push((a, ty));
                }
            }
            if reb.is_empty() {
                continue;
            }
            let mut pairs = vec![];
            {
                let mut pos = FuncCursor::new(func).at_inst(i);
                for &(a, ty) in &reb {
                    let nv = if ty.bits() <= 64 {
                        let z = match zeros.get(&ty) {
                            Some(&z) => z,
                            None => {
                                let c0 = pos.ins().iconst(ty, 0);
                                let z = if copy {
                                    let c1 = pos.ins().iconst(ty, 1);
                                    pos.ins().umulhi(c0, c1)
                                } else {
                                    pos.ins().umulhi(a, c0)
                                };
                                zeros.insert(ty, z);
                                z
                            }
                        };
                        pos.ins().iadd(a, z)
                    } else {
                        // i128: no scalar `umulhi` lowering — keep the
                        // adds+dead-flag rebind. `iconst` has no i128
                        // form; a zero is `iconcat` of two i64 zeros.
                        let lo = pos.ins().iconst(types::I64, 0);
                        let hi = pos.ins().iconst(types::I64, 0);
                        let z = pos.ins().iconcat(lo, hi);
                        pos.ins().sadd_overflow(a, z).0
                    };
                    pairs.push((a, nv));
                }
            }
            for a in func.dfg.inst_args_mut(i) {
                for &(old, nv) in &pairs {
                    if *a == old {
                        *a = nv;
                    }
                }
            }
            n += pairs.len();
        }
    }
    n
}

/// `PLIRON_COLDREMAT` (default on for aarch64, step `coldremat` ahead of
/// `panicstub`): a cold block's operand `a = op x, K` defined in a hot block (a slice
/// bound's `i * 4` or `i * 4 + 4` that the panic reports) is rebuilt in the
/// cold block from a disguised copy of `x`, so a hot `a` whose other uses
/// fold into a shifted operand or an addressing mode dies: image's
/// `filter_symmetric_row` ran `lsl x20, x21, #2` per tap for the panic's
/// start index only. The copy is `iadd x, umulhi(0, 1)` as in `coldargs`
/// (no egraph rule folds it, so the late egraph does not merge the rebuilt
/// `a` with the hot one; aarch64 emits a register copy at most). One level
/// only: `x` stays live in the hot code anyway.
pub fn cold_remat(func: &mut Function) -> usize {
    // Only where the hot def can then die: no hot use is left, or the def
    // is a constant shift whose hot uses all take a shifted operand on
    // aarch64 (`orr x, y, z, lsl #2`, `[x, z, lsl #2]` through the add).
    // Otherwise the cold copy is only code size.
    let uses = crate::uses::Uses::new(func);
    let worth = |func: &Function, v: Value, op: Opcode| {
        uses.sites(v).iter().filter(|&&(b, _)| !func.layout.is_cold(b)).all(|&(_, j)| {
            op == Opcode::Ishl
                && matches!(
                    func.dfg.insts[j].opcode(),
                    Opcode::Iadd | Opcode::Isub | Opcode::Bor | Opcode::Band | Opcode::Bxor | Opcode::Icmp
                )
        })
    };
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        if !func.layout.is_cold(b) {
            continue;
        }
        let mut done: FxHashMap<Value, Value> = FxHashMap::default();
        let mut zeros: FxHashMap<cranelift_codegen::ir::Type, Value> = FxHashMap::default();
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let vals: Vec<Value> = func.dfg.inst_values(i).collect();
            let mut changed = false;
            let mut new = Vec::with_capacity(vals.len());
            for v in vals {
                let v = func.dfg.resolve_aliases(v);
                if let Some(&w) = done.get(&v) {
                    new.push(w);
                    changed = true;
                    continue;
                }
                let ty = func.dfg.value_type(v);
                let hot = matches!(func.dfg.value_def(v), ValueDef::Result(di, _)
                    if func.layout.inst_block(di).is_some_and(|db| !func.layout.is_cold(db)));
                let rm = if hot && ty.is_int() && ty.bits() <= 64 { cold_remat_op(func, v) } else { None };
                let rm = rm.filter(|&(op, ..)| worth(func, v, op));
                let Some((op, xi, x, k)) = rm else {
                    new.push(v);
                    continue;
                };
                let mut pos = FuncCursor::new(func).at_inst(i);
                let z = match zeros.get(&ty) {
                    Some(&z) => z,
                    None => {
                        let c0 = pos.ins().iconst(ty, 0);
                        let c1 = pos.ins().iconst(ty, 1);
                        let z = pos.ins().umulhi(c0, c1);
                        zeros.insert(ty, z);
                        z
                    }
                };
                let x2 = pos.ins().iadd(x, z);
                let (l, r) = if xi == 0 { (x2, k) } else { (k, x2) };
                let (ni, dfg) = pos.ins().Binary(op, ty, l, r);
                let w = dfg.first_result(ni);
                done.insert(v, w);
                new.push(w);
                changed = true;
                n += 1;
            }
            if changed {
                func.dfg.overwrite_inst_values(i, new.into_iter());
            }
        }
    }
    n
}

/// `PLIRON_COLDREMAT`: `a = op x, K` or `op K, x` with `K` an `iconst`,
/// `op` a cheap integer op: `(op, position of x, x, K)`.
fn cold_remat_op(func: &Function, a: Value) -> Option<(Opcode, usize, Value, Value)> {
    let ValueDef::Result(di, 0) = func.dfg.value_def(a) else {
        return None;
    };
    let InstructionData::Binary { opcode, args } = func.dfg.insts[di] else {
        return None;
    };
    if !matches!(
        opcode,
        Opcode::Ishl | Opcode::Ushr | Opcode::Sshr | Opcode::Iadd | Opcode::Isub | Opcode::Band | Opcode::Bor | Opcode::Bxor
    ) {
        return None;
    }
    let is_k = |v: Value| {
        matches!(func.dfg.value_def(v), ValueDef::Result(ki, _)
            if func.dfg.insts[ki].opcode() == Opcode::Iconst)
    };
    let ty = func.dfg.value_type(a);
    match (is_k(args[0]), is_k(args[1])) {
        (false, true) if func.dfg.value_type(args[0]) == ty => Some((opcode, 0, args[0], args[1])),
        (true, false) if func.dfg.value_type(args[1]) == ty => Some((opcode, 1, args[1], args[0])),
        _ => None,
    }
}

/// Fold multi-pred forwarder blocks edgefwd leaves behind.
///
/// edgefwd retargets edges past `jump`-only forwarders but skips a block
/// wholesale when any of its params escape into a dominated block, and
/// never touches `brif` forwarders. Handle both leftovers:
///
/// - `b(p0..pk): jump T(a..)` with escaping params: retarget each pred
///   edge that still substitutes cleanly. This is unsafe only when a
///   param is used in a block reachable from T without passing through
///   b — the new edge would reach that use without the param being
///   defined. Uses whose only b-free access goes through b stay sound:
///   the traversal still enters via b, and if b loses every pred it is
///   removed along with everything it dominated.
/// - `b(p0..pk): brif c, T1(a..), T2(d..)`: a `jump`-terminated pred
///   `P: jump b(x..)` absorbs the branch, becoming
///   `P: brif c', T1(a'..), T2(d'..)` with b's params replaced by the
///   edge's args. This duplicates the conditional into each such pred
///   but removes the forwarder and its edge copies entirely — the same
///   fold LLVM's simplifycfg applies to trivial diamonds. Preds with
///   wider terminators (brif/br_table/try_call) can't absorb a second
///   edge and are left alone. Same escape rule, checked against both
///   targets' b-free reach.
///
/// Cold blocks are never folded: coldedges adapters are single-`jump`
/// cold blocks by construction and must survive to emission. Cold preds
/// may still absorb a hot forwarder (the marking follows the block).
/// Runs to a small fixpoint so chains (`P -> bF -> bG -> T`) collapse.
pub fn foldforwarders(func: &mut Function) -> usize {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use cranelift_codegen::ir::{Block, BlockCall};
    use rustc_hash::FxHashMap;

    enum Rw {
        /// Retarget edge `di` of `pinst` to a new block call.
        Edge {
            pinst: Inst,
            di: usize,
            call: BlockCall,
        },
        /// Replace `pinst` (a `jump`) with a cloned `brif` in `pb`.
        Brif {
            pb: Block,
            pinst: Inst,
            data: InstructionData,
        },
    }

    // Substitute a forwarder-internal value `v` onto the edge
    // (pb, pinst): a forwarder param maps to that edge's arg at the same
    // position; anything else must be a `Value` already valid on the
    // edge — i.e. dominate the predecessor terminator.
    let subst = |func: &Function,
                 domtree: &DominatorTree,
                 params: &[Value],
                 pargs: &[BlockArg],
                 v: Value,
                 pb: Block,
                 pinst: Inst|
     -> Option<BlockArg> {
        let v = func.dfg.resolve_aliases(v);
        if let Some(k) = params.iter().position(|&p| p == v) {
            return Some(pargs[k]);
        }
        let ok = match func.dfg.value_def(v) {
            ValueDef::Result(i, _) => i != pinst && domtree.try_dominates(i, pinst, &func.layout),
            ValueDef::Param(d, _) => domtree.block_dominates(d, pb),
            _ => false,
        };
        ok.then_some(BlockArg::Value(v))
    };

    let subst_args = |func: &Function,
                      domtree: &DominatorTree,
                      params: &[Value],
                      pargs: &[BlockArg],
                      bc: BlockCall,
                      pb: Block,
                      pinst: Inst|
     -> Option<Vec<BlockArg>> {
        let pool = &func.dfg.value_lists;
        let mut out = Vec::new();
        for a in bc.args(pool) {
            match a {
                BlockArg::Value(v) => out.push(subst(func, domtree, params, pargs, v, pb, pinst)?),
                // Pseudo-values can't be introduced onto a `jump` edge,
                // and we only call this for jump preds anyway.
                _ => return None,
            }
        }
        Some(out)
    };

    let mut total = 0;
    for _ in 0..8 {
        let cfg = ControlFlowGraph::with_function(func);
        let domtree = DominatorTree::with_function(func, &cfg);
        let entry = func.layout.entry_block();
        // Every block that uses a param of another block. A forwarder
        // fold is unsafe if a new edge can reach such a use without
        // traversing the param's defining block: the use would lose its
        // definition. (Coarse: any param's escape use counts — a reach
        // path that still passes through the defining block is harmless
        // in principle, but that precision isn't worth it.)
        let mut escape_blocks: FxHashSet<Block> = FxHashSet::default();
        for x in func.layout.blocks() {
            for i in func.layout.block_insts(x) {
                let mut note = |v: Value| {
                    let v = func.dfg.resolve_aliases(v);
                    if let ValueDef::Param(d, _) = func.dfg.value_def(v)
                        && d != x
                    {
                        escape_blocks.insert(x);
                    }
                };
                for &v in func.dfg.inst_args(i) {
                    note(v);
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            note(v);
                        }
                    }
                }
            }
        }
        // True if folding `b` is unsafe: some escaping-param use is
        // reachable from `targets` without traversing b, so the new
        // edges could reach that use while its param is undefined.
        // Cheap when nothing escapes at all.
        let escapes_hazard =
            |cfg: &ControlFlowGraph, b: Block, targets: &[Block], esc: &FxHashSet<Block>| {
                if esc.is_empty() {
                    return false;
                }
                let mut reach = FxHashSet::default();
                let mut work: Vec<Block> = targets.to_vec();
                while let Some(x) = work.pop() {
                    if x == b || !reach.insert(x) {
                        continue;
                    }
                    for s in cfg.succ_iter(x) {
                        work.push(s);
                    }
                }
                reach.iter().any(|u| esc.contains(u))
            };
        let mut rws: Vec<Rw> = Vec::new();
        // A `jump` can only carry one edge, so at most one Brif rewrite
        // per inst — dedup defensively.
        let mut brifed: FxHashMap<Inst, ()> = FxHashMap::default();
        for b in func.layout.blocks().collect::<Vec<_>>() {
            if Some(b) == entry || func.layout.is_cold(b) {
                continue;
            }
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            if insts.len() != 1 {
                continue;
            }
            let term = insts[0];
            let params = func.dfg.block_params(b).to_vec();
            match func.dfg.insts[term] {
                InstructionData::Jump { destination, .. } => {
                    let t = destination.block(&func.dfg.value_lists);
                    if t == b {
                        continue;
                    }
                    let mut targs = Vec::new();
                    let mut ok = true;
                    for a in destination.args(&func.dfg.value_lists) {
                        match a {
                            BlockArg::Value(v) => targs.push(func.dfg.resolve_aliases(v)),
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok || targs.len() != func.dfg.num_block_params(t) {
                        continue;
                    }
                    if escapes_hazard(&cfg, b, &[t], &escape_blocks) {
                        continue;
                    }
                    for (pb, pinst) in cfg
                        .pred_iter(b)
                        .map(|p| (p.block, p.inst))
                        .collect::<Vec<_>>()
                    {
                        if pb == b {
                            continue;
                        }
                        let dests = func.dfg.insts[pinst]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                            .to_vec();
                        for (di, bc) in dests.iter().enumerate() {
                            if bc.block(&func.dfg.value_lists) != b {
                                continue;
                            }
                            let pargs: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
                            if pargs.len() != params.len() {
                                continue;
                            }
                            let mut new = Vec::with_capacity(targs.len());
                            let mut ok = true;
                            for &v in &targs {
                                if let Some(k) = params.iter().position(|&p| p == v) {
                                    // Verbatim: valid on this same edge
                                    // even if a try_call pseudo-value.
                                    new.push(pargs[k]);
                                    continue;
                                }
                                let dom = match func.dfg.value_def(v) {
                                    ValueDef::Result(i, _) => {
                                        i != pinst && domtree.try_dominates(i, pinst, &func.layout)
                                    }
                                    ValueDef::Param(d, _) => domtree.block_dominates(d, pb),
                                    _ => false,
                                };
                                if !dom {
                                    ok = false;
                                    break;
                                }
                                new.push(BlockArg::Value(v));
                            }
                            if !ok {
                                continue;
                            }
                            let call = BlockCall::new(t, new, &mut func.dfg.value_lists);
                            rws.push(Rw::Edge { pinst, di, call });
                        }
                    }
                }
                InstructionData::Brif { arg: c, blocks, .. } => {
                    let t1 = blocks[0].block(&func.dfg.value_lists);
                    let t2 = blocks[1].block(&func.dfg.value_lists);
                    if escapes_hazard(&cfg, b, &[t1, t2], &escape_blocks) {
                        continue;
                    }
                    for (pb, pinst) in cfg
                        .pred_iter(b)
                        .map(|p| (p.block, p.inst))
                        .collect::<Vec<_>>()
                    {
                        if pb == b || brifed.contains_key(&pinst) {
                            continue;
                        }
                        // Only a lone `jump` pred can absorb the two-edge
                        // branch without growing a fresh block.
                        let InstructionData::Jump {
                            destination: pd, ..
                        } = func.dfg.insts[pinst]
                        else {
                            continue;
                        };
                        if pd.block(&func.dfg.value_lists) != b {
                            continue;
                        }
                        let pargs: Vec<BlockArg> = pd.args(&func.dfg.value_lists).collect();
                        if pargs.len() != params.len() {
                            continue;
                        }
                        let Some(BlockArg::Value(cv)) =
                            subst(func, &domtree, &params, &pargs, c, pb, pinst)
                        else {
                            continue;
                        };
                        let mut nb = Vec::with_capacity(2);
                        let mut ok = true;
                        for bc in blocks {
                            let Some(new) =
                                subst_args(func, &domtree, &params, &pargs, bc, pb, pinst)
                            else {
                                ok = false;
                                break;
                            };
                            nb.push(BlockCall::new(
                                bc.block(&func.dfg.value_lists),
                                new,
                                &mut func.dfg.value_lists,
                            ));
                        }
                        if !ok || nb.len() != 2 {
                            continue;
                        }
                        let data = InstructionData::Brif {
                            opcode: Opcode::Brif,
                            arg: cv,
                            blocks: [nb[0], nb[1]],
                        };
                        rws.push(Rw::Brif { pb, pinst, data });
                        brifed.insert(pinst, ());
                    }
                }
                _ => continue,
            }
        }
        if rws.is_empty() {
            break;
        }
        let mut applied = 0;
        for rw in rws {
            match rw {
                Rw::Edge { pinst, di, call } => {
                    let dfg = &mut func.dfg;
                    let dests = dfg.insts[pinst]
                        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                    if let Some(d) = dests.get_mut(di) {
                        *d = call;
                        applied += 1;
                    }
                }
                Rw::Brif { pb, pinst, data } => {
                    let ni = func.dfg.make_inst(data);
                    func.layout.remove_inst(pinst);
                    func.layout.append_inst(ni, pb);
                    applied += 1;
                }
            }
        }
        total += applied;
        if applied == 0 {
            break;
        }
    }
    crate::jumpthread::remove_unreachable_blocks(func);
    total
}

/// Splice a `jump`'s target into its predecessor when the target has no
/// other predecessors. Cranelift's register allocator splits live ranges
/// at block boundaries, so straight-line code chopped into blocks (e.g.
/// bcheck's versioned clones) pays a parallel-copy shuffle on every edge.
/// A block can only have one terminator, so only unconditional edges can
/// be merged: move the target's instructions in, alias its params to the
/// edge args, and the per-edge copies disappear. Repeat to fixpoint: each
/// fusion can expose the next block of the same chain.
pub fn fusechains(func: &mut Function) -> usize {
    use rustc_hash::{FxHashMap, FxHashSet};
    let mut n = 0;
    // Incoming-edge count per block (self-edges included). Fusion only
    // rewires the fusing block's terminator and removes the fused block
    // (whose sole pred edge came from that terminator), so every live
    // block's pred count is invariant under a fusion — one count pass
    // suffices.
    let mut preds: FxHashMap<cranelift_codegen::ir::Block, u32> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(lt) = func.layout.last_inst(b) else {
            continue;
        };
        for bc in
            func.dfg.insts[lt].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            *preds.entry(bc.block(&func.dfg.value_lists)).or_default() += 1;
        }
    }
    // Snapshot the order once: removed blocks yield `last_inst() == None`
    // and are skipped. Each fusion swaps b's terminator for t's, so
    // re-check b until it no longer ends in a fusable jump — this
    // collapses forward chains in one pass instead of restarting a whole
    // layout scan per fusion (O(fusions × blocks) on EH-inflated CFGs).
    for b in func.layout.blocks().collect::<Vec<_>>() {
        while !func.layout.is_cold(b) {
            let Some(lt) = func.layout.last_inst(b) else {
                break;
            };
            if func.dfg.insts[lt].opcode() != Opcode::Jump {
                break;
            }
            let dests = func.dfg.insts[lt]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            let pick = dests.iter().find(|bc| {
                let t = bc.block(&func.dfg.value_lists);
                t != b && !func.layout.is_cold(t) && preds.get(&t).copied().unwrap_or(0) == 1
            });
            let Some(bc) = pick else { break };
            let t = bc.block(&func.dfg.value_lists);
            // Edge args must all be plain values (no try_call exn markers)
            // so the successor's params can be aliased to them.
            let params = func.dfg.block_params(t).to_vec();
            let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            let mut pairs = Vec::with_capacity(args.len());
            let mut ok = args.len() == params.len();
            for (p, a) in params.iter().zip(args) {
                if let BlockArg::Value(v) = a {
                    pairs.push((*p, v));
                } else {
                    ok = false;
                    break;
                }
            }
            // An arg that's one of t's own params means the edge loops back
            // from a block t dominates (dead t->b->t cycle, or a param
            // permutation like `jump t(p2, p1)`): aliasing a param to itself
            // or to a sibling creates an alias cycle, and any use of that
            // param in b would dangle once t is removed.
            let pset: FxHashSet<_> = params.iter().copied().collect();
            if !ok
                || pairs
                    .iter()
                    .any(|&(_, v)| pset.contains(&func.dfg.resolve_aliases(v)))
            {
                break;
            }
            // Detach t's params so they can be aliased to the edge args;
            // every use of a param (in t or anywhere t dominated) then
            // resolves to the value the predecessor passed.
            func.dfg.detach_block_params(t);
            for (p, v) in pairs {
                func.dfg.change_to_alias(p, v);
            }
            let tinsts: Vec<Inst> = func.layout.block_insts(t).collect();
            func.layout.remove_inst(lt);
            for i in tinsts {
                func.layout.remove_inst(i);
                func.layout.append_inst(i, b);
            }
            func.layout.remove_block(t);
            n += 1;
        }
    }
    n
}

/// `PLIRON_EDGEARG_EQ`: propagate branch-edge equalities into `brif` edge
/// arguments so `webmerge` can collapse redundant merge params (e.g. Rust
/// `Drain`/`IntoIter` drop loops where `end = base + len`, the empty edge
/// `len == 0` passes `base`, and the loop exit edge `cur == end` passes `cur`).
///
/// Linear over blocks/edges (`target` pred checks capped at 16 preds):
/// 1. Direct equality: on the equal edge of `brif (icmp eq/ne x, y)`, replace
///    arg `x -> y` when `y` dominates both the branch block and `target`, and
///    either `x` does not dominate `target` or another edge into `target`
///    already passes `y` in the same param slot.
/// 2. Zero-offset identity: on an edge where `k == 0` (from `icmp eq/ne k, 0`
///    or bare `brif k`'s else-edge), replace arg `a -> s` when another edge
///    into `target` already passes `s` in that slot, `s` is `iadd(k, a)` /
///    `iadd(a, k)` / `isub(a, k)`, and `s` dominates both the branch block
///    and `target`.
fn edgearg_eq(func: &mut Function, wctx: &WmCtx) -> usize {
    const MAX_PREDS: usize = 16;
    let dom = &wctx.dom;
    let edges = &wctx.edges;

    let dom_val = |func: &Function, v: Value, blk: Block| -> bool {
        let v = func.dfg.resolve_aliases(v);
        match func.dfg.value_def(v) {
            ValueDef::Result(inst, _) => func
                .layout
                .inst_block(inst)
                .is_some_and(|db| dom.block_dominates(db, blk)),
            ValueDef::Param(pb, _) => dom.block_dominates(pb, blk),
            ValueDef::Union(..) => false,
        }
    };
    let is_zero = |func: &Function, v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        matches!(
            func.dfg.value_def(v),
            ValueDef::Result(i, _)
                if matches!(
                    func.dfg.insts[i],
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } if imm.bits() == 0
                )
        )
    };
    let other_edge_passes = |func: &Function, target: Block, term: Inst, d_self: usize, slot: usize, cand: Value| -> bool {
        let Some(es) = edges.get(&target) else {
            return false;
        };
        if es.len() > MAX_PREDS {
            return false;
        }
        es.iter().any(|&(ei, ed)| {
            if ei == term && ed == d_self {
                return false;
            }
            let bc = func.dfg.insts[ei]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[ed];
            matches!(
                bc.args(&func.dfg.value_lists).nth(slot),
                Some(BlockArg::Value(v)) if func.dfg.resolve_aliases(v) == cand
            )
        })
    };

    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut n = 0usize;

    // Pass 1: direct `x == y` substitution on equal edges.
    for &b in &blocks {
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { arg, blocks: dests, .. } = func.dfg.insts[term] else {
            continue;
        };
        let c = func.dfg.resolve_aliases(arg);
        let ValueDef::Result(ci, _) = func.dfg.value_def(c) else {
            continue;
        };
        let (eq_idx, x, y) = match func.dfg.insts[ci] {
            InstructionData::IntCompare {
                cond: IntCC::Equal,
                args: [a, b],
                ..
            } => (0usize, func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b)),
            InstructionData::IntCompare {
                cond: IntCC::NotEqual,
                args: [a, b],
                ..
            } => (1usize, func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b)),
            _ => continue,
        };
        if x == y {
            continue;
        }
        let bc = dests[eq_idx];
        let target = bc.block(&func.dfg.value_lists);
        if func.dfg.num_block_params(target) == 0 {
            continue;
        }
        let orig: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
        let mut updated = orig.clone();
        let mut changed = false;
        let dom_xb = dom_val(func, x, b);
        let dom_yb = dom_val(func, y, b);
        let dom_xt = dom_val(func, x, target);
        let dom_yt = dom_val(func, y, target);
        for (slot, ba) in orig.iter().enumerate() {
            let BlockArg::Value(v) = *ba else { continue };
            let rv = func.dfg.resolve_aliases(v);
            if rv == x
                && dom_yb
                && dom_yt
                && (!dom_xt || other_edge_passes(func, target, term, eq_idx, slot, y))
            {
                updated[slot] = BlockArg::Value(y);
                changed = true;
            } else if rv == y
                && dom_xb
                && dom_xt
                && (!dom_yt || other_edge_passes(func, target, term, eq_idx, slot, x))
            {
                updated[slot] = BlockArg::Value(x);
                changed = true;
            }
        }
        if changed {
            let nc = BlockCall::new(target, updated, &mut func.dfg.value_lists);
            let dfg = &mut func.dfg;
            dfg.insts[term]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                [eq_idx] = nc;
            n += 1;
        }
    }

    // Pass 2: `k == 0` additive identity (`a` -> `iadd(k, a)` / `iadd(a, k)` /
    // `isub(a, k)`) when another incoming edge of `target` already passes that
    // sum/diff in the same param slot.
    for &b in &blocks {
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { arg, blocks: dests, .. } = func.dfg.insts[term] else {
            continue;
        };
        let c = func.dfg.resolve_aliases(arg);
        let (eq_idx, k) = match func.dfg.value_def(c) {
            ValueDef::Result(ci, _) => match func.dfg.insts[ci] {
                InstructionData::IntCompare {
                    cond: IntCC::Equal,
                    args: [a, b],
                    ..
                } => {
                    if is_zero(func, b) {
                        (0usize, func.dfg.resolve_aliases(a))
                    } else if is_zero(func, a) {
                        (0usize, func.dfg.resolve_aliases(b))
                    } else {
                        continue;
                    }
                }
                InstructionData::IntCompare {
                    cond: IntCC::NotEqual,
                    args: [a, b],
                    ..
                } => {
                    if is_zero(func, b) {
                        (1usize, func.dfg.resolve_aliases(a))
                    } else if is_zero(func, a) {
                        (1usize, func.dfg.resolve_aliases(b))
                    } else {
                        continue;
                    }
                }
                _ => (1usize, c),
            },
            _ => (1usize, c),
        };
        let bc = dests[eq_idx];
        let target = bc.block(&func.dfg.value_lists);
        if func.dfg.num_block_params(target) == 0 {
            continue;
        }
        let Some(es) = edges.get(&target) else {
            continue;
        };
        if es.len() < 2 || es.len() > MAX_PREDS {
            continue;
        }
        let orig: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
        let mut updated = orig.clone();
        let mut changed = false;
        for (slot, ba) in orig.iter().enumerate() {
            let BlockArg::Value(v) = *ba else { continue };
            let a = func.dfg.resolve_aliases(v);
            let mut replacement = None;
            for &(ei, ed) in es {
                if ei == term && ed == eq_idx {
                    continue;
                }
                let obc = func.dfg.insts[ei]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[ed];
                let Some(BlockArg::Value(ov)) = obc.args(&func.dfg.value_lists).nth(slot) else {
                    continue;
                };
                let s = func.dfg.resolve_aliases(ov);
                if s == a {
                    continue;
                }
                let ValueDef::Result(si, _) = func.dfg.value_def(s) else {
                    continue;
                };
                let zero_when_k = |v: Value| -> bool {
                    if v == k {
                        return true;
                    }
                    let ValueDef::Result(vi, _) = func.dfg.value_def(v) else {
                        return false;
                    };
                    match func.dfg.insts[vi] {
                        InstructionData::Binary {
                            opcode: Opcode::Ishl | Opcode::Imul,
                            args: [x, y],
                        } => {
                            let (rx, ry) = (
                                func.dfg.resolve_aliases(x),
                                func.dfg.resolve_aliases(y),
                            );
                            rx == k || (func.dfg.insts[vi].opcode() == Opcode::Imul && ry == k)
                        }
                        InstructionData::Unary {
                            opcode: Opcode::Uextend | Opcode::Sextend,
                            arg: x,
                        } => func.dfg.resolve_aliases(x) == k,
                        _ => false,
                    }
                };
                let matches_id = match func.dfg.insts[si] {
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [lhs, rhs],
                    } => {
                        let (l, r) = (
                            func.dfg.resolve_aliases(lhs),
                            func.dfg.resolve_aliases(rhs),
                        );
                        (zero_when_k(l) && r == a) || (l == a && zero_when_k(r))
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [lhs, rhs],
                    } => {
                        func.dfg.resolve_aliases(lhs) == a
                            && zero_when_k(func.dfg.resolve_aliases(rhs))
                    }
                    _ => false,
                };
                if matches_id
                    && func.dfg.value_type(s) == func.dfg.value_type(a)
                    && dom_val(func, s, b)
                    && dom_val(func, s, target)
                {
                    replacement = Some(s);
                    break;
                }
            }
            if let Some(s) = replacement {
                updated[slot] = BlockArg::Value(s);
                changed = true;
            }
        }
        if changed {
            let nc = BlockCall::new(target, updated, &mut func.dfg.value_lists);
            let dfg = &mut func.dfg;
            dfg.insts[term]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                [eq_idx] = nc;
            n += 1;
        }
    }

    n
}

/// Block params that receive the same value on every incoming edge are
/// pure copy overhead: regalloc materializes a parallel copy per arg on
/// each conditional pred (that's most of the `mov;b` edge-split blocks).
/// When every pred passes `v` for param `p`, `v` is defined on every pred
/// edge and so dominates the block: drop `p`, rewrite its uses to `v`,
/// and strip that arg slot from every edge — an arg-free conditional edge
/// needs no split at all. Duplicate params (the same arg value on every
/// edge) merge the same way. Jumpthread/merge-shaped CFGs leave thousands
/// of these; iterate to a fixpoint since each drop can expose more.
pub fn sameargs(func: &mut Function) -> (usize, FxHashMap<Value, Value>) {
    let entry = func.layout.entry_block();
    if !func
        .layout
        .blocks()
        .any(|b| Some(b) != entry && func.dfg.num_block_params(b) > 0)
    {
        return (0, FxHashMap::default());
    }
    let mut n = 0;
    let mut pmap: FxHashMap<Value, Value> = FxHashMap::default();
    // `webmerge` rounds only rewrite values — topology-derived state
    // (cfg/dom/edges) is round-invariant, so it is built once here
    // rather than per call.
    let mut wctx = WmCtx::new(func);
    wctx.keep_count = pliron_cfg::pass_enabled("PLIRON_WM_KEEPCOUNT");
    if pliron_cfg::env_is("PLIRON_EDGEARG_EQ", "1") {
        n += edgearg_eq(func, &wctx);
    }
    // A round's merges rebind only values inside the merged blocks'
    // dominated regions — the next round's scan is confined to those
    // regions plus their out-edge targets (`merge_dirty`).
    let mut dirty: Option<FxHashSet<Block>> = None;
    for _ in 0..8 {
        // `webmerge` subsumes the old `sameargs_round`/`phimerge`/
        // `affparm` trio: phase A is the uniform-arg merge (with
        // `emit_key` covering `sameargs`' iconst materialization),
        // phase B the duplicate-param merge, phases C/D the rest.
        // Looping webmerge alone still reaches the cross-block fixpoint
        // — each drop can expose uniform args in successor blocks.
        let (k, pm, merged) = webmerge_ctx(func, &mut wctx, dirty.as_ref());
        dirty = Some(merge_dirty(&wctx, &merged));
        n += k;
        if !pm.is_empty() {
            // Compose into the accumulated map: old carriers may
            // re-drop in this round (chase through `pm`), new carriers
            // may already be drops (chase through `pmap`). Memoized
            // resolution — the per-entry bounded walks made this
            // O(|pm|·|pmap|) per round on functions that drop many
            // params. A cyclic web (`a→b` here, `b→a` earlier) still
            // terminates: an on-path revisit stops the chase.
            let mut memo: FxHashMap<Value, Value> = FxHashMap::default();
            let mut onpath: FxHashSet<Value> = FxHashSet::default();
            let mut path: Vec<Value> = Vec::new();
            let mut resolve = |v0: Value, pmap: &FxHashMap<Value, Value>| -> Value {
                if let Some(&r) = memo.get(&v0) {
                    return r;
                }
                let mut v = v0;
                let r = loop {
                    if let Some(&r) = memo.get(&v) {
                        break r;
                    }
                    if onpath.contains(&v) {
                        break v;
                    }
                    match pm.get(&v).or_else(|| pmap.get(&v)) {
                        Some(&w) => {
                            onpath.insert(v);
                            path.push(v);
                            v = w;
                        }
                        None => break v,
                    }
                };
                for &x in &path {
                    onpath.remove(&x);
                    memo.insert(x, r);
                }
                path.clear();
                memo.insert(v0, r);
                r
            };
            let pairs: Vec<(Value, Value)> = pmap.iter().map(|(&x, &v)| (x, v)).collect();
            for (x, v0) in pairs {
                let w = resolve(v0, &pmap);
                pmap.insert(x, w);
            }
            for (&x, &v) in &pm {
                let w = resolve(v, &pmap);
                pmap.insert(x, w);
            }
        }
        if k == 0 {
            break;
        }
    }
    if crate::pass_enabled("PLIRON_CSWEEP") {
        n += const_sweep(func);
    }
    (n, pmap)
}

/// A `brif` arm to a small `return` block whose sibling arm is a loop header
/// gets its own copy of the return placed right after the source: the loop
/// edge becomes the single taken `jcc` back and the exit falls through.
/// Without the copy the exit shares a return block that RPO can't always
/// place adjacent, and every iteration pays `jcc` + `jmp`. The shared
/// return itself is marked cold for its other preds.
pub fn coldrets(func: &mut Function, cfg: &ControlFlowGraph, domtree: &DominatorTree) -> usize {
    fn leaf_ret(func: &Function, b: Block) -> bool {
        let mut k = 0;
        for i in func.layout.block_insts(b) {
            if func.dfg.insts[i].opcode() == Opcode::Return {
                return k <= 8;
            }
            k += 1;
        }
        false
    }
    let mut mark = Vec::new();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { blocks, .. } = &func.dfg.insts[t] else {
            continue;
        };
        for side in 0..2 {
            let (t, o) = (
                blocks[side].block(&func.dfg.value_lists),
                blocks[1 - side].block(&func.dfg.value_lists),
            );
            if t == o
                || func.layout.is_cold(t)
                || func.layout.is_cold(o)
                || !leaf_ret(func, t)
                || leaf_ret(func, o)
            {
                continue;
            }
            // `o` is a loop header when some predecessor (itself included,
            // for a self-loop) is dominated by `o`.
            if cfg
                .pred_iter(o)
                .any(|p| domtree.block_dominates(o, p.block))
            {
                mark.push((b, t, side, domtree.block_dominates(o, b)));
            }
        }
    }
    let n = mark.len();
    for (b, t, side, inloop) in mark {
        func.layout.set_cold(t);
        if !inloop {
            // `b` is a pre-loop guard, not a latch: the cold mark alone gets
            // the layout right (loop arm stays adjacent fall-through).
            continue;
        }
        // Copy `t` into a fresh block right after `b`, binding `t`'s params
        // to this edge's args, and retarget the arm.
        let nt = func.dfg.make_block();
        let mut data = func.dfg.insts[func.layout.last_inst(b).unwrap()];
        let InstructionData::Brif { blocks, .. } = &mut data else {
            unreachable!()
        };
        let args: Vec<Value> = blocks[side]
            .args(&func.dfg.value_lists)
            .filter_map(|a| match a {
                BlockArg::Value(v) => Some(v),
                _ => None,
            })
            .collect();
        let mut map: FxHashMap<Value, Value> = func
            .dfg
            .block_params(t)
            .iter()
            .copied()
            .zip(args.iter().copied())
            .collect();
        let insts: Vec<Inst> = func.layout.block_insts(t).collect();
        func.layout.insert_block_after(nt, b);
        for i in insts {
            let ni = func.dfg.clone_inst(i);
            // `-g`: the copy is the same source operation.
            func.set_srcloc(ni, func.srcloc(i));
            let dfg = &mut func.dfg;
            let mut d = dfg.insts[ni];
            for dst in d.branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                *dst = dst.deep_clone(&mut dfg.value_lists);
            }
            dfg.insts[ni] = d;
            let vals: Vec<Value> = func
                .dfg
                .inst_values(ni)
                .map(|v| *map.get(&func.dfg.resolve_aliases(v)).unwrap_or(&v))
                .collect();
            func.dfg.overwrite_inst_values(ni, vals.into_iter());
            for (r, nr) in func
                .dfg
                .inst_results(i)
                .iter()
                .copied()
                .zip(func.dfg.inst_results(ni).iter().copied())
            {
                map.insert(r, nr);
            }
            func.layout.append_inst(ni, nt);
        }
        let InstructionData::Brif { blocks, .. } = &mut data else {
            unreachable!()
        };
        blocks[side] = BlockCall::new(nt, std::iter::empty(), &mut func.dfg.value_lists);
        let tinst = func.layout.last_inst(b).unwrap();
        func.dfg.insts[tinst] = data;
        // Keep the loop arm on the `then` (jcc) slot so the back-edge is the
        // single taken branch and `nt` is the fall-through: `brif c, cold-nt,
        // loop` emits `jcc` fwd + `jmp` back otherwise.
        if side == 0
            && let InstructionData::Brif { arg, .. } = func.dfg.insts[tinst]
            && crate::looprot::uses(func, arg) == 1
            && let Some(ci) = func.dfg.resolved_value_def(arg).inst()
            && let InstructionData::IntCompare { cond, .. } = &mut func.dfg.insts[ci]
        {
            *cond = cond.complement();
            let mut data = func.dfg.insts[tinst];
            let InstructionData::Brif { blocks, .. } = &mut data else {
                unreachable!()
            };
            blocks.swap(0, 1);
            func.dfg.insts[tinst] = data;
        }
    }
    n
}

/// Narrow const-param fold ahead of the second ifconv round: drop a
/// block param only when every non-self predecessor edge feeds it the
/// same `iconst` (`RangeInclusive`'s latch-carried exhausted flag).
/// Constant `br_table`/`brif` dispatch then folds via `const_sweep`,
/// exposing the count-if merge `ifconv` flattens. Deliberately skips
/// `sameargs`'s uniform-value and duplicate-param merges — running
/// those this early rewrites `chars_alpha_ascii`'s decoder dispatch
/// (~70% regression) before the branches it depends on have settled.
/// Uniform interior params (`block20`'s fed `block18`'s fed the loop
/// header's) are resolved transitively for the constness check and
/// rewritten to the constant, but keep their edge args — no arity
/// changes outside the folded headers.
pub fn cparm(func: &mut Function) -> (usize, FxHashMap<Value, Value>) {
    let entry = func.layout.entry_block();
    if !func
        .layout
        .blocks()
        .any(|b| Some(b) != entry && func.dfg.num_block_params(b) > 0)
    {
        return (0, FxHashMap::default());
    }
    let mut n = 0;
    let mut pmap: FxHashMap<Value, Value> = FxHashMap::default();
    // Topology-derived `webmerge` state is round-invariant, but
    // `const_sweep` inside the loop folds `brif`s to `jump`s — rebuild
    // it whenever a sweep changes the edge list.
    let mut wctx = WmCtx::new(func);
    let mut dirty: Option<FxHashSet<Block>> = None;
    for _ in 0..8 {
        // `cparm_round`'s carried-const chase is `webmerge` iterated:
        // each uniform-param link drops via phase A (the const leaf
        // materializes through `emit_key`), exposing the next link.
        let (k, pm, merged) = webmerge_ctx(func, &mut wctx, dirty.as_ref());
        dirty = Some(merge_dirty(&wctx, &merged));
        n += k;
        // Memoized cycle-safe chase (same as `sameargs` above): avoids
        // O(|pm|·|pmap|) per round while stopping on cycles (`a -> b`,
        // `b -> a`, rustlantis seed 2187).
        if !pm.is_empty() {
            let mut memo: FxHashMap<Value, Value> = FxHashMap::default();
            let mut onpath: FxHashSet<Value> = FxHashSet::default();
            let mut path: Vec<Value> = Vec::new();
            let mut resolve = |v0: Value, pmap: &FxHashMap<Value, Value>| -> Value {
                if let Some(&r) = memo.get(&v0) {
                    return r;
                }
                let mut v = v0;
                let r = loop {
                    if let Some(&r) = memo.get(&v) {
                        break r;
                    }
                    if onpath.contains(&v) {
                        break v;
                    }
                    match pm.get(&v).or_else(|| pmap.get(&v)) {
                        Some(&w) => {
                            onpath.insert(v);
                            path.push(v);
                            v = w;
                        }
                        None => break v,
                    }
                };
                for &x in &path {
                    onpath.remove(&x);
                    memo.insert(x, r);
                }
                path.clear();
                memo.insert(v0, r);
                r
            };
            let pairs: Vec<(Value, Value)> = pmap.iter().map(|(&x, &v)| (x, v)).collect();
            for (x, v0) in pairs {
                let w = resolve(v0, &pmap);
                pmap.insert(x, w);
            }
            for (&x, &v) in &pm {
                let w = resolve(v, &pmap);
                pmap.insert(x, w);
            }
        }
        if k == 0 {
            break;
        }
        if crate::pass_enabled("PLIRON_CSWEEP") {
            let cs = const_sweep(func);
            n += cs;
            if cs > 0 {
                wctx.refresh(func);
                // Folded branches change the edge list — the dirty set
                // was computed against the old topology.
                dirty = None;
            }
        }
    }
    (n, pmap)
}

/// Shared commit for the param-merge passes: flatten aliases,
/// chase replacements to survivors, rewrite all uses, strip the dropped
/// arg slots off every edge, drop the params.
pub(crate) fn apply_param_drops(
    func: &mut Function,
    mut pmap: FxHashMap<Value, Value>,
    mut arg_drops: Vec<(Inst, usize, Vec<usize>)>,
    mut param_drops: Vec<Value>,
) -> usize {
    // Flatten alias chains into inst data first: a `change_to_alias`'d
    // value (coldargs' `sadd_overflow` rebinds, deflag results) can point
    // at a param we're about to detach — uses through it wouldn't be
    // rewritten and the alias would dangle.
    func.dfg.resolve_all_aliases();
    // A replacement may be a param of another block that's itself being
    // dropped — `a -> b` in one block and `b -> a` in another form a
    // cycle with no surviving value, and chasing into it leaves `w` on a
    // param that's then detached under remaining uses (stage2 ICE'd on
    // `argument v… -> v… is not attached` in rustc_middle /
    // rustc_trait_selection / rustc_ty_utils). Keep the cyclic params:
    // they drop nothing but still terminate other keys' chases.
    let mut cyc = FxHashSet::<Value>::default();
    for &p in pmap.keys() {
        let mut w = p;
        let mut path = vec![p];
        while let Some(&u) = pmap.get(&w) {
            w = u;
            if let Some(at) = path.iter().position(|&x| x == w) {
                cyc.extend(&path[at..]);
                break;
            }
            path.push(w);
        }
    }
    if !cyc.is_empty() {
        pmap.retain(|p, _| !cyc.contains(p));
        param_drops.retain(|p| !cyc.contains(p));
        for (i, d, ixs) in &mut arg_drops {
            let b = func.dfg.insts[*i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[*d]
                .block(&func.dfg.value_lists);
            ixs.retain(|&ix| !cyc.contains(&func.dfg.block_params(b)[ix]));
        }
    }
    // Replacements may themselves be dropped params: chase to a survivor.
    let keys: Vec<Value> = pmap.keys().copied().collect();
    for p in keys {
        let mut w = pmap[&p];
        let mut seen: FxHashSet<Value> = FxHashSet::default();
        while let Some(&u) = pmap.get(&w) {
            if !seen.insert(w) {
                break;
            }
            w = u;
        }
        pmap.insert(p, w);
    }
    // One global use rewrite (inst args and every BlockCall's args).
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let dfg = &mut func.dfg;
            let mut data = dfg.insts[i];
            data.map_values(
                &mut dfg.value_lists,
                &mut dfg.jump_tables,
                &mut dfg.exception_tables,
                |x| pmap.get(&x).copied().unwrap_or(x),
            );
            dfg.insts[i] = data;
        }
    }
    // Strip the dropped arg slots from every pred edge (descending so
    // earlier indices stay valid), then drop the params themselves.
    for (i, d, ixs) in arg_drops {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[i]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[d];
        for &ix in &ixs {
            bc.remove(ix, &mut dfg.value_lists);
        }
    }
    for p in &param_drops {
        func.dfg.remove_block_param(*p);
    }
    param_drops.len()
}

/// Fold pure insts whose inputs evaluate to constants — the const-param
/// materialization in `webmerge` leaves `uextend`/`band`/`select`
/// chains on literal tags (`Chars`'s `Option<char>` flag), and `eval`
/// walks them transitively. Constant `brif`s become `jump`s via
/// `fold_const_branches`, then dead blocks are swept.
pub fn const_sweep(func: &mut Function) -> usize {
    let mut env: FxHashMap<Value, u64> = FxHashMap::default();
    let mut hits = Vec::new();
    // `stack_addr`/`dynamic_stack_addr` are never null — hashbrown's
    // `ctrl.is_null()` empty-table guard on a `&RawTable` local compares
    // the `stack_addr` against 0, and the surviving `select c, 0, p`
    // keeps the slot's memory ops keyed under a second, opaque root.
    // (`func_addr`/`symbol_value` are not counted: weak externs resolve
    // to 0.)
    let nz = |v: Value| {
        func.dfg.resolved_value_def(v).inst().is_some_and(|d| {
            matches!(
                func.dfg.insts[d].opcode(),
                Opcode::StackAddr | Opcode::DynamicStackAddr
            )
        })
    };
    let rg = |_: Value| None;
    let mut sels = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let rs = func.dfg.inst_results(i);
            if rs.len() == 1
                && let Some(k) = crate::jumpthread::eval(func, &env, &nz, &rg, i)
            {
                let ty = func.dfg.value_type(rs[0]);
                // `eval` returns raw 64 bits; store the value masked to
                // the result width and emit the iconst sign-extended —
                // narrow immediates (`iconst.i8 -1`) need both to stay
                // canonical.
                let bits = ty.bits();
                let k = if bits >= 64 { k } else { k & ((1 << bits) - 1) };
                let s = if bits >= 64 {
                    k as i64
                } else {
                    ((k << (64 - bits)) as i64) >> (64 - bits)
                };
                hits.push((i, ty, s));
                env.insert(rs[0], k);
                continue;
            }
            // `select (const c), a, b` → the decided arm, when the arm
            // itself isn't a constant `eval` can reach.
            if let InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } = func.dfg.insts[i]
                && let Some(c) = crate::jumpthread::known(func, &env, args[0])
            {
                sels.push((i, rs[0], args[if c != 0 { 1 } else { 2 }]));
            }
        }
    }
    let mut n = hits.len() + sels.len();
    for (i, ty, k) in hits {
        func.replace(i).iconst(ty, k);
    }
    for (i, res, arm) in sels {
        let arm = func.dfg.resolve_aliases(arm);
        func.dfg.clear_results(i);
        func.layout.remove_inst(i);
        func.dfg.change_to_alias(res, arm);
    }
    if n > 0 {
        // Replacements can expose constant branch conditions.
        let f = crate::jumpthread::fold_const_branches(func);
        if f > 0 {
            crate::unreach::run(func, false);
        }
        n += f;
    }
    n
}

/// `v` usable at the top of `b`: defined in a block strictly dominating
/// `b`. Excluding `b` itself also excludes self-edge operands bound by
/// `b`'s params — `iadd p1, x` as a self-edge arg is next-iteration's
/// value, not the value on entry, so it must not hoist.
fn dominates_entry(
    func: &Function,
    dom: &cranelift_codegen::dominator_tree::DominatorTree,
    v: Value,
    b: Block,
) -> bool {
    let db = match func.dfg.value_def(v) {
        ValueDef::Result(i, _) => func.layout.inst_block(i),
        ValueDef::Param(pb, _) => Some(pb),
        ValueDef::Union(_, _) => None,
    };
    matches!(db, Some(db) if db != b && dom.block_dominates(db, b))
}

/// Phi merge through shared-successor congruence — the phi-web merge.
/// Every in-edge of param `p` supplies a value with the same
/// `proots::Key`: a literal (`sameargs`' value case), a const (its K
/// case), a `root + k` affine image (affmerge's class), or a pure-op
/// tree congruent by construction — `key_of` normalizes operands through
/// the `off` web, so `icmp (iadd x, 8), c` edges whose adds are per-edge
/// clones still land in one class (a transitive `arghoist`). The param
/// drops and its uses rebind to a class member that dominates the head
/// when one exists, else to the key re-materialized there (`emit_key`).
/// Returns `(merges, pmap)` — `pmap` maps each dropped param to the
/// carrier its uses rebound to. The pipeline uses it to carry
/// `derived`-pointer facts across the merge.
/// Topology-derived state shared across `webmerge` rounds. A round only
/// rewrites values — drops args, drops block params, inserts
/// non-terminator insts — so block succ/pred structure and the
/// inst→dest edge list are round-invariant. Fixpoint loops (`sameargs`,
/// `cparm`) build this once instead of paying O(E) per round.
pub struct WmCtx {
    cfg: cranelift_codegen::flowgraph::ControlFlowGraph,
    dom: cranelift_codegen::dominator_tree::DominatorTree,
    edges: FxHashMap<Block, Vec<(Inst, usize)>>,
    /// In a pointer/counter pair that step in lockstep, drop the
    /// pointer (`webmerge_ctx`'s candidate order). Set by `sameargs`,
    /// which runs after the loop transforms; `cparm` runs before them
    /// and keeps the pointer walk `bytescan`/`punroll` match.
    pub keep_count: bool,
}

impl WmCtx {
    pub fn new(func: &Function) -> Self {
        let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(func);
        let dom = cranelift_codegen::dominator_tree::DominatorTree::with_function(func, &cfg);
        let mut edges: FxHashMap<Block, Vec<(Inst, usize)>> = FxHashMap::default();
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                for (d, bc) in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    edges
                        .entry(bc.block(&func.dfg.value_lists))
                        .or_default()
                        .push((i, d));
                }
            }
        }
        WmCtx { cfg, dom, edges, keep_count: false }
    }

    /// Rebuild in place after structural edits — `compute` keeps the
    /// CSR/domtree backing arrays and `edges` keeps its table, so a
    /// fixpoint round reuses capacity instead of reallocating.
    pub fn refresh(&mut self, func: &Function) {
        self.cfg.compute(func);
        self.dom.compute(func, &self.cfg);
        self.edges.clear();
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                for (d, bc) in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    self.edges
                        .entry(bc.block(&func.dfg.value_lists))
                        .or_default()
                        .push((i, d));
                }
            }
        }
    }
}

/// `k`'s subtree set as `khash_m` values — the necessary-condition
/// index `webmerge`'s phase-D sibling probes filter on: `key_sub`
/// only fires between keys sharing a subtree.
fn subtree_hashes(
    k: &crate::proots::Key,
    hm: &mut crate::proots::KHash,
    seen: &mut FxHashSet<*const crate::proots::Key>,
    out: &mut FxHashSet<u64>,
) {
    use crate::proots::Key;
    if !seen.insert(k as *const Key) {
        return;
    }
    out.insert(crate::proots::khash_m(k, hm));
    match k {
        Key::A(_, b, _) => subtree_hashes(b, hm, seen, out),
        Key::N(_, _, args, _) => {
            for a in args.iter() {
                subtree_hashes(a, hm, seen, out);
            }
        }
        _ => {}
    }
}

pub fn webmerge(func: &mut Function) -> (usize, FxHashMap<Value, Value>) {
    let mut ctx = WmCtx::new(func);
    let (n, pmap, _) = webmerge_ctx(func, &mut ctx, None);
    (n, pmap)
}

/// Blocks a `webmerge_ctx` round can have changed the merge inputs of:
/// the merged blocks, every block they dominate (a dropped param or a
/// materialized carrier can only be *used* under dominator scoping),
/// and the immediate out-edge targets whose arg slots the global
/// `pmap` rewrite may have rewritten.
fn merge_dirty(ctx: &WmCtx, merged: &FxHashSet<Block>) -> FxHashSet<Block> {
    let mut d: FxHashSet<Block> = FxHashSet::default();
    let mut stack: Vec<Block> = merged.iter().copied().collect();
    while let Some(x) = stack.pop() {
        if d.insert(x) {
            stack.extend(ctx.dom.children(x));
        }
    }
    let region: Vec<Block> = d.iter().copied().collect();
    for x in region {
        for s in ctx.cfg.succ_iter(x) {
            d.insert(s);
        }
    }
    d
}

/// Following `pmap` from `w` reaches `p` (bounded: `pmap` is acyclic by
/// construction, so more steps than entries means a cycle).
fn resolves_to(pmap: &FxHashMap<Value, Value>, w: Value, p: Value) -> bool {
    let mut x = w;
    for _ in 0..=pmap.len() {
        if x == p {
            return true;
        }
        match pmap.get(&x) {
            Some(&c) => x = c,
            None => return false,
        }
    }
    true
}

/// `dirty`, when `Some`, restricts the scan to those blocks — used by
/// the fixpoint callers with `merge_dirty`. A merge at `b` rewrites
/// only values dominated by `b` (SSA scoping bounds every use of a
/// dropped param and of anything defined under `b`), plus arg slots on
/// edges leaving that region, so a block outside `dom(b) ∪
/// succs(dom(b))` sees identical inputs and would make identical
/// decisions. The third return element is the set of blocks that
/// actually merged this round — feed it to `merge_dirty`.
pub fn webmerge_ctx(
    func: &mut Function,
    ctx: &mut WmCtx,
    dirty: Option<&FxHashSet<Block>>,
) -> (usize, FxHashMap<Value, Value>, FxHashSet<Block>) {
    use crate::proots::Key;
    // Flat `edges × params` matrix: `m[e]` yields the row slice, so the
    // `m[e][ix]` indexing below reads exactly like the `Vec<Vec>` it
    // replaced — one allocation per matrix instead of one per edge.
    struct Mat<T> {
        stride: usize,
        v: Vec<T>,
    }
    impl<T> Mat<T> {
        fn rows(&self) -> std::slice::ChunksExact<'_, T> {
            self.v.chunks_exact(self.stride)
        }
    }
    impl<T> std::ops::Index<usize> for Mat<T> {
        type Output = [T];
        fn index(&self, e: usize) -> &[T] {
            &self.v[e * self.stride..(e + 1) * self.stride]
        }
    }
    // `var_os` reads /proc-level state per call — hoisted out of the
    // per-block loop (16k lookups per webmerge round otherwise). Every
    // clock read in this function only feeds these `wmprof` log lines,
    // so they're all gated on it.
    let wmprof = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::clifpeep", tracing::Level::INFO);
    let t0 = wmprof.then(std::time::Instant::now);
    let WmCtx { cfg, dom, edges, keep_count } = ctx;
    let keep_count = *keep_count;
    let wide = crate::pass_enabled("PLIRON_WM_WIDE");
    let dirty_opt = if pliron_cfg::env_set("PLIRON_WM_NODIRTY") {
        None
    } else {
        dirty
    };
    if let Some(d) = dirty_opt {
        if !d.iter().any(|&b| func.dfg.num_block_params(b) > 0) {
            return (0, FxHashMap::default(), FxHashSet::default());
        }
    }
    // One edge-fact scan feeds both the web normal forms and the
    // canonical-class proots — nothing mutates between them.
    let facts = pliron_cfg::asite!("wm::facts", || crate::proots::facts_cfg(func, cfg));
    let nf = pliron_cfg::asite!("wm::nf", || crate::proots::web_nf_facts(func, &facts));
    let t2 = wmprof.then(std::time::Instant::now);
    let canon = pliron_cfg::asite!("wm::canon", || crate::proots::canon_map_facts(&facts));
    let t3 = wmprof.then(std::time::Instant::now);
    if let (Some(t0), Some(t2), Some(t3)) = (t0, t2, t3) {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::clifpeep", "webmerge {}: web_nf {:?} canon {:?}",
                func.name,
                t2 - t0,
                t3 - t2
            )
        };
    }
    // Keys memoize across args — shared operand trees key once.
    // `RefCell` because `skey_of`/`pk_of` materialize lazily from inside
    // immutable borrows of the cell matrices.
    let memo = std::cell::RefCell::new(VMap::<crate::proots::Key>::default());
    let vhnmemo = std::cell::RefCell::new(VMap::<(u64, usize)>::default());
    let mut pmap: FxHashMap<Value, Value> = FxHashMap::default();
    let mut param_drops: Vec<Value> = vec![];
    // `param_drops` as a set: the scan asks membership per slot of every
    // block, and the list grows over the whole function.
    let mut drop_set: FxHashSet<Value> = FxHashSet::default();
    let mut drop_ixs: FxHashMap<(Inst, usize), Vec<usize>> = FxHashMap::default();
    let mut nblk = 0usize;
    let mut tkeys_sum = std::time::Duration::ZERO;
    let mut tblk_sum = std::time::Duration::ZERO;
    // (target block, class key, param to rebind) — emission happens after
    // the scan so `Value`s stay valid and insertions keep operand order.
    let mut inserts: Vec<(Block, Key, Value)> = vec![];
    let twloop = wmprof.then(std::time::Instant::now);
    let mut tpre_sum = std::time::Duration::ZERO;
    let wm_nodiffb = pliron_cfg::env_set("PLIRON_WM_NODIFFB");
    let wm_rel = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::clifpeep", tracing::Level::DEBUG);
    // `env::var_os` takes the process env lock per call — keep reads out
    // of the per-block loop (they showed up as ~15% of codegen samples).
    let no_phased = pliron_cfg::env_set("PLIRON_WM_NOPHASED");
    let no_phasec = pliron_cfg::env_set("PLIRON_WM_NOPHASEC");
    let no_phaseb = pliron_cfg::env_set("PLIRON_WM_NOPHASEB");
    let dirty = dirty_opt;
    // The per-block clocks only feed `wmprof` diagnostics — don't pay
    // two syscalls per block per round when it's off.
    let el = |t: Option<std::time::Instant>| t.map_or(std::time::Duration::ZERO, |t| t.elapsed());
    // Per-block matrices reused across iterations (and across rounds of
    // the calling fixpoint) — capacity persists, contents reset.
    let mut eargs = Mat { stride: 0, v: Vec::new() };
    let mut svh = Mat { stride: 0, v: Vec::new() };
    let mut okey = Mat { stride: 0, v: Vec::new() };
    let mut skc = Mat { stride: 0, v: Vec::new() };
    let mut pk = Mat { stride: 0, v: Vec::new() };
    let mut args_buf: Vec<BlockArg> = Vec::new();
    // Per-block / per-slot scratch reused across the loop — every
    // buffer is cleared at the point the block's processing would have
    // created it fresh, so contents never leak between blocks or slots.
    let mut ps: Vec<Value> = Vec::new();
    let mut rels: Vec<(Key, FxHashSet<usize>, FxHashSet<usize>)> = vec![];
    let mut candset: FxHashSet<usize> = FxHashSet::default();
    let _g_scan = pliron_cfg::asite_guard!("wm::scan");
    for (&b, es) in edges.iter() {
        let tb0 = wmprof.then(std::time::Instant::now);
        if dirty.is_some_and(|d| !d.contains(&b)) {
            tpre_sum += el(tb0);
            continue;
        }
        ps.clear();
        ps.extend_from_slice(func.dfg.block_params(b));
        if ps.is_empty() {
            tpre_sum += el(tb0);
            continue;
        }
        // An unreachable block has no entry edge: on a dead self-loop
        // `b(p): v = band p, K; jump b(v)` the only edge's key mentions
        // `p` itself, the slot looks uniform, and materializing it at
        // the head defines `p' = band p', K` — an instruction that uses
        // its own result (cranelift-codegen `Vec::extend_trusted`: a
        // later `mask01` then left a use of a removed definition).
        // Dominance, which `mat_ok` leans on, means nothing there.
        if !dom.is_reachable(b) {
            tpre_sum += el(tb0);
            continue;
        }
        // `diff_b` re-proves the same (x, y) pairs across oracle calls
        // and join paths — two-level memo: head-independent results
        // shared by every query, head-dependent ones per (pi, pj).
        // Scoped per target block: a chase node on *this* block's param
        // pairs is head-sensitive, so entries must not leak into the
        // next block's queries.
        let dbmemo = std::cell::RefCell::new(crate::indvars::DbMemo::default());
        // The `skc`/`pk`/`eargs` matrices below are edges × params —
        // ~50B/cell even while the `Key`s stay lazy, so a megafunction
        // block (thousands of wide params × thousands of preds) spills
        // to tens of GB and OOMs (stage1 `test::shuffle_tests`). The
        // widest joins are also the least valuable merges; skip them.
        if wmprof {
            let rss = std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| s.split_whitespace().nth(1).map(|x| x.to_string()))
                .unwrap_or_default();
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::clifpeep", "wmb {} {b} E={} P={} rss={}",
                    func.name,
                    es.len(),
                    ps.len(),
                    rss
                )
            };
        }
        if es.len().saturating_mul(ps.len()) > 4_000_000 {
            tpre_sum += el(tb0);
            continue;
        }
        tpre_sum += el(tb0);
        // Per-edge resolved args: `eargs[e][ix]` for `Value` args,
        // `svh[e][ix]` for their structural hash — pseudo-args
        // (`TryCallRet`/`TryCallExn`) are `None` in `eargs` but key as
        // `O`, so two slots fed the same pseudo-arg dedup via `P` while
        // the feeding inst in the key keeps distinct `try_call`s
        // distinct. Congruence keys themselves stay *lazy* — `skey_of`
        // materializes on demand: hashing the def-DAG directly via
        // `vhash` skips building ~10⁵-node `Key` trees for slots that
        // never merge (unrolled hash kernels reach ~877k nodes).
        let tkeys = wmprof.then(std::time::Instant::now);
        eargs.stride = ps.len();
        eargs.v.clear();
        eargs.v.reserve(es.len() * ps.len());
        svh.stride = ps.len();
        svh.v.clear();
        svh.v.reserve(es.len() * ps.len());
        // O-payload per pseudo-arg cell for `skey_of` to reconstruct.
        okey.stride = ps.len();
        okey.v.clear();
        okey.v.reserve(es.len() * ps.len());
        let mut arity_ok = true;
        for &(i, d) in es {
            args_buf.clear();
            args_buf.extend(
                func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[d]
                    .args(&func.dfg.value_lists),
            );
            let args = &*args_buf;
            if args.len() != ps.len() {
                arity_ok = false;
                break;
            }
            eargs.v.extend(
                args.iter()
                    .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v))),
            );
            // `(inst, tag, payload)` — same `BlockCall` arg is the same
            // value, anything else differs.
            svh.v.extend(args.iter().map(|a| match a {
                BlockArg::Value(v) => crate::proots::vhn(
                    func,
                    &nf,
                    &canon,
                    &mut vhnmemo.borrow_mut(),
                    func.dfg.resolve_aliases(*v),
                )
                .0,
                BlockArg::TryCallRet(x) => {
                    crate::proots::ohash((i.index() as u64) << 32 | 1 << 30 | *x as u64)
                }
                BlockArg::TryCallExn(x) => {
                    crate::proots::ohash((i.index() as u64) << 32 | 2 << 30 | *x as u64)
                }
            }));
            okey.v.extend(args.iter().map(|a| match a {
                BlockArg::Value(_) => None,
                BlockArg::TryCallRet(x) => {
                    Some((i.index() as u64) << 32 | 1 << 30 | *x as u64)
                }
                BlockArg::TryCallExn(x) => {
                    Some((i.index() as u64) << 32 | 2 << 30 | *x as u64)
                }
            }));
        }
        if !arity_ok {
            continue;
        }
        // `skey_of`/`pk_of`/`paramize` materialize `Key` trees ~`vnodes`
        // nodes deep per (edge, slot) cell — on megafunction operand
        // DAGs (stage1 `test::shuffle_tests`) that turns the lazy
        // matrices into tens of GB of keys. Cap the block's total arg
        // tree size; `vnodes` is memoized so the scan is cheap.
        let mut arg_nodes = 0usize;
        'cap: for r in eargs.rows() {
            for c in r {
                if let Some(v) = c {
                    arg_nodes = arg_nodes.saturating_add(
                        crate::proots::vhn(func, &nf, &canon, &mut vhnmemo.borrow_mut(), *v).1,
                    );
                    if arg_nodes > 2_000_000 {
                        break 'cap;
                    }
                }
            }
        }
        if arg_nodes > 2_000_000 {
            continue;
        }
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::clifpeep", tracing::Level::DEBUG)
        {
            for (ix, _) in ps.iter().enumerate() {
                let sz: Vec<usize> = eargs
                    .rows()
                    .map(|r| {
                        r[ix].map_or(1, |v| {
                            crate::proots::vhn(func, &nf, &canon, &mut vhnmemo.borrow_mut(), v).1
                        })
                    })
                    .collect();
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::clifpeep", "wmsz {b} slot{ix} {sz:?}")
                };
            }
        }
        // `pk[e][i]` — slot `i`'s key on edge `e`, paramized relative to
        // the block's slots (skip = i), computed lazily: most slots
        // either merge at phase A or are never a viable sibling, so an
        // eager `edges × slots` matrix of deep `Key` clones dominated
        // the pass on param-heavy blocks.
        let vmap: FxHashMap<Value, u32> =
            ps.iter().enumerate().map(|(i, &p)| (p, i as u32)).collect();
        // Keys stay lazy: `skey_of` materializes `skc[e][ix]` on demand
        // — the hash gates above decide most slots never need one.
        skc.stride = ps.len();
        skc.v.clear();
        skc.v.resize_with(es.len() * ps.len(), std::cell::OnceCell::new);
        let skc = &skc;
        let skey_of = |e: usize, ix: usize| -> &Key {
            skc[e][ix].get_or_init(|| match (eargs[e][ix], okey[e][ix]) {
                (Some(v), _) => pliron_cfg::asite!("wm::skey", || {
                    crate::proots::key_of(func, &nf, &canon, &mut memo.borrow_mut(), v)
                }),
                (None, Some(o)) => Key::O(o),
                (None, None) => unreachable!("non-value arg carries an O payload"),
            })
        };
        // `hmaps[e]`: arg hash → first slot index, for `paramize`'s
        // subtree probe — `vhash` is `khash_m`-equivalent by
        // construction, so probes on `Key` nodes hit. `hmemo` memoizes
        // per-node key hashes (`Rc` sharing → O(1) amortized). Built
        // lazily: an `E×P` hash table is a real cost on megablocks and
        // `paramize` is its only consumer.
        let hmemo = crate::proots::KHash::default();
        let hmaps: std::cell::OnceCell<Vec<FxHashMap<u64, u32>>> = std::cell::OnceCell::new();
        // Each cell carries the key's hash alongside — the scan
        // compares keys `O(slots × edges)` times and a failed
        // structural `==` on a 10⁴-node key costs as much as computing
        // the hash once, so comparisons go through `pkh` first.
        let hmemo = std::cell::RefCell::new(hmemo);
        pk.stride = ps.len();
        pk.v.clear();
        pk.v.resize_with(es.len() * ps.len(), std::cell::OnceCell::new);
        let pk = &pk;
        // A materialized cell costs a `paramize`+hash over the arg's
        // def-DAG — bound the per-block matrix so a megablock's scan
        // can't go quadratic. Past the cap, cells degrade to a
        // sentinel `O` key whose per-(e,i) payload can never equal a
        // real key — misses merges, never invents them.
        const PK_CELL_CAP: usize = 250_000;
        let pkcells = std::cell::Cell::new(0usize);
        let pkm = |e: usize, i: usize| -> &(Key, u64) {
            pk[e][i].get_or_init(|| {
                if pkcells.get() >= PK_CELL_CAP {
                    let s = u64::MAX - (((e as u64) << 32) | i as u64);
                    return (Key::O(s), crate::proots::ohash(s));
                }
                pkcells.set(pkcells.get() + 1);
                let mut hm = hmemo.borrow_mut();
                let slotk = |j: usize| -> &Key { skey_of(e, j) };
                let k = pliron_cfg::asite!("wm::paramz", || {
                    crate::proots::paramize(
                        skey_of(e, i),
                        ps.len(),
                        &slotk,
                        &ps,
                        i,
                        &hmaps.get_or_init(|| {
                            svh.rows()
                                .map(|row| {
                                    let mut m = FxHashMap::default();
                                    for (i, &h) in row.iter().enumerate() {
                                        m.entry(h).or_insert(i as u32);
                                    }
                                    m
                                })
                                .collect()
                        })[e],
                        &vmap,
                        &mut hm,
                    )
                });
                let h = crate::proots::khash_m(&k, &mut hm);
                (k, h)
            })
        };
        let pk_of = |e: usize, i: usize| -> &Key { &pkm(e, i).0 };
        let pkh = |e: usize, i: usize| pkm(e, i).1;
        // Slot -> merge key pending materialization in this block. Phase-A
        // keys are `P`-free; phase-B candidates keep `P` leaves until
        // `resolve_p` inlines them.
        let mut pend: FxHashMap<usize, Key> = FxHashMap::default();
        let mut cands: Vec<(usize, Key)> = vec![];
        // `key_sub` only proves a relation between keys sharing a
        // subtree — every success branch anchors on `a == x`,
        // `bx == by`, or `c == c2` — so a sibling whose probe-edge key
        // shares no subtree hash with the target's can never fire it.
        // Index subtree hashes per probe edge lazily: O(slots×keysize)
        // once, instead of slots² oracle probes on wide loop headers.
        let mut edge_submap: FxHashMap<
            usize,
            (FxHashMap<u64, Vec<usize>>, Vec<FxHashSet<u64>>, Vec<usize>),
        > = FxHashMap::default();
        // Phase D's diff-seeded probes only pay on loop headers (a
        // deferring edge must reach back into the head's dominance
        // region). Loop-invariant — once per block, not per slot.
        let is_header = !no_phased
            && es.iter().any(|&(i, _)| {
                func.layout
                    .inst_block(i)
                    .is_some_and(|eb| dom.try_dominates(b, eb, &func.layout))
            });
        // Shared `diff_b` probe budget for the block's phase-D oracle,
        // dealt out per slot. `diff_b` chases cost tens of µs each and
        // a slot scans O(slots) siblings for a mate, so a flat
        // per-slot cap is still O(slots² × chase) — ~90k chases and
        // seconds per webmerge round on ~1000-param headers (regex's
        // `c_bounded` dispatch join). Sharing a fixed block budget
        // keeps small headers at the original 96 probes while wide
        // ones degrade evenly to a few probes per slot; an exhausted
        // budget only means "unproven" (no merge), never a wrong merge.
        const DIFF_B_BLOCK_FUEL: usize = 4096;
        let dfuel_cap = (DIFF_B_BLOCK_FUEL / ps.len().max(1)).clamp(2, 96) as i32;
        let tblk = wmprof.then(std::time::Instant::now);
        let dkeys = tblk.and_then(|e| tkeys.map(|s| e - s)).unwrap_or_default();
        nblk += 1;
        tkeys_sum += dkeys;
        if wmprof && dkeys.as_micros() > 200 {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::clifpeep", "webmerge {} {b}: {} slots {} edges keying {:?}",
                    func.name,
                    ps.len(),
                    es.len(),
                    dkeys
                )
            };
        }

        for (ix, &p) in ps.iter().enumerate() {
            if pmap.contains_key(&p) {
                continue;
            }
            // `seed` — the first edge establishing the class hash;
            // hashes gate so structural `==` (and key materialization)
            // only runs when hashes actually agree.
            let mut seed: Option<usize> = None;
            let mut member: Option<Value> = None;
            let mut uniform = false;
            for (e, _) in es.iter().enumerate() {
                let Some(v) = eargs[e][ix] else {
                    uniform = false;
                    break;
                };
                // A self-edge echoing the param preserves whatever the
                // other edges supplied — it can't break uniformity.
                if v == p {
                    continue;
                }
                match seed {
                    None => {
                        seed = Some(e);
                        uniform = true;
                    }
                    Some(se) if svh[se][ix] != svh[e][ix] || skey_of(se, ix) != skey_of(e, ix) => {
                        uniform = false;
                        break;
                    }
                    _ => {}
                }
                // Reuse beats re-materialization: an edge arg already
                // defined above `b`'s head is a free carrier.
                if member.is_none() && dominates_entry(func, &dom, v, b) {
                    member = Some(v);
                }
            }
            if let Some(se) = seed.filter(|_| uniform) {
                if pliron_cfg::bisect_limit().is_some()
                    && !pliron_cfg::bisect_in("wmA", &format!("{b} slot{ix} p{p}"))
                {
                    continue;
                }
                let key = skey_of(se, ix);
                match member {
                    // A carrier that already resolves back to `p` through
                    // earlier merges would close a cycle in `pmap`, and
                    // every walk of it (phase C's `leaf`, the alias
                    // rewrite) would spin forever (fuzz seed 30177 hung
                    // the compile).
                    Some(w) if resolves_to(&pmap, w, p) => continue,
                    Some(w) => {
                        pmap.insert(p, w);
                    }
                    None => {
                        // No member reaches `b`'s head — only mergeable
                        // when the class's shape can be rebuilt there.
                        if !mat_ok(func, &dom, b, key, &ps) {
                            continue;
                        }
                        pend.insert(ix, key.clone());
                        inserts.push((b, key.clone(), p));
                    }
                }
                param_drops.push(p);
                drop_set.insert(p);
                for e in 0..es.len() {
                    drop_ixs.entry((es[e].0, es[e].1)).or_default().push(ix);
                }
                continue;
            }
            if no_phaseb {
                continue;
            }
            // Huge keys can still merge at phase A (identical trees
            // hash-compare fine), but nothing relational pays: every
            // cell a probe touches costs an O(size) `paramize`/hash/
            // walk, and a `P`-leafed tree 10⁵ nodes deep is never a
            // mergeable slot. `vnodes` counts the *would-be* key —
            // capped traversal over the def-DAG, no key built.
            const REL_PROBES_CAP: usize = 2048;
            if !(0..es.len()).all(|e| {
                eargs[e][ix].is_none_or(|v| {
                    crate::proots::vhn(func, &nf, &canon, &mut vhnmemo.borrow_mut(), v).1
                        <= REL_PROBES_CAP
                })
            }) {
                continue;
            }
            // Phase B — sibling-slot congruence: `p_j` drops when every
            // edge's slot-j arg keys to one tree over `P(i)` leaves —
            // `p_j = f(p_i)` at the head, uniformly across edges. This
            // subsumes affparm/relparm (`p_j = p_i ± B`) and covers
            // arbitrary pure `f`, multi-slot trees (`f(p_i, p_k)`), and
            // plain param dedup (`p_j ≡ p_i`).
            if ps.len() < 2 {
                continue;
            }
            let mut rel: Option<(usize, &Key)> = None;
            let mut uni = true;
            for (e, _) in es.iter().enumerate() {
                let rk = pk_of(e, ix);
                match rel {
                    None => rel = Some((e, rk)),
                    Some((se, t)) if pkh(se, ix) != pkh(e, ix) || t != rk => {
                        uni = false;
                        break;
                    }
                    _ => {}
                }
            }
            if uni
                && let Some((_, rk)) = rel
                && has_p(rk)
                && (pliron_cfg::bisect_limit().is_none()
                    || pliron_cfg::bisect_in("wmB", &format!("{b} slot{ix} p{}", ps[ix])))
            {
                cands.push((ix, rk.clone()));
                continue;
            }
            // Phase D — deferral-tolerant relational merging, subsuming
            // relparm's loop-invariant-gap case. `p_j = R(slots)` holds
            // when every edge either supplies an `R`-shaped arg or is a
            // recurrence step preserving `R`: `arg_j = p_j + o_j` with
            // each slot `i` referenced by `R` fed `arg_i = p_i + o_i`
            // and `Σ slope_i·o_i = o_j` (the relation shifts by exactly
            // its total slope). Seeds come two ways: a uniform `R`
            // among non-self-step edges, or `key_sub` proving
            // `arg_j = arg_i - D` uniformly — the latter is `isub(P(i),
            // D)`, catching diffs established through rewrite chains
            // (`y0 + (x - d)` et al) a literal match misses.
            if no_phased {
                continue;
            }
            let kjs: Vec<&Key> = es.iter().enumerate().map(|(e, _)| pk_of(e, ix)).collect();
            let selfstep = |k: &Key| {
                // A `p_j + o` self-step (`Q(ix)` base — the param's old
                // value) can only defer — it can never seed `R` (the
                // `Q(ix)` leaf would resolve cyclically).
                matches!(crate::proots::peel_off(k).0, Key::Q(x) if *x == ix as u32)
            };
            // Does edge `e` defer under hypothesis `r`? Either it
            // supplies `r` verbatim, or it is a preserving step:
            // `arg_j = p_j + o_j` while every slot `i` in `r`'s
            // reference set steps `arg_i = p_i + o_i` with
            // `Σ slope_i·o_i = o_j`.
            // Slot `k` carries `p_k` through edge `e` unchanged —
            // `arg_k`'s key peels to `Q(k)` with no step.
            let echoes = |e: usize, k: u32| -> bool {
                matches!(
                    crate::proots::peel_off(pk_of(e, k as usize)),
                    (Key::Q(x), 0) if *x == k
                )
            };
            let defers = |e: usize, r: &Key, rh: u64, proven: &FxHashSet<usize>, heads: &FxHashSet<usize>| -> bool {
                let kj = &kjs[e];
                let dbg = |v: bool| {
                    if wm_rel {
                        tracing::info!(target: "pliron::clifpeep", "wmd {b} slot{ix} e{e} arg={:?} kj={kj:?} r={r:?} -> {v}", eargs[e][ix]);
                    }
                    v
                };
                if (pkh(e, ix) == rh && **kj == *r) || proven.contains(&e) {
                    // The edge was shown to supply `r` — but a `Q(k)`
                    // leaf inside `r` bound `p_k` as the edge source
                    // read it, and materialization replays it as the
                    // incoming `arg_k`. Sound only when every `Q` slot
                    // echoes through the edge.
                    return dbg(crate::proots::qset(r)
                        .iter()
                        .all(|&k| echoes(e, k)));
                }
                if heads.contains(&e) {
                    // `Head`: `arg_i - arg_j = p_i - p_j` — the head
                    // pair's own diff carried through — so the edge
                    // supplies `arg_j = arg_i ∓ D` with `D` evaluated
                    // at the OLD head slots. Materialization replays
                    // `D` against the incoming args; equal only when
                    // every slot `D` references either echoes or steps
                    // under a cancelling affine term (`Σ slope_k·o_k
                    // = 0`).
                    let Key::N(_, _, rargs, _) = r else {
                        return dbg(false);
                    };
                    let d = &rargs[1];
                    let mut sum = 0i64;
                    for &k in &crate::proots::pset(d) {
                        let (bk, ok) = crate::proots::peel_off(pk_of(e, k as usize));
                        if !matches!(bk, Key::Q(x) if *x == k) {
                            return dbg(false);
                        }
                        if ok == 0 {
                            continue;
                        }
                        let Some(s) = crate::proots::slope(d, k) else {
                            return dbg(false);
                        };
                        sum += s * ok;
                    }
                    return dbg(sum == 0);
                }
                let (bj, oj) = crate::proots::peel_off(kj);
                if !matches!(bj, Key::Q(x) if *x == ix as u32) {
                    return dbg(false);
                }
                let mut sum = 0i64;
                for &i in &crate::proots::pset(r) {
                    let (bi, oi) = crate::proots::peel_off(pk_of(e, i as usize));
                    let Some(s) = crate::proots::slope(r, i) else {
                        return dbg(false);
                    };
                    if !matches!(bi, Key::Q(x) if *x == i) {
                        return dbg(false);
                    }
                    sum += s * oi;
                }
                dbg(sum == oj)
            };
            // (1) Uniform `R` among non-self-step edges.
            let mut seed: Option<usize> = None;
            let mut ok = true;
            for (e, kj) in kjs.iter().enumerate() {
                if selfstep(kj) {
                    continue;
                }
                match seed {
                    None => seed = Some(e),
                    Some(se) if pkh(se, ix) != pkh(e, ix) || *kjs[se] != **kj => {
                        ok = false;
                        break;
                    }
                    _ => {}
                }
            }
            // A seed with no `P`/`Q` leaves is a uniform absolute class —
            // phase A already judged it — so it can't seed a relation.
            // Each candidate carries the edges its oracle *proved*: for a
            // diff-seeded rel those edges satisfy `arg_i - arg_j = D`
            // without `arg_j` being textually `isub`-shaped, so `defers`
            // can't re-derive them from `kj` alone.
            let khash = |k: &Key| crate::proots::khash_m(k, &mut hmemo.borrow_mut());
            rels.clear();
            if ok
                && let Some(se) = seed
                && has_p(kjs[se])
            {
                rels.push((
                    kjs[se].clone(),
                    kjs.iter()
                        .enumerate()
                        .filter(|(e, k)| pkh(*e, ix) == pkh(se, ix) && ***k == *kjs[se])
                        .map(|(e, _)| e)
                        .collect(),
                    FxHashSet::default(),
                ));
            }
            // (2) Diff-seeded: `arg_j = arg_i ∓ D` uniformly per sibling
            // slot `i` over non-self-step edges — `isub(P(i), D)` /
            // `iadd(P(i), D)`. Two oracles, tried per slot: `key_sub`
            // on the paramized keys (its diffs may themselves reference
            // slots via `P`), then `diff_b` on the raw values — whose
            // param-pair chase proves diffs across whole chains of
            // echoing predecessors (tokenize's `pos = cur - base`).
            // The diff-seeded path only pays on loop headers — a
            // deferring edge must reach back into the head's dominance
            // region anyway — and the `O(slots × edges)` oracle probes
            // are too hot to run on every non-loop block. `is_header`
            // is loop-invariant; computing it per slot was an
            // `O(slots × edges)` dom-query tax on wide headers.
            if !rels
                .iter()
                .any(|(r, pr, hd)| (0..es.len()).all(|e| defers(e, r, khash(r), pr, hd)))
                && is_header
                && func.dfg.value_type(ps[ix]).is_int()
            {
                let ty = func.dfg.value_type(ps[ix]);
                let mk = |i: usize, op: Opcode, d: Key| {
                    Key::N(
                        op,
                        ty,
                        std::rc::Rc::from([Key::P(i as u32), d]),
                        crate::proots::tag::BIN,
                    )
                };
                // `oracle(e, kj, i)` is tri-state: `Some(Some(r))` proves
                // edge `e` supplies `r`; `Some(None)` is a deferring step
                // (`defers` re-verifies structurally); `None` means slot
                // `i` can't explain edge `e` at all. `dfuel_cap` is the
                // slot's share of the block's `diff_b` budget — most
                // viable mates sit early in the candidate order.
                let dfuel = std::cell::Cell::<i32>::new(dfuel_cap);
                let oracle = |e: usize, kj: &Key, i: usize| -> Option<Option<Key>> {
                    // `key_sub`'s algebraic probes each pay a structural
                    // `==` — on 10⁴-node expression keys that's the
                    // pass's dominant cost, and a diff needing keys that
                    // big is never a relation worth materializing.
                    const REL_KEY_CAP: usize = 512;
                    // Check the *raw* sizes first: `pk_of` materializes
                    // the paramized key, an O(size) walk that a cap on
                    // the result can't preempt.
                    let vwithin = |v: Option<Value>| {
                        v.is_some_and(|v| {
                            crate::proots::vhn(func, &nf, &canon, &mut vhnmemo.borrow_mut(), v).1
                                <= REL_KEY_CAP
                        })
                    };
                    if vwithin(eargs[e][i]) && vwithin(eargs[e][ix]) {
                        let ki = pk_of(e, i);
                        let d = if crate::proots::within(ki, REL_KEY_CAP)
                            && crate::proots::within(kj, REL_KEY_CAP)
                        {
                            let mut hm = hmemo.borrow_mut();
                            pliron_cfg::asite!("wm::keysub", || {
                                crate::proots::key_sub_h(ki, kj, ty, 8, &mut hm)
                                    .map(|d| mk(i, Opcode::Isub, d))
                                    .or_else(|| {
                                        crate::proots::key_sub_h(kj, ki, ty, 8, &mut hm)
                                            .map(|d| mk(i, Opcode::Iadd, d))
                                    })
                            })
                        } else {
                            None
                        };
                        if let Some(d) = d {
                            return Some(Some(d));
                        }
                    }
                    // `diff_b`'s param-pair chase reaches where keys
                    // can't: args that are params of the same
                    // predecessor, diffed through *that* block's
                    // in-edges (tokenize's `pos = cur - base` web).
                    // Calling it on arbitrary value pairs is a
                    // quadratic-with-fanout oracle — far too hot for
                    // this inner loop, so it runs only on the
                    // same-block-param shape.
                    if wm_nodiffb {
                        return None;
                    }
                    let (Some(ai), Some(aj)) = (eargs[e][i], eargs[e][ix]) else {
                        return None;
                    };
                    if !matches!(
                        (func.dfg.value_def(ai), func.dfg.value_def(aj)),
                        (ValueDef::Param(q1, _), ValueDef::Param(q2, _))
                            if q1 == q2
                    ) {
                        return None;
                    }
                    if dfuel.get() <= 0 {
                        return None;
                    }
                    dfuel.set(dfuel.get() - 1);
                    match pliron_cfg::asite!("wm::diffb", || {
                        crate::indvars::diff_b(
                            func,
                            &cfg,
                            ps[i],
                            ps[ix],
                            ai,
                            aj,
                            8,
                            &mut *dbmemo.borrow_mut(),
                            wm_rel && pliron_cfg::tracing_on(),
                        )
                    }) {
                        Some(crate::indvars::Diff::Lit(bv)) => {
                            // A bound that is itself a param of `b`
                            // was read at the edge source — `Q(k)`,
                            // not `P(k)` — so deferral accounts for
                            // slot `k` stepping.
                            let d = match ps.iter().position(|&p| p == bv) {
                                Some(k) => Key::Q(k as u32),
                                None => Key::V(bv),
                            };
                            Some(Some(mk(i, Opcode::Isub, d)))
                        }
                        // `Head` — this edge preserves the pair's own
                        // diff (echoed or uniformly stepped params) —
                        // `defers` verifies it.
                        Some(crate::indvars::Diff::Head) => Some(None),
                        _ => None,
                    }
                };
                // Only siblings that work on the first non-self-step
                // edge can hold on all of them — probe that edge per
                // slot before paying `O(edges)` scans, so the loop
                // costs `O(slots)` + `viable × edges`, not
                // `slots² × edges`.
                let e0 = match (0..es.len()).find(|&e| !selfstep(&kjs[e])) {
                    Some(e0) => e0,
                    None => continue,
                };
                let _g_sh = pliron_cfg::asite_guard!("wm::subhash");
                let (submap, subsets, zeros) = edge_submap.entry(e0).or_insert_with(|| {
                    let mut submap: FxHashMap<u64, Vec<usize>> = FxHashMap::default();
                    let mut subsets: Vec<FxHashSet<u64>> = Vec::with_capacity(ps.len());
                    let mut zeros: Vec<usize> = vec![];
                    for i in 0..ps.len() {
                        let (k, _) = pkm(e0, i);
                        if matches!(k, Key::K(_, 0)) {
                            zeros.push(i);
                        }
                        let mut s = FxHashSet::default();
                        subtree_hashes(
                            k,
                            &mut hmemo.borrow_mut(),
                            &mut FxHashSet::default(),
                            &mut s,
                        );
                        for &h in &s {
                            submap.entry(h).or_default().push(i);
                        }
                        subsets.push(s);
                    }
                    (submap, subsets, zeros)
                });
                candset.clear();
                candset.extend(zeros.iter().copied());
                for &h in &subsets[ix] {
                    if let Some(v) = submap.get(&h) {
                        candset.extend(v.iter().copied());
                    }
                }
                let target_zero = matches!(kjs[e0], Key::K(_, 0));
                for i in 0..ps.len() {
                    if i == ix || func.dfg.value_type(ps[i]) != ty {
                        continue;
                    }
                    // `key_sub` needs a shared subtree or a literal-0
                    // key; `diff_b`'s same-pred param pair is the only
                    // tree-free oracle path — mirror its gate cheaply.
                    if !target_zero && !candset.contains(&i) {
                        let diffable = matches!(
                            (eargs[e0][i], eargs[e0][ix]),
                            (Some(ai), Some(aj))
                                if matches!(
                                    (
                                        func.dfg.value_def(ai),
                                        func.dfg.value_def(aj)
                                    ),
                                    (
                                        ValueDef::Param(q1, _),
                                        ValueDef::Param(q2, _)
                                    ) if q1 == q2
                                )
                        );
                        if !diffable {
                            continue;
                        }
                    }
                    if oracle(e0, &kjs[e0], i).is_none() {
                        continue;
                    }
                    let mut rel: Option<Key> = None;
                    let mut proven: FxHashSet<usize> = FxHashSet::default();
                    let mut heads: FxHashSet<usize> = FxHashSet::default();
                    let mut uni_ok = true;
                    for (e, kj) in kjs.iter().enumerate() {
                        if selfstep(kj) {
                            continue;
                        }
                        let Some(r) = oracle(e, kj, i) else {
                            uni_ok = false;
                            break;
                        };
                        // Oracle-deferred (`Head`): the chase proved
                        // this edge preserves the pair invariant even
                        // when `kj` isn't structurally `Q(ix)`-based —
                        // `defers` still verifies `D`'s slots echo.
                        let Some(r) = r else {
                            heads.insert(e);
                            continue;
                        };
                        match &rel {
                            None => rel = Some(r),
                            Some(t) if *t == r => {}
                            _ => {
                                uni_ok = false;
                                break;
                            }
                        }
                        proven.insert(e);
                    }
                    if uni_ok && let Some(r) = rel {
                        rels.push((r, proven, heads));
                    }
                }
            }
            for (rk, pr, hd) in rels.drain(..) {
                let hold = has_p(&rk) && (0..es.len()).all(|e| defers(e, &rk, khash(&rk), &pr, &hd));
                if wm_rel {
                    if pliron_cfg::tracing_on() {
                        tracing::info!(target: "pliron::clifpeep", "webmerge-rel {b} slot{ix} cand {rk:?} hold={hold}")
                    };
                }
                if hold
                    && (pliron_cfg::bisect_limit().is_none()
                        || pliron_cfg::bisect_in("wmD", &format!("{b} slot{ix} p{}", ps[ix])))
                {
                    cands.push((ix, rk));
                    break;
                }
            }
        }

        // Resolve phase-B candidates now that every slot's fate in `b`
        // is known: `P(i)` inlines the carrier value (member merge), the
        // slot's own pending key (recursive via `pend`), or the surviving
        // param itself. Seed `pend` with the raw `P`-keys *first* —
        // otherwise `p0 = f(p1)` / `p1 = g(p0)` resolves `P(1)` as a
        // surviving param and the emitted tree dangles off the dropped
        // `p1`; with seeds in place the shared `stack` catches the cycle
        // and both resolve to `None`.
        if wmprof {
            let d = el(tblk);
            if d.as_micros() > 200 {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::clifpeep", "webmerge {} {b}: {} slots {} edges ixl {:?}",
                        func.name,
                        ps.len(),
                        es.len(),
                        d
                    )
                };
            }
        }
        // A pointer and a counter that step in lockstep each explain the
        // other (`p = c + base`, `c = p - base`); the cycle check below
        // lets the first of such a pair survive and drops the second.
        // Keep the counter: a slot some edge seeds with a constant goes
        // first. `base + c` folds into the load's address mode,
        // `cmpcancel` turns the exit test into `c + 1 != len`, and the
        // count is ready at every exit — LLVM's shape for
        // `iter().take_while(..).count()` (pulldown-cmark's `scan_ch`,
        // `tests/parity/closing.rs`). Retiring the counter instead left
        // `p - base` to compute for each exit and a cursor copy at
        // entry: three more instructions per run of a loop that
        // typically makes one or two trips. Only in `sameargs`
        // (`PLIRON_WM_KEEPCOUNT=0` off): the early `cparm` rounds keep
        // the pointer, which `bytescan` and `punroll` read (escape's
        // `position` over a byte table lost its 16-byte scan otherwise:
        // pulldown-cmark +4% instructions).
        // A slot that is a narrower sibling extended (`p_j = uextend
        // p_i`) is kept, and the narrow one becomes `ireduce p_j`
        // (`PLIRON_WM_WIDE=0` off). Both hold: the reduction of an
        // extension is the value. Dropping the wide slot leaves an
        // extension at the head of the block — of a block param, which
        // the backend cannot know to be extended already, so a `mov w,
        // w` on every entry; `ireduce` is no instruction. regex's
        // `follow_epsilons` carries its instruction pointer as `u32`
        // and indexes with it: once the loop had one latch
        // (`PLIRON_LOOPROT_MERGE`), the header received both forms from
        // it, kept the `u32`, and re-extended it on each of 439k trips.
        if wide {
            for c in 0..cands.len() {
                let (j, i) = match &cands[c].1 {
                    crate::proots::Key::N(Opcode::Uextend | Opcode::Sextend, _, args, _) => match &args[..] {
                        [crate::proots::Key::P(i)] => (cands[c].0, *i as usize),
                        _ => continue,
                    },
                    _ => continue,
                };
                let (ti, tj) = (func.dfg.value_type(ps[i]), func.dfg.value_type(ps[j]));
                if i == j
                    || !ti.is_int()
                    || !tj.is_int()
                    || ti.bits() >= tj.bits()
                    || pmap.contains_key(&ps[i])
                    || pend.contains_key(&i)
                    || drop_set.contains(&ps[i])
                    || cands.iter().any(|&(x, _)| x == i)
                {
                    continue;
                }
                cands[c] = (
                    i,
                    crate::proots::Key::N(
                        Opcode::Ireduce,
                        ti,
                        std::rc::Rc::from(vec![crate::proots::Key::P(j as u32)]),
                        crate::proots::tag::UNARY,
                    ),
                );
            }
        }
        if keep_count && cands.len() > 1 {
            cands.sort_by_key(|&(ix, _)| {
                !(0..es.len()).any(|e| matches!(skey_of(e, ix), crate::proots::Key::K(..)))
            });
        }
        for &(ix, ref rk) in &cands {
            pend.insert(ix, rk.clone());
        }
        for (ix, rk) in cands {
            let p = ps[ix];
            if pmap.contains_key(&p) || drop_set.contains(&p) {
                continue;
            }
            let resolved = crate::proots::resolve_p(
                &rk,
                &mut |i, stack| resolve_slot(i, stack, &ps, &pmap, &pend),
                &mut Vec::new(),
            );
            let Some(k2) = resolved else {
                pend.remove(&ix);
                continue;
            };
            if !mat_ok(func, &dom, b, &k2, &ps) {
                pend.remove(&ix);
                continue;
            }
            if wm_rel {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::clifpeep", "webmerge-rel {:?} slot{} {:?}", b, ix, k2)
                };
            }
            pend.insert(ix, k2.clone());
            inserts.push((b, k2, p));
            param_drops.push(p);
            drop_set.insert(p);
            for e in 0..es.len() {
                drop_ixs.entry((es[e].0, es[e].1)).or_default().push(ix);
            }
        }

        let dblk = el(tblk);
        tblk_sum += dblk;
        if wmprof && dblk.as_micros() > 200 {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::clifpeep", "webmerge {} {b}: {} slots {} edges scan {:?}",
                    func.name,
                    ps.len(),
                    es.len(),
                    dblk
                )
            };
        }
        // Phase C — coinductive bisimulation over the surviving params
        // (phimerge, lifted into key space): hypothesize same-type
        // params equivalent, then refine classes by each slot's
        // per-edge key signature with `V` leaves normalized through the
        // partition. A stable multi-member class is a bisimulation —
        // its members are interchangeable on every edge — so all but
        // the leader drop. Unlike phase B's structural `P` matching this
        // closes over self-reference: `(p_i, p_j)` carried identically
        // on the back-edge merge even when no syntactic relation holds.
        if no_phasec {
            continue;
        }
        let tphasec = wmprof.then(std::time::Instant::now);
        // Survivors, capped by key size: `key_rep` rebuilds a whole
        // signature tree per (slot, edge, round), so slots carrying
        // 10⁴-node expression keys make refinement quadratic-by-
        // allocation. Coinductive pairs in real code are tiny (`P(i)`,
        // `V` refs, small steps) — a giant key is never worth refining.
        const BISIM_KEY_CAP: usize = 256;
        let surv: Vec<usize> = (0..ps.len())
            .filter(|&i| {
                !pmap.contains_key(&ps[i])
                    && !drop_set.contains(&ps[i])
                    && (0..es.len()).all(|e| {
                        eargs[e][i].is_some_and(|v| {
                            crate::proots::vhn(func, &nf, &canon, &mut vhnmemo.borrow_mut(), v).1
                                <= BISIM_KEY_CAP
                        })
                    })
            })
            .collect();
        if surv.len() >= 2 {
            let tbis = wmprof.then(std::time::Instant::now);
            // Initial partition: one class per value type.
            // `surv` is ascending, so the first member seen of a class is
            // its least index, the leader.
            let mut cls: FxHashMap<usize, usize> = FxHashMap::default();
            let mut first_of_ty: FxHashMap<cranelift_codegen::ir::Type, usize> =
                FxHashMap::default();
            for &i in &surv {
                let ty = func.dfg.value_type(ps[i]);
                let leader = *first_of_ty.entry(ty).or_insert(i);
                cls.insert(i, leader);
            }
            let mut rounds = 0;
            loop {
                rounds += 1;
                let leaf = |w: Value| -> Value {
                    let mut w = w;
                    let mut steps = 0;
                    while let Some(&c) = pmap.get(&w) {
                        w = c;
                        steps += 1;
                        debug_assert!(steps <= pmap.len(), "pmap cycle");
                        if steps > pmap.len() {
                            break;
                        }
                    }
                    vmap.get(&w)
                        .and_then(|&i| cls.get(&(i as usize)))
                        .map(|&l| ps[l])
                        .unwrap_or(w)
                };
                // Refinement only splits classes (signatures equal under
                // a finer partition are equal under the coarser one), so
                // a singleton class stays one and no other slot can join
                // it: only members of larger classes need signatures.
                let mut csize: FxHashMap<usize, u32> = FxHashMap::default();
                for &l in cls.values() {
                    *csize.entry(l).or_default() += 1;
                }
                let active: Vec<usize> =
                    surv.iter().copied().filter(|i| csize[&cls[i]] >= 2).collect();
                if active.is_empty() {
                    break;
                }
                let is_p = |w: Value| vmap.contains_key(&w);
                let sigs: FxHashMap<usize, Vec<Key>> = active
                    .iter()
                    .map(|&i| {
                        (
                            i,
                            (0..es.len())
                                .map(|e| crate::proots::key_rep(skey_of(e, i), &is_p, &leaf))
                                .collect(),
                        )
                    })
                    .collect();
                let mut next: FxHashMap<usize, usize> = cls.clone();
                let mut first_of: FxHashMap<(cranelift_codegen::ir::Type, &Vec<Key>), usize> =
                    FxHashMap::default();
                for &i in &active {
                    let ty = func.dfg.value_type(ps[i]);
                    let leader = *first_of.entry((ty, &sigs[&i])).or_insert(i);
                    next.insert(i, leader);
                }
                if next == cls {
                    break;
                }
                cls = next;
            }
            if tbis.is_some_and(|t| t.elapsed().as_micros() > 200) {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::clifpeep", "webmerge {} {b}: bisim surv={} E={} rounds={} {:?}",
                        func.name,
                        surv.len(),
                        es.len(),
                        rounds,
                        tbis.unwrap().elapsed()
                    )
                };
            }
            // Stable partition: non-leader members drop to their leader.
            for &i in &surv {
                let l = cls[&i];
                if l == i {
                    continue;
                }
                if pliron_cfg::bisect_limit().is_some()
                    && !pliron_cfg::bisect_in("wmC", &format!("{b} slot{i} p{}", ps[i]))
                {
                    continue;
                }
                pmap.insert(ps[i], ps[l]);
                param_drops.push(ps[i]);
                drop_set.insert(ps[i]);
                for e in 0..es.len() {
                    drop_ixs.entry((es[e].0, es[e].1)).or_default().push(i);
                }
            }
        }
        if tphasec.is_some_and(|t| t.elapsed().as_micros() > 200) {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::clifpeep", "webmerge {} {b}: phaseC P={} E={} {:?}",
                    func.name,
                    ps.len(),
                    es.len(),
                    tphasec.unwrap().elapsed()
                )
            };
        }
    }
    if param_drops.is_empty() {
        return (0, pmap, FxHashSet::default());
    }
    let tprep = wmprof.then(std::time::Instant::now);
    // Materialize each non-member class at its block's head, operands
    // before users, then insert the run before the original first inst.
    let mut orders: FxHashMap<Block, Vec<Inst>> = FxHashMap::default();
    let mut failed = FxHashSet::<Value>::default();
    for (b, key, p) in inserts {
        let mut order = vec![];
        if let Some(v) = emit_key(func, &mut order, &key) {
            pmap.insert(p, v);
            orders.entry(b).or_default().extend(order);
        } else {
            // Emission failed despite `mat_ok` — un-commit the drop so
            // the param keeps its slots and uses instead of dangling.
            failed.insert(p);
        }
    }
    if !failed.is_empty() {
        param_drops.retain(|p| !failed.contains(p));
        drop_ixs.retain(|(i, d), ixs| {
            let b = func.dfg.insts[*i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[*d]
                .block(&func.dfg.value_lists);
            let ps = func.dfg.block_params(b);
            ixs.retain(|&ix| !failed.contains(&ps[ix]));
            !ixs.is_empty()
        });
    }
    // Blocks that actually changed — param drops still attached below,
    // so `value_def` still names their owner block.
    let mut merged: FxHashSet<Block> = orders.keys().copied().collect();
    for (b, insts) in orders {
        match func.layout.first_inst(b) {
            Some(fi) => {
                for ni in insts {
                    func.layout.insert_inst(ni, fi);
                }
            }
            None => {
                for ni in insts {
                    func.layout.append_inst(ni, b);
                }
            }
        }
    }
    let arg_drops: Vec<(Inst, usize, Vec<usize>)> = drop_ixs
        .into_iter()
        .map(|((i, d), mut ixs)| {
            ixs.sort_unstable_by(|a, b| b.cmp(a));
            (i, d, ixs)
        })
        .collect();
    for &p in &param_drops {
        if let ValueDef::Param(b, _) = func.dfg.value_def(p) {
            merged.insert(b);
        }
    }
    let n = param_drops.len();
    let temit = wmprof.then(std::time::Instant::now);
    apply_param_drops(func, pmap.clone(), arg_drops, param_drops);
    let demit = temit.map_or(std::time::Duration::ZERO, |t| t.elapsed());
    if wmprof {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::clifpeep", "webmerge {}: total {:?} wloop {:?} pre {:?} keying {:?} ixscan {:?} prep {:?} emit {:?} blocks {}",
                func.name,
                t0.map_or(std::time::Duration::ZERO, |t| t.elapsed()),
                twloop.map_or(std::time::Duration::ZERO, |t| t.elapsed()),
                tpre_sum,
                tkeys_sum,
                tblk_sum,
                tprep.map_or(std::time::Duration::ZERO, |t| t.elapsed()),
                demit,
                nblk
            )
        };
    }
    (n, pmap, merged)
}

/// Does `key` contain a `P` leaf — i.e. is it a slot-relative shape?
fn has_p(key: &crate::proots::Key) -> bool {
    use crate::proots::Key;
    match key {
        Key::P(_) | Key::Q(_) => true,
        Key::A(_, rk, _) => has_p(rk),
        Key::N(_, _, args, _) => args.iter().any(has_p),
        _ => false,
    }
}

/// `resolve_p`'s slot resolver for `webmerge`: a slot merged to a
/// dominating member resolves to that carrier `V`; a slot pending
/// materialization inlines its own key (resolved recursively through
/// the shared `stack`); a surviving param resolves to itself.
fn resolve_slot(
    i: u32,
    stack: &mut Vec<u32>,
    ps: &[Value],
    pmap: &FxHashMap<Value, Value>,
    pend: &FxHashMap<usize, crate::proots::Key>,
) -> Option<crate::proots::Key> {
    use crate::proots::Key;
    let q = ps[i as usize];
    if let Some(&w) = pmap.get(&q) {
        return Some(Key::V(w));
    }
    if let Some(k) = pend.get(&(i as usize)) {
        let mut rs = |j: u32, st: &mut Vec<u32>| resolve_slot(j, st, ps, pmap, pend);
        return crate::proots::resolve_p(k, &mut rs, stack);
    }
    Some(Key::V(q))
}

/// Can `key` be materialized at `b`'s head? Every `V` leaf must dominate
/// `b`'s entry (the same rule that rejects back-edge roots — a leaf
/// defined *in* `b` is next-iteration's value) unless it is one of `b`'s
/// own params — a param is definitionally available at the head. `N`
/// nests freely — `emit_key` rebuilds operand trees recursively — so
/// the only un-materializable class is one rooted at a non-dominating
/// leaf.
fn mat_ok(
    func: &Function,
    dom: &cranelift_codegen::dominator_tree::DominatorTree,
    b: Block,
    key: &crate::proots::Key,
    params: &[Value],
) -> bool {
    use crate::proots::Key;
    match key {
        Key::V(w) => params.contains(w) || dominates_entry(func, dom, *w, b),
        Key::K(..) => true,
        // `P`/`Q` must be resolved before this runs — an unresolved
        // leaf is not materializable. `O` is edge-scoped: it exists
        // only as the arg on a `BlockCall`, never as an in-block value.
        Key::P(_) | Key::Q(_) | Key::O(_) => false,
        Key::A(_, rk, _) => mat_ok(func, dom, b, rk, params),
        Key::N(_, _, args, _) => args.iter().all(|a| mat_ok(func, dom, b, a, params)),
    }
}

/// Re-create `key`'s shape at `b`'s head, operand insts pushed before
/// their users into `order`. Reachable only after `mat_ok` passed, so
/// every `V` leaf is a dominating value and no `N` nests inside `N` args.
fn emit_key(func: &mut Function, order: &mut Vec<Inst>, key: &crate::proots::Key) -> Option<Value> {
    use crate::proots::Key;
    let new = |func: &mut Function, order: &mut Vec<Inst>, data: InstructionData, ty: Type| {
        let ni = func.dfg.make_inst(data);
        // A key missing operands leaves `reserved_value` args — an
        // INVALID typevar would panic constraint resolution, so drop
        // the key rather than emit it. `ni` stays detached (never
        // laid out), which is harmless.
        if func.dfg.inst_args(ni).contains(&Value::reserved_value()) {
            return None;
        }
        // `ty` is the key's result type, but ops like `iconcat` derive
        // their result from an *operand* typevar — feeding the result
        // type as ctrl makes `double_width(i128)` panic.
        let ctrl = if data.opcode().constraints().requires_typevar_operand() {
            func.dfg.ctrl_typevar(ni)
        } else {
            ty
        };
        func.dfg.make_inst_results(ni, ctrl);
        order.push(ni);
        Some(func.dfg.first_result(ni))
    };
    // A key's constant is the sum the scan accumulated in an i64; an
    // `iconst` narrower than that must carry it reduced to its width
    // (`p - 8 + 16` on i32 pointers summed to 0x1_0000_0008: "constant
    // immediate is out of bounds", a compiler panic on a wasm build).
    let fit = |ty: Type, k: i64| -> i64 {
        match ty.bits() {
            b if b < 64 => k & ((1i64 << b) - 1),
            _ => k,
        }
    };
    match key {
        Key::V(w) => Some(*w),
        // `P`/`Q` must be gone by here — `resolve_p` ran at scan time;
        // a survivor means a bug, and dropping the merge is safer than
        // emitting a key referencing a phantom slot. `O` is edge-scoped
        // — nothing in-block materializes it.
        Key::P(_) | Key::Q(_) | Key::O(_) => return None,
        Key::K(ty, bits) => new(
            func,
            order,
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm: cranelift_codegen::ir::immediates::Imm64::new(fit(*ty, *bits)),
            },
            *ty,
        ),
        Key::A(ty, rk, k) => {
            let r = emit_key(func, order, rk)?;
            let c = new(
                func,
                order,
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm: cranelift_codegen::ir::immediates::Imm64::new(fit(*ty, *k)),
                },
                *ty,
            )?;
            new(
                func,
                order,
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [r, c],
                },
                *ty,
            )
        }
        Key::N(op, ty, args, extra) => {
            use crate::proots::tag;
            let t = extra & 0xff;
            let field = extra >> 8;
            // Value args lead; trailing `K` pseudo-args carry literals
            // (immediates, offsets) that fold back into the inst's
            // fields rather than materializing as SSA values.
            let nvals = match t {
                tag::SADDR | tag::UIEEE => 0,
                tag::LOAD => args.len() - 1,
                _ => args.len(),
            };
            let mut vals = [Value::reserved_value(); 4];
            for (i, a) in args.iter().enumerate().take(nvals) {
                vals[i] = emit_key(func, order, a)?;
            }
            let lit = |i: usize| -> Option<i64> {
                match &args[i] {
                    Key::K(_, b) => Some(*b),
                    _ => None,
                }
            };
            let data = match t {
                tag::ICMP => InstructionData::IntCompare {
                    opcode: *op,
                    cond: IntCC::all()[field as usize],
                    args: [vals[0], vals[1]],
                },
                tag::FCMP => InstructionData::FloatCompare {
                    opcode: *op,
                    cond: cranelift_codegen::ir::condcodes::FloatCC::all()[field as usize],
                    args: [vals[0], vals[1]],
                },
                tag::TERN => InstructionData::Ternary {
                    opcode: *op,
                    args: [vals[0], vals[1], vals[2]],
                },
                tag::SADDR => InstructionData::StackAddr {
                    opcode: *op,
                    stack_slot: cranelift_codegen::ir::StackSlot::from_u32(field as u32),
                    offset: cranelift_codegen::ir::immediates::Offset32::from(lit(0)? as i32),
                },
                tag::BIMM8 => InstructionData::BinaryImm8 {
                    opcode: *op,
                    arg: vals[0],
                    imm: field as u8,
                },
                tag::LOAD => InstructionData::Load {
                    opcode: *op,
                    arg: vals[0],
                    flags: cranelift_codegen::ir::MemFlags::from_u32(field as u32),
                    offset: cranelift_codegen::ir::immediates::Offset32::from(lit(1)? as i32),
                },
                tag::LOADNOFF => InstructionData::LoadNoOffset {
                    opcode: *op,
                    arg: vals[0],
                    flags: cranelift_codegen::ir::MemFlags::from_u32(field as u32),
                },
                tag::UIEEE => {
                    let bits = lit(0)?;
                    match *op {
                        Opcode::F16const => InstructionData::UnaryIeee16 {
                            opcode: *op,
                            imm: cranelift_codegen::ir::immediates::Ieee16::with_bits(bits as u16),
                        },
                        Opcode::F32const => InstructionData::UnaryIeee32 {
                            opcode: *op,
                            imm: cranelift_codegen::ir::immediates::Ieee32::with_bits(bits as u32),
                        },
                        Opcode::F64const => InstructionData::UnaryIeee64 {
                            opcode: *op,
                            imm: cranelift_codegen::ir::immediates::Ieee64::with_bits(bits as u64),
                        },
                        _ => return None,
                    }
                }
                tag::BIN => {
                    // Identity/annihilator folds for source shapes like
                    // `iadd 0, x` (the egraph and edge clones produce
                    // them): emitting the shape verbatim is redundant —
                    // emit the simplified operand instead.
                    let k0 = args.iter().position(|a| matches!(a, Key::K(_, 0)));
                    let comm = matches!(op, Opcode::Iadd | Opcode::Bor | Opcode::Bxor);
                    match (op, k0) {
                        (Opcode::Band, Some(i)) => return Some(vals[i]),
                        (_, Some(1))
                            if comm || matches!(op, Opcode::Isub | Opcode::Ishl | Opcode::Ushr) =>
                        {
                            return Some(vals[0]);
                        }
                        (_, Some(0)) if comm => return Some(vals[1]),
                        _ => {}
                    }
                    InstructionData::Binary {
                        opcode: *op,
                        args: [vals[0], vals[1]],
                    }
                }
                tag::UNARY => InstructionData::Unary {
                    opcode: *op,
                    arg: vals[0],
                },
                _ => return None,
            };
            new(func, order, data, *ty)
        }
    }
}

/// `brif c` edge args `select(c, a, b)` resolve to a single arm on each
/// edge: `a` taken, `b` otherwise. Niche-select loop tails pass
/// `select(end?, 0, cursor)` on the continue edge where `end?` is
/// known-false — without this the `csel` materializes a value that is
/// just `cursor` on that edge.
pub fn selargs(func: &mut Function) -> usize {
    selargs_with(func, pliron_cfg::env_is("PLIRON_SELARGS_EXT", "1"))
}

/// `ext`: a `brif` on `uextend c` (lowering's `i8`/`i32` widening of a
/// compare) decides selects on `c` too: the extension of a 0/1 value is
/// nonzero exactly when it is (`PLIRON_SELARGS_EXT=1`). The late egraph
/// strips the extension after `selargs` ran, which left `alloc`'s null
/// test in `Vec::with_capacity` as `csel; csel; cbz` on the same compare
/// (lol_html's `as_lowercase_string`, 15k calls).
pub fn selargs_with(func: &mut Function, ext: bool) -> usize {
    let strip = |func: &Function, mut v: Value| -> Value {
        v = func.dfg.resolve_aliases(v);
        while ext {
            let Some(i) = func.dfg.value_def(v).inst() else { break };
            let InstructionData::Unary { opcode: Opcode::Uextend, arg } = func.dfg.insts[i] else { break };
            let a = func.dfg.resolve_aliases(arg);
            // Only an extended compare is 0/1.
            let is_cmp = func.dfg.value_def(a).inst().is_some_and(|d| {
                matches!(func.dfg.insts[d].opcode(), Opcode::Icmp | Opcode::Fcmp)
            });
            if !is_cmp {
                break;
            }
            v = a;
        }
        v
    };
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { arg: c, blocks, .. } = func.dfg.insts[term] else {
            continue;
        };
        let c = strip(func, c);
        let bcs = blocks;
        for (ei, bc) in bcs.iter().enumerate() {
            let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            let mut changed = false;
            let new: Vec<BlockArg> = args
                .iter()
                .map(|&a| {
                    let Some(v) = a.as_value() else { return a };
                    let Some(di) = func.dfg.resolved_value_def(v).inst() else {
                        return a;
                    };
                    let InstructionData::Ternary {
                        opcode: Opcode::Select,
                        args: sa,
                    } = func.dfg.insts[di]
                    else {
                        return a;
                    };
                    if strip(func, sa[0]) != c {
                        return a;
                    }
                    changed = true;
                    BlockArg::Value(sa[1 + ei])
                })
                .collect();
            if changed {
                let dest = bc.block(&func.dfg.value_lists);
                let nc = BlockCall::new(dest, new, &mut func.dfg.value_lists);
                let InstructionData::Brif { blocks, .. } = &mut func.dfg.insts[term] else {
                    continue;
                };
                blocks[ei] = nc;
                n += 1;
            }
        }
    }
    n
}

/// An edge into a block that is only `c = icmp cc a, b; brif c, T, F`
/// goes straight to `T` or `F` when the edge's arguments make `a` and `b`
/// the same value (or two constants): `selargs` passing `len` for the
/// capacity a `len > cap` reserve test reads (`Vec::with_capacity(len)`
/// followed by an extend). The successor's arguments must be the block's
/// params or values from outside it (those dominate the edge's source),
/// and nothing outside the block may read its params or the compare: the
/// blocks it dominated are reachable around it afterwards.
pub fn edge_selfcmp(func: &mut Function) -> usize {
    // Retargeting adds no uses of a block's own values, so one snapshot
    // serves the whole walk.
    let uses = crate::uses::Uses::new(func);
    let mut n = 0;
    for p in func.layout.blocks().collect::<Vec<_>>() {
        let Some(term) = func.layout.last_inst(p) else { continue };
        let ndest = match func.dfg.insts[term] {
            InstructionData::Jump { .. } => 1,
            InstructionData::Brif { .. } => 2,
            _ => continue,
        };
        for ei in 0..ndest {
            let bc = func.dfg.insts[term].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[ei];
            let d = bc.block(&func.dfg.value_lists);
            if d == p {
                continue;
            }
            let eargs: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            let insts: Vec<Inst> = func.layout.block_insts(d).collect();
            if insts.len() != 2 {
                continue;
            }
            let InstructionData::IntCompare { cond, args: ca, .. } = func.dfg.insts[insts[0]] else { continue };
            let InstructionData::Brif { arg, blocks: dbs, .. } = func.dfg.insts[insts[1]] else { continue };
            let cv = func.dfg.first_result(insts[0]);
            if func.dfg.resolve_aliases(arg) != cv {
                continue;
            }
            let params: Vec<Value> = func.dfg.block_params(d).to_vec();
            if params.iter().chain(std::iter::once(&cv)).any(|&v| uses.sites(v).iter().any(|&(ub, _)| ub != d)) {
                continue;
            }
            // `None`: not expressible at the edge.
            let map = |func: &Function, v: Value| -> Option<Value> {
                let v = func.dfg.resolve_aliases(v);
                if let Some(k) = params.iter().position(|&q| q == v) {
                    return match eargs[k] {
                        BlockArg::Value(x) => Some(func.dfg.resolve_aliases(x)),
                        _ => None,
                    };
                }
                match func.dfg.value_def(v).inst() {
                    Some(i) if func.layout.inst_block(i) == Some(d) => None,
                    _ => Some(v),
                }
            };
            let (Some(a), Some(b)) = (map(func, ca[0]), map(func, ca[1])) else { continue };
            let taken = if a == b {
                matches!(
                    cond,
                    IntCC::Equal
                        | IntCC::UnsignedLessThanOrEqual
                        | IntCC::UnsignedGreaterThanOrEqual
                        | IntCC::SignedLessThanOrEqual
                        | IntCC::SignedGreaterThanOrEqual
                )
            } else {
                continue;
            };
            let succ = dbs[if taken { 0 } else { 1 }];
            let sb = succ.block(&func.dfg.value_lists);
            let sargs: Vec<BlockArg> = succ.args(&func.dfg.value_lists).collect();
            let mut nargs = Vec::with_capacity(sargs.len());
            let mut ok = true;
            for sa in sargs {
                match sa {
                    BlockArg::Value(v) => match map(func, v) {
                        Some(x) => nargs.push(BlockArg::Value(x)),
                        None => {
                            ok = false;
                            break;
                        }
                    },
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok || !pliron_cfg::bisect("selfcmp") {
                continue;
            }
            let nc = BlockCall::new(sb, nargs, &mut func.dfg.value_lists);
            let dfg = &mut func.dfg;
            dfg.insts[term].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[ei] = nc;
            n += 1;
        }
    }
    n
}

/// `band v, M` where `v`'s bits already fit `M` (rustc's i1 normalization
/// residue: `icmp` results, `uextend`/`ireduce`/`select` of 0/1 values
/// costs one `and` per element in scalar `count_if` loops the vectorizer
/// leaves behind — e.g. `add acc, (uextend (select lo<=x, x<=hi, 0)) & 1`
/// where the select's arms are already boolean; `ushr`-extracted fields
/// masked by their width, like `(h >> 57) & 0x7f` in SipHash's h2).
/// Runs after sameargs: that's when the merged predicate param has been
/// aliased to its select def and `is01` can see through it. Scalar-only —
/// a vector `icmp`'s all-ones lanes are masks, not 0/1, so `band` on them
/// is a real operation.
pub fn mask01(func: &mut Function) -> usize {
    let mut hits = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let res = func.dfg.first_result(i);
            let ty = func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() {
                continue;
            }
            let all = if ty.bits() >= 64 {
                u64::MAX
            } else {
                (1u64 << ty.bits()) - 1
            };
            let (x, m) = if let Some(m) = iconst(func, args[1]) {
                (args[0], m as u64 & all)
            } else if let Some(m) = iconst(func, args[0]) {
                (args[1], m as u64 & all)
            } else {
                continue;
            };
            // The mask is a no-op when `cover` proves every set bit of `x`
            // is already in `m` (value bound is not enough: 7 <= 8 but
            // `7 & 8 != 7`); `is01` covers the non-const bit-cover case.
            // `x == res` is dead code that uses its own result (an
            // unreachable self-loop another pass rebound): leave it, an
            // alias to itself would orphan every use of `res`.
            let x = func.dfg.resolve_aliases(x);
            if x != res && (cover(func, x, 4) & !m == 0 || (m == 1 && is01(func, x, 4))) {
                hits.push((i, res, x));
            }
        }
    }
    let n = hits.len();
    for (i, res, x) in hits {
        func.dfg.clear_results(i);
        func.layout.remove_inst(i);
        func.dfg.change_to_alias(res, x);
    }
    n
}

/// `PLIRON_MASK01_NICHE=1`: simplify `band p, m` dominated by a `p != C`
/// branch edge when every incoming argument to block parameter `p` is either
/// the excluded sentinel constant `C` (e.g. Rust's `Option<bool>::None = 2`)
/// or already fits within `m` (`cover & !m == 0`).
pub fn mask01_niche(func: &mut Function, cd: &mut crate::jumpthread::Cd) -> usize {
    let mut bands_by_val: FxHashMap<Value, Vec<(Block, Inst, Value, u64)>> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let res = func.dfg.first_result(i);
            let ty = func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                continue;
            }
            let all = if ty.bits() >= 64 {
                u64::MAX
            } else {
                (1u64 << ty.bits()) - 1
            };
            let (x, m) = if let Some(m) = iconst(func, args[1]) {
                (args[0], m as u64 & all)
            } else if let Some(m) = iconst(func, args[0]) {
                (args[1], m as u64 & all)
            } else {
                continue;
            };
            let x = func.dfg.resolve_aliases(x);
            if x != res && matches!(func.dfg.value_def(x), ValueDef::Param(_, _)) {
                bands_by_val.entry(x).or_default().push((b, i, res, m));
            }
        }
    }
    if bands_by_val.is_empty() {
        return 0;
    }

    let (cfg, dt) = cd.get(func);
    let mut hits: Vec<(Inst, Value, Value)> = Vec::new();
    let mut seen: FxHashSet<Inst> = FxHashSet::default();

    for b in func.layout.blocks() {
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif {
            opcode: Opcode::Brif,
            arg: cond,
            blocks: targets,
        } = func.dfg.insts[term]
        else {
            continue;
        };
        let cond = func.dfg.resolve_aliases(cond);
        let Some(ci) = func.dfg.value_def(cond).inst() else {
            continue;
        };
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc,
            args: cargs,
        } = func.dfg.insts[ci]
        else {
            continue;
        };
        let neq_idx = match cc {
            IntCC::Equal => 1,
            IntCC::NotEqual => 0,
            _ => continue,
        };
        let pty = func.dfg.value_type(cargs[0]);
        if !pty.is_int() || pty.is_vector() || pty.bits() > 64 {
            continue;
        }
        let all = if pty.bits() >= 64 {
            u64::MAX
        } else {
            (1u64 << pty.bits()) - 1
        };
        let (p, c_val) = if let Some(c) = iconst(func, cargs[1]) {
            (cargs[0], c as u64 & all)
        } else if let Some(c) = iconst(func, cargs[0]) {
            (cargs[1], c as u64 & all)
        } else {
            continue;
        };
        let p = func.dfg.resolve_aliases(p);
        let Some(cands) = bands_by_val.get(&p) else {
            continue;
        };
        let ValueDef::Param(def_b, pidx) = func.dfg.value_def(p) else {
            continue;
        };
        let neq_b = targets[neq_idx].block(&func.dfg.value_lists);
        // Only valid when every path entering `neq_b` came from `b` on the
        // `p != c_val` edge (and not also from the `p == c_val` edge).
        if neq_b == targets[1 - neq_idx].block(&func.dfg.value_lists) {
            continue;
        }
        if cfg.pred_iter(neq_b).count() != 1 {
            continue;
        }
        let mut union_mask = 0u64;
        let mut saw_non_sentinel = false;
        let mut ok = true;
        let mut saw_pred = false;
        for pred in cfg.pred_iter(def_b) {
            saw_pred = true;
            let Some(pterm) = func.layout.last_inst(pred.block) else {
                ok = false;
                break;
            };
            let mut matched_edge = false;
            for bc in func.dfg.insts[pterm].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(&func.dfg.value_lists) != def_b {
                    continue;
                }
                matched_edge = true;
                let Some(BlockArg::Value(av)) = bc.args(&func.dfg.value_lists).nth(pidx) else {
                    ok = false;
                    break;
                };
                let av = func.dfg.resolve_aliases(av);
                if iconst(func, av).is_some_and(|k| (k as u64 & all) == c_val) {
                    continue;
                }
                let cv = cover(func, av, 4);
                if cv == all {
                    ok = false;
                    break;
                }
                union_mask |= cv;
                saw_non_sentinel = true;
            }
            if !ok || !matched_edge {
                ok = false;
                break;
            }
        }
        if !ok || !saw_pred || !saw_non_sentinel || union_mask == all {
            continue;
        }
        for &(use_b, inst, res, m) in cands {
            if !seen.contains(&inst)
                && union_mask & !m == 0
                && dt.dominates(neq_b, use_b, &func.layout)
            {
                seen.insert(inst);
                hits.push((inst, res, p));
            }
        }
    }
    let n = hits.len();
    for (i, res, x) in hits {
        func.dfg.clear_results(i);
        func.layout.remove_inst(i);
        func.dfg.change_to_alias(res, x);
    }
    n
}

/// What an `icmp cc x, K` feeding a `brif` is really asking when the
/// compare reduces to a single-bit test (`PLIRON_SGNTEST`).
enum SgnFold {
    /// True iff bit `b` of the compared value is `set`.
    Bit { b: u32, set: bool },
    /// The answer is fixed; `then` is taken iff the icmp is true.
    Const(bool),
}

/// `x`'s sign bit is provably clear — `x <s 0` is const, `x >=s 0` too.
fn sign_known_clear(func: &Function, x: Value, all: u64) -> bool {
    vmax(func, x) <= all >> 1
}

/// `icmp cc x, k` as a one-bit test. `k` is the compare constant masked
/// to the operand width `w = all.count_ones()`; `all` is the type's max.
fn icmp_bit_test(func: &Function, x: Value, cc: IntCC, k: u64, all: u64) -> Option<SgnFold> {
    let w = all.count_ones();
    let sign = w - 1;
    let signbit = 1u64 << sign;
    match cc {
        // `x <s 0` (`x <=s -1`) tests the sign bit; `x >=s 0` (`x >s -1`)
        // tests its complement.
        IntCC::SignedLessThan if k == 0 => {
            if sign_known_clear(func, x, all) {
                Some(SgnFold::Const(false))
            } else {
                Some(SgnFold::Bit { b: sign, set: true })
            }
        }
        IntCC::SignedLessThanOrEqual if k == all => {
            if sign_known_clear(func, x, all) {
                Some(SgnFold::Const(false))
            } else {
                Some(SgnFold::Bit { b: sign, set: true })
            }
        }
        IntCC::SignedGreaterThanOrEqual if k == 0 => {
            if sign_known_clear(func, x, all) {
                Some(SgnFold::Const(true))
            } else {
                Some(SgnFold::Bit {
                    b: sign,
                    set: false,
                })
            }
        }
        IntCC::SignedGreaterThan if k == all => {
            if sign_known_clear(func, x, all) {
                Some(SgnFold::Const(true))
            } else {
                Some(SgnFold::Bit {
                    b: sign,
                    set: false,
                })
            }
        }
        // `x <s INT_MIN` never holds; `x >=s INT_MIN` always does.
        IntCC::SignedLessThan if k == signbit => Some(SgnFold::Const(false)),
        IntCC::SignedGreaterThanOrEqual if k == signbit => Some(SgnFold::Const(true)),
        // `x <u 1<<b` / `x <=u (1<<b)-1` with `x < 2^(b+1)` tests bit b
        // clear — the UTF-8 lead-byte check `byte <u 0x80`.
        IntCC::UnsignedLessThan | IntCC::UnsignedLessThanOrEqual => {
            let kp = k as u128 + u128::from(cc == IntCC::UnsignedLessThanOrEqual);
            if kp == 0 {
                return Some(SgnFold::Const(false));
            }
            let hi = vmax(func, x) as u128;
            if hi < kp {
                return Some(SgnFold::Const(true));
            }
            if kp.is_power_of_two() && hi < 2 * kp {
                return Some(SgnFold::Bit {
                    b: kp.trailing_zeros(),
                    set: false,
                });
            }
            None
        }
        // `x >=u 1<<b` / `x >u (1<<b)-1` with `x < 2^(b+1)` tests bit b.
        IntCC::UnsignedGreaterThanOrEqual | IntCC::UnsignedGreaterThan => {
            let kp = k as u128 + u128::from(cc == IntCC::UnsignedGreaterThan);
            if kp == 0 {
                return Some(SgnFold::Const(true));
            }
            let hi = vmax(func, x) as u128;
            if hi < kp {
                return Some(SgnFold::Const(false));
            }
            if kp.is_power_of_two() && hi < 2 * kp {
                return Some(SgnFold::Bit {
                    b: kp.trailing_zeros(),
                    set: true,
                });
            }
            None
        }
        _ => None,
    }
}

/// Where a `1 << b` test of a chain-peeled value can be emitted.
enum Probe {
    /// `band v, 1<<b` is the brif arg.
    Bit(Value, u32),
    /// The tested bit is provably 0 or 1.
    Const(bool),
}

/// Peel `ireduce`/`band`/`ushr` wrappers off `v` tracking the tested
/// bit, preferring a carrier whose type encodes `1<<b` as a positive
/// `iconst` — aarch64's `tbnz` fusion matches `u64_from_iconst` with
/// exactly one bit, and a narrow type's sign-bit mask stores as
/// all-ones-extended (`band.i8 x, -128` is 57 one bits, no fusion). So
/// `icmp.i8 ult (ireduce.i8 b64), -128` reaches through the reduce and
/// emits `band.i64 b64, 0x80` → `tbnz x, #7`. `peeled` collects the
/// insts traversed so the caller can reap the ones left dead.
fn bit_probe(func: &Function, x: Value, mut b: u32, peeled: &mut Vec<Inst>) -> Probe {
    let mut v = func.dfg.resolve_aliases(x);
    for _ in 0..16 {
        let w = func.dfg.value_type(v).bits();
        let all = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
        let Some(d) = func.dfg.value_def(v).inst() else {
            return Probe::Bit(v, b);
        };
        match func.dfg.insts[d] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => return Probe::Const((imm.bits() as u64 >> b) & 1 == 1),
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } if func.dfg.value_type(arg).bits() <= 64 => {
                peeled.push(d);
                v = func.dfg.resolve_aliases(arg);
            }
            InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } => match bin_k_data(func, args) {
                // `(z & m)`'s bit b is z's when `m` keeps it, always
                // clear when it doesn't.
                Some((z, m)) if (m as u64 & all) >> b & 1 == 1 => {
                    peeled.push(d);
                    v = z;
                }
                Some(_) => return Probe::Const(false),
                None => return Probe::Bit(v, b),
            },
            InstructionData::Binary {
                opcode: Opcode::Ushr,
                args,
            } => match iconst(func, args[1]) {
                // `band (ushr z, s), 1<<b` is bit `b+s` of `z` — or
                // always 0 when it shifted out.
                Some(s) if (b as u64 + (s as u64) % (w as u64)) < w as u64 => {
                    peeled.push(d);
                    v = func.dfg.resolve_aliases(args[0]);
                    b += (s as u64 % w as u64) as u32;
                }
                Some(_) => return Probe::Const(false),
                None => return Probe::Bit(v, b),
            },
            _ => {
                // A `band` imm is a single bit as stored iff it sits
                // below the sign bit — or the type is already i64
                // (`iconst.i64 MIN` is the one negative one-bit imm).
                if b + 1 < w || w == 64 {
                    return Probe::Bit(v, b);
                }
                // `b` is the sign bit of a narrow type: extends in the
                // chain may hide a wider carrier underneath.
                match func.dfg.insts[d] {
                    InstructionData::Unary {
                        opcode: Opcode::Uextend,
                        arg,
                    } => {
                        let m = func.dfg.value_type(arg).bits();
                        if b < m {
                            peeled.push(d);
                            v = func.dfg.resolve_aliases(arg);
                        } else {
                            return Probe::Const(false);
                        }
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Sextend,
                        arg,
                    } => {
                        // The wide sign bit is the narrow one's, copied.
                        peeled.push(d);
                        v = func.dfg.resolve_aliases(arg);
                        b = func.dfg.value_type(v).bits() - 1;
                    }
                    _ => return Probe::Bit(v, b),
                }
            }
        }
    }
    Probe::Bit(v, b)
}

/// Drop insts whose result is now unused — the compare and the chain /
/// operand wrappers a `sgntest` rewrite orphaned. Removed insts feed
/// their `iconst` operand defs back into the worklist so the compare's
/// constant dies with it.
fn reap_dead(func: &mut Function, insts: &[Inst]) {
    // One tally over the function — a whole-function use scan per
    // candidate made this fixpoint O(wl × iters × fn) before.
    let mut cnt: FxHashMap<Value, u32> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                *cnt.entry(func.dfg.resolve_aliases(a)).or_default() += 1;
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(x) = a {
                        *cnt.entry(func.dfg.resolve_aliases(x)).or_default() += 1;
                    }
                }
            }
        }
    }
    let dec = |func: &Function, cnt: &mut FxHashMap<Value, u32>, d: Inst| {
        for &a in func.dfg.inst_args(d) {
            if let Some(c) = cnt.get_mut(&func.dfg.resolve_aliases(a)) {
                *c = c.saturating_sub(1);
            }
        }
        for bc in
            func.dfg.insts[d].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            for a in bc.args(&func.dfg.value_lists) {
                if let BlockArg::Value(x) = a
                    && let Some(c) = cnt.get_mut(&func.dfg.resolve_aliases(x))
                {
                    *c = c.saturating_sub(1);
                }
            }
        }
    };
    let mut wl: Vec<Inst> = insts.to_vec();
    let mut seen: FxHashSet<Inst> = wl.iter().copied().collect();
    // Fixpoint: each removal can free a candidate seen earlier (the
    // list is roughly outermost-first but chain/extend peels
    // interleave), so rescan until nothing else drops.
    let mut progress = true;
    while progress {
        progress = false;
        let mut i = 0;
        while i < wl.len() {
            let d = wl[i];
            i += 1;
            if func.layout.inst_block(d).is_none() {
                continue;
            }
            let r = func.dfg.first_result(d);
            if cnt.get(&func.dfg.resolve_aliases(r)).copied().unwrap_or(0) != 0 {
                continue;
            }
            for dd in func
                .dfg
                .inst_args(d)
                .iter()
                .filter_map(|&a| func.dfg.resolved_value_def(a).inst())
            {
                if seen.insert(dd) && func.dfg.insts[dd].opcode() == Opcode::Iconst {
                    wl.push(dd);
                }
            }
            dec(func, &mut cnt, d);
            func.dfg.clear_results(d);
            func.layout.remove_inst(d);
            progress = true;
        }
    }
}

/// `brif (icmp cc x, K)` where the compare is a one-bit test —
/// `icmp ult byte, 0x80` (UTF-8 ASCII/continuation in tokenize,
/// chars_*), `icmp slt x, 0` — becomes `brif (band v, 1<<b)` with the
/// targets swapped when the icmp fires on the clear bit. aarch64 fuses
/// the band+brif into a single `tbnz` (LLVM's `ldrsb`+`tbz` shape, and
/// the `uextend`+`cmp`+`b.hs` triple disappears); x64 emits
/// `test`+`jnz`, never worse than `cmp`+`jcc`. Runs as its own late
/// step: the `icmp` form is canonical for every earlier pass.
// ---------------------------------------------------------------------------
// `sextload` (PLIRON_SEXTLOAD, opt-in): `uload8` -> `sload8` under
// byte-transparent uses, then `(x & m) == v` on a sign-extended byte ->
// a one-sided signed/unsigned compare.
//
// The UTF-8 continuation test `(b & 0xC0) == 0x80` is `b <s -64` on the
// sign-extended byte — `ldrsb`+`cmn` in place of `ldrb`+`and`+`cmp`
// (is_mostly_utf8's per-continuation-byte cost, and LLVM's exact form).
//
// Mask/value shape for one compare: `m` top-contiguous in the byte
// (`m | (m-1) == 0xff`, `0x80 <= m < 0xff`) makes `(b & m) == v` pick a
// single byte interval `[v, v|~m]` that stays inside one sign class.
// Two cases collapse to one comparison:
//   * `v == 0x80` (interval rooted at the sign boundary):
//     `x <=s sext(v|~m)` / `x >s sext(v|~m)` for `ne`.
//   * `v == 0`: `x <=u ~m` — negative bytes compare huge unsigned.
// `x` must provably hold sign bits at its width: a `sload8`, a
// `sextend` of an i8, or any i8-typed value (an `icmp` on i8 reads the
// byte's own sign bits).
//
// Flip rule: `uload8` -> `sload8` when every use reads only the low
// byte — `band` against a constant `<= 0xff` (result bit-identical for
// the zext and sext forms), `ireduce` to `i8`, `istore8`. Anything else
// (icmp, bor/bxor, shifts, extends, calls, edge args) keeps the `uload8`.
pub fn sextload(func: &mut Function) -> usize {
    let mut n = 0;

    // One scan builds the use map (value -> user insts) and collects the
    // `uload8` defs; branch args are inside `inst_values`.
    let mut uses: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
    let mut uloads = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                uses.entry(func.dfg.resolve_aliases(v))
                    .or_default()
                    .push(i);
            }
            if let InstructionData::Load {
                opcode: Opcode::Uload8,
                ..
            } = func.dfg.insts[i]
            {
                uloads.push(i);
            }
        }
    }

    for i in uloads {
        let v = func.dfg.first_result(i);
        let v = func.dfg.resolve_aliases(v);
        let ok = uses.get(&v).into_iter().flatten().all(|&u| {
            match func.dfg.insts[u] {
                InstructionData::Binary {
                    opcode: Opcode::Band,
                    args,
                } => {
                    let other = if func.dfg.resolve_aliases(args[0]) == v {
                        args[1]
                    } else {
                        args[0]
                    };
                    iconst(func, other).is_some_and(|k| (0..=0xff).contains(&k))
                }
                InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    ..
                } => func.dfg.value_type(func.dfg.first_result(u)).bits() <= 8,
                InstructionData::StoreNoOffset {
                    opcode: Opcode::Istore8,
                    args,
                    ..
                } => func.dfg.resolve_aliases(args[0]) == v,
                _ => false,
            }
        });
        if ok {
            if let InstructionData::Load { opcode, .. } = &mut func.dfg.insts[i] {
                *opcode = Opcode::Sload8;
                n += 1;
            }
        }
    }

    // (x & m) ==/!= v -> x <=s/≤u bound. Runs after the flips so the
    // fresh `sload8`s are visible.
    let mut icmps = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: IntCC::Equal | IntCC::NotEqual,
                ..
            } = func.dfg.insts[i]
            {
                icmps.push(i);
            }
        }
    }
    for i in icmps {
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] else {
            continue;
        };
        // Find `(band x, m)` on one side and `v` on the other.
        let Some((x, m, c)) = [args[0], args[1]].iter().enumerate().find_map(|(s, &a)| {
            let v = iconst(func, args[1 - s])?;
            let a = func.dfg.resolve_aliases(a);
            let d = func.dfg.value_def(a).inst()?;
            let InstructionData::Binary {
                opcode: Opcode::Band,
                args: bargs,
            } = func.dfg.insts[d]
            else {
                return None;
            };
            let (x, m) = [bargs[0], bargs[1]]
                .iter()
                .enumerate()
                .find_map(|(t, &b)| iconst(func, bargs[1 - t]).map(|m| (b, m)))?;
            Some((x, m as u64, v as u64))
        }) else {
            continue;
        };
        let ty = func.dfg.value_type(func.dfg.resolve_aliases(x));
        if !ty.is_int() || ty.is_vector() || ty.bits() < 8 {
            continue;
        }
        let bits = ty.bits();
        let bmask = if bits >= 64 { u64::MAX } else { (1 << bits) - 1 };
        let m = m & bmask;
        let c = c & bmask;
        // The mask and constant must live inside the byte, and `m` must
        // be top-contiguous in it — `m | (m-1) == 0xff` accepts exactly
        // {0x80, 0xC0, ..., 0xFE, 0xFF}, which makes `(b & m) == c` a
        // single byte interval `[c, c|~m]`.
        if m > 0xff || c > 0xff || m < 0x80 || m | (m - 1) != 0xff || c & !m != 0 {
            continue;
        }
        // In sign-extended space the interval is one-sided only when it
        // sits at a sign edge; `m == 0xff` is byte equality.
        let hi = c | (!m & 0xff);
        let (cc, bound) = if m == 0xff {
            (
                cond,
                if c >= 0x80 { c as i64 - 256 } else { c as i64 },
            )
        } else if c == 0 {
            (
                if cond == IntCC::Equal {
                    IntCC::UnsignedLessThanOrEqual
                } else {
                    IntCC::UnsignedGreaterThan
                },
                hi as i64,
            )
        } else if c == 0x80 {
            (
                if cond == IntCC::Equal {
                    IntCC::SignedLessThanOrEqual
                } else {
                    IntCC::SignedGreaterThan
                },
                hi as i64 - 256,
            )
        } else {
            continue;
        };
        if !sext_byte(func, x, bits) {
            continue;
        }
        // The `icmp`'s operands keep the band's type; write the new
        // compare in place so the (possibly multi-use) band survives
        // for its other uses.
        let x = func.dfg.resolve_aliases(x);
        let mut pos = FuncCursor::new(func).at_inst(i);
        let k = pos.ins().iconst(ty, bound);
        pos.func.dfg.insts[i] = InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc,
            args: [x, k],
        };
        n += 1;
    }
    n
}

/// `v` (of `bits`-wide type) provably holds a byte's sign in every bit
/// at and above bit 7.
fn sext_byte(func: &Function, v: Value, bits: u32) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let Some(d) = func.dfg.value_def(v).inst() else {
        return bits == 8;
    };
    match func.dfg.insts[d] {
        InstructionData::Load {
            opcode: Opcode::Sload8,
            ..
        } => bits >= 32,
        InstructionData::Unary {
            opcode: Opcode::Sextend,
            arg,
        } => {
            bits > 8 && func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits() == 8
        }
        _ => bits == 8,
    }
}

pub fn sgntest(func: &mut Function) -> usize {
    let mut brifs = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if func.dfg.insts[i].opcode() == Opcode::Brif {
                brifs.push(i);
            }
        }
    }
    let mut n = 0;
    for i in brifs {
        n += usize::from(sgn_brif(func, i));
    }
    n
}

fn sgn_brif(func: &mut Function, inst: Inst) -> bool {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[inst] else {
        return false;
    };
    // Find the compare under rustc's boolean spellings: `!c` wrappers
    // (`un_not_chain` — it also tracks the parity) and `uextend`/`sextend`
    // of the flag, which keep the 0/1-ness `brif` tests.
    let mut chain = Vec::new();
    let mut dead: Vec<Inst> = Vec::new();
    let mut neg = false;
    let mut cv = func.dfg.resolve_aliases(arg);
    let ci = loop {
        let (v, n) = un_not_chain(func, cv, Some(&mut chain));
        cv = v;
        neg ^= n;
        let Some(i) = func.dfg.value_def(cv).inst() else {
            return false;
        };
        match func.dfg.insts[i] {
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                ..
            } => break i,
            InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::Sextend,
                arg: a,
            } => {
                dead.push(i);
                cv = func.dfg.resolve_aliases(a);
                if dead.len() > 8 {
                    return false;
                }
            }
            _ => return false,
        }
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args,
    } = func.dfg.insts[ci]
    else {
        return false;
    };
    let ty = func.dfg.value_type(args[0]);
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return false;
    }
    let all = if ty.bits() >= 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    let (cc, x, k) = if let Some(k) = iconst(func, args[1]) {
        (cond, args[0], k as u64 & all)
    } else if let Some(k) = iconst(func, args[0]) {
        (cond.swap_args(), args[1], k as u64 & all)
    } else {
        return false;
    };
    let Some(test) = icmp_bit_test(func, x, cc, k, all) else {
        return false;
    };
    // `dead` already holds the peeled extends; add the condition-chain
    // wrappers, the compare, then the operand-side peels `bit_probe`
    // reports (appended below) — outermost first so removals cascade.
    // `reap_dead` rechecks uses live, so a wrapper still referenced
    // elsewhere survives.
    for &(v, _) in &chain {
        if let Some(d) = func.dfg.value_def(v).inst()
            && d != ci
            && !dead.contains(&d)
        {
            dead.push(d);
        }
    }
    dead.push(ci);
    match test {
        SgnFold::Const(t) => {
            // `then` iff the icmp answer `t` survives the chain negation.
            let dest = blocks[usize::from(t == neg)];
            func.dfg.insts[inst] = InstructionData::Jump {
                opcode: Opcode::Jump,
                destination: dest,
            };
        }
        SgnFold::Bit { b, set } => {
            let mut peeled = Vec::new();
            let (v, vb) = match bit_probe(func, x, b, &mut peeled) {
                Probe::Bit(v, vb) => (v, vb),
                Probe::Const(bit) => {
                    dead.extend(peeled);
                    let t = bit == set;
                    let dest = blocks[usize::from(t == neg)];
                    func.dfg.insts[inst] = InstructionData::Jump {
                        opcode: Opcode::Jump,
                        destination: dest,
                    };
                    reap_dead(func, &dead);
                    return true;
                }
            };
            dead.extend(peeled);
            let vty = func.dfg.value_type(v);
            let sh = 64 - vty.bits();
            let imm = ((1u64 << vb) << sh) as i64 >> sh;
            let mut cur = FuncCursor::new(func).at_inst(inst);
            let m = cur.ins().iconst(vty, imm);
            let nb = cur.ins().band(v, m);
            if let InstructionData::Brif {
                arg: a, blocks: bs, ..
            } = &mut cur.func.dfg.insts[inst]
            {
                *a = nb;
                // `then` fires iff `set`'s polarity matches the chain's.
                if set == neg {
                    bs.swap(0, 1);
                }
            }
        }
    }
    reap_dead(func, &dead);
    true
}

/// `select c, a, b` whose every use sits in the region where `c`'s truth
/// is already decided collapses to that arm — the `Option<NonNull>`
/// niche selects (`select end?, 0, ptr`) ifconv materialises: the load
/// using the `Some` arm only executes on the `!end` edge, so the select
/// (and its compare feed) is dead weight. A use is "under `c = f`" when
/// the block of the `brif c` arm proving it dominates the use block and
/// that arm's target is reachable only through it.
fn sel_regions(func: &mut Function) -> usize {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    // Region roots per condition: `brif c` targets reachable only via
    // the matching arm.
    let mut roots: FxHashMap<Value, Vec<(Block, bool)>> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { arg: c, blocks, .. } = func.dfg.insts[t] else {
            continue;
        };
        let c = func.dfg.resolve_aliases(c);
        // `brif (icmp eq/ne x, 0)` decides `x`'s truth on each arm too
        // (`eq` inverts it) — selects conditioned on `x` fold the same
        // way once niche tests rewrite the branch to such a compare.
        let mut conds = vec![(c, false)];
        if let Some(ci) = func.dfg.value_def(c).inst()
            && let InstructionData::IntCompare { cond, args: ia, .. } = func.dfg.insts[ci]
            && matches!(cond, IntCC::Equal | IntCC::NotEqual)
        {
            let konst = |v: Value| match func.dfg.value_def(v) {
                ValueDef::Result(i, 0) => match func.dfg.insts[i] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => Some(imm.bits()),
                    _ => None,
                },
                _ => None,
            };
            let x = match (konst(ia[0]), konst(ia[1])) {
                (Some(0), None) => Some(ia[1]),
                (None, Some(0)) => Some(ia[0]),
                _ => None,
            };
            if let Some(x) = x {
                conds.push((func.dfg.resolve_aliases(x), cond == IntCC::Equal));
            }
        }
        for (di, want) in [(0usize, true), (1, false)] {
            let d = blocks[di].block(&func.dfg.value_lists);
            if blocks[1 - di].block(&func.dfg.value_lists) == d {
                continue;
            }
            // `d` must be entered only through this arm.
            let ok = cfg.pred_iter(d).all(|p| {
                p.inst == t
                    && func.dfg.insts[p.inst]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .enumerate()
                        .filter(|(_, bc)| bc.block(&func.dfg.value_lists) == d)
                        .all(|(i, _)| i == di)
            });
            if ok {
                for &(rc, inv) in &conds {
                    roots.entry(rc).or_default().push((d, want != inv));
                }
            }
        }
    }
    if roots.is_empty() {
        return 0;
    }
    // Which arm each block is decided under: `(want == true)` means
    // `c != 0` is known on entry. Edge args are evaluated in the edge's
    // source block, so a `select` arg in a decided block folds to its
    // arm in place — `Chars`' `select(end?, ptr, ptr+1)` carried through
    // the exit edge is the motivating case: the exit edge keeps `ptr`
    // (the arm the select yields there anyway), after which the select's
    // remaining uses all sit under `!end` and the whole select collapses
    // to `ptr+1` below.
    let decided = |u: Block, rs: &[(Block, bool)]| -> Option<bool> {
        for &(r, w) in rs {
            if domtree.block_dominates(r, u) {
                return Some(w);
            }
        }
        None
    };
    let mut edge_edits: Vec<(Inst, usize, usize, Value)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for (di, bc) in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .enumerate()
            {
                for (ai, a) in bc.args(&func.dfg.value_lists).enumerate() {
                    let BlockArg::Value(v) = a else {
                        continue;
                    };
                    let Some(d) = func.dfg.resolved_value_def(v).inst() else {
                        continue;
                    };
                    let InstructionData::Ternary {
                        opcode: Opcode::Select,
                        args: sa,
                    } = func.dfg.insts[d]
                    else {
                        continue;
                    };
                    let c = func.dfg.resolve_aliases(sa[0]);
                    let Some(rs) = roots.get(&c) else {
                        continue;
                    };
                    if let Some(w) = decided(b, rs) {
                        edge_edits.push((i, di, ai, sa[if w { 1 } else { 2 }]));
                    }
                }
            }
        }
    }
    let mut n = 0;
    for (i, di, ai, v) in edge_edits {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[i]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[di];
        let mut at = 0;
        bc.update_args(&mut dfg.value_lists, |a| {
            let r = if at == ai { BlockArg::Value(v) } else { a };
            at += 1;
            r
        });
        n += 1;
    }
    // Use blocks of each select result (inst args and edge args alike:
    // an edge arg is evaluated where the edge is taken).
    let mut uses: FxHashMap<Value, FxHashSet<Block>> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                uses.entry(func.dfg.resolve_aliases(a))
                    .or_default()
                    .insert(b);
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        uses.entry(func.dfg.resolve_aliases(v))
                            .or_default()
                            .insert(b);
                    }
                }
            }
        }
    }
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let c = func.dfg.resolve_aliases(args[0]);
            let Some(rs) = roots.get(&c) else {
                continue;
            };
            let Some(us) = uses.get(&func.dfg.first_result(i)) else {
                continue;
            };
            let (mut want_t, mut want_f) = (0usize, 0usize);
            for &u in us {
                match decided(u, rs) {
                    Some(true) => want_t += 1,
                    Some(false) => want_f += 1,
                    None => {
                        want_t += usize::MAX / 2;
                        break;
                    }
                }
            }
            let arm = match (want_t, want_f) {
                (u, _) if u >= usize::MAX / 2 => continue,
                (0, f) if f > 0 => args[2],
                (t, 0) if t > 0 => args[1],
                _ => continue,
            };
            let res = func.dfg.first_result(i);
            func.dfg.clear_results(i);
            func.layout.remove_inst(i);
            func.dfg.change_to_alias(res, arm);
            n += 1;
        }
    }
    n
}

/// `load.notrap (select c, pa, pb)` → `select c, (load pa), (load pb)` —
/// speculating both loads lets them issue in parallel and feeds `cmov`
/// the values directly, instead of serializing pointer-select → load
/// (rustc's small_sort merge networks select between two element
/// pointers then load the winner). Speculating the non-taken arm is
/// only trap-safe if that address is dereferenceable anyway — require a
/// same-block sibling `load (select _, pb, pa)` covering the same two
/// addresses, so the pair already dereferences both unconditionally.
fn loadsel_pair(
    pos: &mut FuncCursor,
    inst: Inst,
    arg: Value,
    flags: cranelift_codegen::ir::MemFlags,
    offset: cranelift_codegen::ir::immediates::Offset32,
) -> bool {
    // Plain `load` only: the rewrite re-emits `load ty`, which for a
    // `uload8.i64`-style extending load would read 8 bytes, not 1.
    if !pos.func.dfg.mem_flags[flags].notrap() || pos.func.dfg.insts[inst].opcode() != Opcode::Load {
        return false;
    }
    let a = pos.func.dfg.resolve_aliases(arg);
    let Some(d) = pos.func.dfg.value_def(a).inst() else {
        return false;
    };
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: [c, pa, pb],
    } = pos.func.dfg.insts[d]
    else {
        return false;
    };
    let c = pos.func.dfg.resolve_aliases(c);
    let (pa, pb) = (
        pos.func.dfg.resolve_aliases(pa),
        pos.func.dfg.resolve_aliases(pb),
    );
    let b = pos.func.layout.inst_block(inst).unwrap();
    let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
    // Find the complementary sibling: a same-typed notrap load of
    // `select c, pb, pa` — same condition, swapped arms. The pair
    // picks opposite arms on every execution, so both `pa` and `pb`
    // get dereferenced unconditionally whenever this block runs.
    let mut sib = None;
    let mut sib_after = false;
    for i in pos.func.layout.block_insts(b) {
        if i == inst {
            sib_after = true;
            continue;
        }
        let InstructionData::Load {
            opcode: Opcode::Load,
            arg: a2,
            flags: f2,
            offset: o2,
        } = pos.func.dfg.insts[i]
        else {
            continue;
        };
        // Both halves are rebuilt from `inst`'s offset, so the sibling
        // must read the same field (core's sort9/swap_if_less pair a
        // key load at +0 with a +16 load of the same select).
        if !pos.func.dfg.mem_flags[f2].notrap() || o2 != offset {
            continue;
        }
        let Some(d2) = pos.func.dfg.resolved_value_def(a2).inst() else {
            continue;
        };
        let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: [c2, x, y],
        } = pos.func.dfg.insts[d2]
        else {
            continue;
        };
        let c2 = pos.func.dfg.resolve_aliases(c2);
        let x = pos.func.dfg.resolve_aliases(x);
        let y = pos.func.dfg.resolve_aliases(y);
        if c2 == c
            && x == pb
            && y == pa
            && pos.func.dfg.value_type(pos.func.dfg.first_result(i)) == ty
        {
            sib = Some(i);
            break;
        }
    }
    let Some(sib) = sib else {
        return false;
    };
    // Nothing memory-affecting may sit between the pair: a call or
    // store to `pa`/`pb` could change what the later load reads, and a
    // trap would leave the sibling unexecuted on paths where `inst`
    // runs — either way the arm's validity at the witness wouldn't
    // carry to the speculated load.
    let mut between = false;
    for i in pos.func.layout.block_insts(b) {
        if i == inst || i == sib {
            if between {
                break;
            }
            between = true;
            continue;
        }
        if between {
            let op = pos.func.dfg.insts[i].opcode();
            if op.can_store() || op.can_trap() || op.is_call() {
                return false;
            }
        }
    }
    let flags = pos.func.dfg.mem_flags[flags].clone();
    // Emit `iadd`-armed loads as `base + k`: the arm pointers are often
    // `noalias` scope roots (rustc seeds them when passing `&mut` into
    // noalias callees), so `load pa` keys an opaque root that forwards
    // with nothing, while `load base + k` unifies with the sibling
    // accesses and the network's own stores.
    let arm = |pos: &mut FuncCursor, a: Value| -> Option<(Value, i32)> {
        let mut a = a;
        let mut off = i64::from(i32::from(offset));
        for _ in 0..8 {
            let Some(i) = pos.func.dfg.value_def(a).inst() else {
                break;
            };
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = pos.func.dfg.insts[i]
            else {
                break;
            };
            let (x, y) = (
                pos.func.dfg.resolve_aliases(args[0]),
                pos.func.dfg.resolve_aliases(args[1]),
            );
            let (base, k) = if let Some(k) = iconst(pos.func, y) {
                (x, k)
            } else if let Some(k) = iconst(pos.func, x) {
                (y, k)
            } else {
                break;
            };
            a = base;
            off = off.wrapping_add(k);
        }
        Some((a, i32::try_from(off).ok()?))
    };
    let Some(((pa2, offa), (pb2, offb))) = arm(&mut *pos, pa).zip(arm(&mut *pos, pb)) else {
        return false;
    };
    pos.goto_inst(if sib_after { inst } else { sib });
    let la = pos.ins().load(ty, flags.clone(), pa2, offa);
    let lb = pos.ins().load(ty, flags, pb2, offb);
    // Rewrite each load of `select c, x, y` to `select c, (x==pa ? la :
    // lb), (y==pa ? la : lb)` — arm order preserved.
    for l in [inst, sib] {
        let ldef = pos
            .func
            .dfg
            .resolved_value_def(match pos.func.dfg.insts[l] {
                InstructionData::Load { arg, .. } => arg,
                _ => unreachable!(),
            })
            .inst()
            .unwrap();
        let InstructionData::Ternary {
            args: [c, x, y], ..
        } = pos.func.dfg.insts[ldef]
        else {
            unreachable!()
        };
        let (x, y) = (
            pos.func.dfg.resolve_aliases(x),
            pos.func.dfg.resolve_aliases(y),
        );
        let (tv, fv) = (if x == pa { la } else { lb }, if y == pa { la } else { lb });
        pos.func.replace(l).select(c, tv, fv);
    }
    pos.goto_inst(inst);
    true
}

/// Speculate both arms of `load.notrap (select c, pa, pb)` pairs into
/// `select c, (load pa), (load pb)`. Runs as its own late step too —
/// the compare-exchange diamonds only collapse into selects after
/// `fuse`/`sameargs`, well past `run`'s usual round.
pub fn loadsel(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            if let InstructionData::Load {
                arg, flags, offset, ..
            } = pos.func.dfg.insts[inst]
                && loadsel_pair(&mut pos, inst, arg, flags, offset)
            {
                n += 1;
            }
        }
    }
    n
}

/// `((x & m1) | c1) & m2 | c2 …` — field-merge chains collapse: `&`
/// distributes over `|`, so a `band`/`bor` chain of constants over one
/// base is `band x, M` + `bor K`. rustc builds packed enums field by
/// field — `ParseIntError` inside `str::parse` is
/// `x & ~0xff00 | 0x100 & ~0xff | 1` — and LLVM folds these to a single
/// mask+set pair where we ran four ALU ops per site.
/// `band (band x, k1), k2` → `band x, (k1&k2)` — associativity applied
/// to the *outer* inst only, so it fires even when the inner `band`
/// stays live for other uses (`bitmerge` requires the whole chain to
/// be single-use; rustc's frame-base `& -16` value feeding an `& 1`
/// niche-tag decode is shared by every stack access, so the chain
/// can't merge — but rewriting just the outer band still collapses
/// `band(band(x,-16),1)` to `band(x,0)` → `iconst 0`, which
/// `const_sweep` then turns into a dead `brif` arm — that kills the
/// duplicated dead `if` bodies rustc's enum niches leave on aligned
/// pointers). `bor`/`bxor` reassociate the same way (`|`/`-1`,
/// `^`/`0`…).
fn bandk(func: &mut Function) -> usize {
    let mut hits: Vec<(Inst, Value, u128, Opcode, Type, u32)> = Vec::new();
    let mut zeros: Vec<Inst> = Vec::new();
    // `band (bxor x,K), m` → `bxor (band x,m), K&m` entries.
    let mut bxors: Vec<(Inst, Value, u128, u128, Type, u32)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
                continue;
            };
            let fold = match opcode {
                Opcode::Band => |a: u128, b: u128| a & b,
                Opcode::Bor => |a: u128, b: u128| a | b,
                Opcode::Bxor => |a: u128, b: u128| a ^ b,
                _ => continue,
            };
            // outer = `op (x, k2)`; x's producer = same-op `(base, k1)`.
            let (x_arg, k2) = if let Some(k) = kval(func, args[1]) {
                (args[0], k)
            } else if let Some(k) = kval(func, args[0]) {
                (args[1], k)
            } else {
                continue;
            };
            let x = func.dfg.resolve_aliases(x_arg);
            let Some(d) = func.dfg.value_def(x).inst() else {
                continue;
            };
            let res = func.dfg.first_result(i);
            let ty = func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 128 {
                continue;
            }
            let w = ty.bits();
            let wm = u128::MAX >> (128 - w);
            // `band (stack_addr ss[+k]), m` with m's set bits entirely
            // below the slot's alignment is provably 0 — rustc's
            // `(&place as usize) & tag` niche decodes on aligned stack
            // slots produce exactly this and leave dead `brif` arms.
            if opcode == Opcode::Band {
                let mut sd: Option<(u64, i64)> = None; // (align, offset)
                match func.dfg.insts[d] {
                    InstructionData::StackAddr {
                        stack_slot, offset, ..
                    } => {
                        let a = 1u64
                            << func.sized_stack_slots[stack_slot].align_shift;
                        sd = Some((a, offset.into()));
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: a2,
                    } => {
                        for (slot_c, off_c) in [(a2[0], a2[1]), (a2[1], a2[0])] {
                            let sc = func.dfg.resolve_aliases(slot_c);
                            let Some(sd_i) = func.dfg.value_def(sc).inst()
                            else {
                                continue;
                            };
                            let Some(off) = iconst(func, off_c) else {
                                continue;
                            };
                            if let InstructionData::StackAddr {
                                stack_slot,
                                offset,
                                ..
                            } = func.dfg.insts[sd_i]
                            {
                                let a = 1u64
                                    << func.sized_stack_slots[stack_slot]
                                        .align_shift;
                                sd = Some((a, i64::from(offset) + off));
                                break;
                            }
                        }
                    }
                    _ => {}
                }
                if let Some((align, off)) = sd
                    && align > 0
                    && off % (align as i64) == 0
                    && k2 < align as u128
                {
                    zeros.push(i);
                    continue;
                }
            }
            let InstructionData::Binary {
                opcode: o2,
                args: a2,
            } = func.dfg.insts[d]
            else {
                continue;
            };
            // `band (bxor x,K), m` → `bxor (band x,m), K&m` — `band`
            // distributes over `xor` on the masked bits. The resulting
            // `bxor` then rides `icmp_eqfold`'s `x^K==C → x==C^K` fold
            // (UTF8-boundary `b&0xC0==0x80` shapes), so the `bxor` lands
            // for free inside an `icmp` rather than standing alone.
            if opcode == Opcode::Band && o2 == Opcode::Bxor {
                let (x, kk) = if let Some(k) = kval(func, a2[1]) {
                    (a2[0], k)
                } else if let Some(k) = kval(func, a2[0]) {
                    (a2[1], k)
                } else {
                    continue;
                };
                bxors.push((
                    i,
                    func.dfg.resolve_aliases(x),
                    k2,
                    (kk & k2) & wm,
                    ty,
                    w,
                ));
                continue;
            }
            if o2 != opcode {
                continue;
            }
            let (base, k1) = if let Some(k) = kval(func, a2[1]) {
                (a2[0], k)
            } else if let Some(k) = kval(func, a2[0]) {
                (a2[1], k)
            } else {
                continue;
            };
            let k = fold(k1, k2) & wm;
            if k == 0 && opcode == Opcode::Band {
                zeros.push(i);
            } else {
                hits.push((i, func.dfg.resolve_aliases(base), k, opcode, ty, w));
            }
        }
    }
    let n = hits.len() + zeros.len() + bxors.len();
    for i in zeros {
        let ty = func.dfg.value_type(func.dfg.first_result(i));
        let mut pos = FuncCursor::new(func).at_inst(i);
        if ty.bits() > 64 {
            // `iconst` tops out at i64 — an i128 zero is `iconcat 0, 0`.
            let lo = pos.ins().iconst(types::I64, 0);
            let hi = pos.ins().iconst(types::I64, 0);
            pos.func.replace(i).iconcat(lo, hi);
        } else {
            pos.func.replace(i).iconst(ty, 0);
        }
    }
    for (i, base, k, opcode, ty, w) in hits {
        if func.layout.inst_block(i).is_none() {
            continue;
        }
        let mut pos = FuncCursor::new(func).at_inst(i);
        let kv = kcon(&mut pos, ty, w, k);
        match opcode {
            Opcode::Band => pos.func.replace(i).band(base, kv),
            Opcode::Bor => pos.func.replace(i).bor(base, kv),
            _ => pos.func.replace(i).bxor(base, kv),
        };
    }
    for (i, x, m, km, ty, w) in bxors {
        if func.layout.inst_block(i).is_none() {
            continue;
        }
        let mut pos = FuncCursor::new(func).at_inst(i);
        let mv = kcon(&mut pos, ty, w, m);
        let nb = pos.ins().band(x, mv);
        let kv = kcon(&mut pos, ty, w, km);
        pos.func.replace(i).bxor(nb, kv);
    }
    n
}

fn bitmerge(func: &mut Function) -> usize {
    let uses = use_counts(func);
    let mut hits = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
                continue;
            };
            if !matches!(opcode, Opcode::Band | Opcode::Bor) {
                continue;
            }
            let res = func.dfg.first_result(i);
            let ty = func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 128 {
                continue;
            }
            // Walk the chain inward from `i`: each link is a single-use
            // band/bor with one constant operand; the walk stops at the
            // first operand that isn't (the base).
            let mut best = None;
            for ci in [1usize, 0] {
                let Some(k0) = ceval(func, args[ci], 6) else {
                    continue;
                };
                let mut links = vec![(i, opcode, k0)];
                let mut base = func.dfg.resolve_aliases(args[1 - ci]);
                loop {
                    let Some(d) = func.dfg.value_def(base).inst() else {
                        break;
                    };
                    let InstructionData::Binary {
                        opcode: o2,
                        args: a2,
                    } = func.dfg.insts[d]
                    else {
                        break;
                    };
                    if !matches!(o2, Opcode::Band | Opcode::Bor)
                        || uses.get(&base).copied().unwrap_or(0) != 1
                    {
                        break;
                    }
                    let (k2, other) = if let Some(k) = ceval(func, a2[1], 6) {
                        (k, a2[0])
                    } else if let Some(k) = ceval(func, a2[0], 6) {
                        (k, a2[1])
                    } else {
                        break;
                    };
                    links.push((d, o2, k2));
                    base = func.dfg.resolve_aliases(other);
                }
                // ≥3 links always wins (≥3 insts → ≤2); a 2-link chain
                // wins only when it's the same op twice — `x&m1 &m2` →
                // `x & m1&m2`, `x|k1 |k2` → `x | k1|k2` (the `&31 &7`
                // decode masks, `&255 &1` flag tests) — a mixed
                // `&/|` pair re-emits as two insts anyway.
                if links.len() >= 3 || (links.len() == 2 && links[0].1 == links[1].1) {
                    best = Some((links, base));
                    break;
                }
            }
            let Some((links, base)) = best else { continue };
            let (mut msk, mut acc) = (u128::MAX, 0u128);
            for (_, op, k) in links.iter().rev() {
                if *op == Opcode::Band {
                    msk &= k;
                    acc &= k;
                } else {
                    acc |= k;
                }
            }
            let w = ty.bits();
            let wm = u128::MAX >> (128 - w);
            hits.push((i, links, base, msk & wm, acc & wm, ty, w));
        }
    }
    let n = hits.len();
    let mut dead: Vec<Inst> = Vec::new();
    for (i, links, base, msk, acc, ty, w) in hits {
        // A later hit's chain can contain an earlier hit's head (nested
        // chains); skip insts already folded away.
        if func.layout.inst_block(i).is_none() {
            continue;
        }
        let mut cur = FuncCursor::new(func).at_inst(i);
        let res = cur.func.dfg.first_result(i);
        let base = cur.func.dfg.resolve_aliases(base);
        let wm = u128::MAX >> (128 - w);
        if msk == wm && acc == 0 {
            cur.func.dfg.clear_results(i);
            cur.func.layout.remove_inst(i);
            cur.func.dfg.change_to_alias(res, base);
        } else if msk == wm {
            let ak = kcon(&mut cur, ty, w, acc);
            cur.func.replace(i).bor(base, ak);
        } else if acc == 0 {
            let mk = kcon(&mut cur, ty, w, msk);
            cur.func.replace(i).band(base, mk);
        } else {
            let mk = kcon(&mut cur, ty, w, msk);
            let nb = cur.ins().band(base, mk);
            let ak = kcon(&mut cur, ty, w, acc);
            cur.func.replace(i).bor(nb, ak);
        }
        dead.extend(links[1..].iter().map(|(d, ..)| *d));
    }
    reap_dead(func, &dead);
    n
}

/// Returns the number of rewrites.
/// `bitcast.T (bitcast.U x)` with `x: T` and both casts in one byte order
/// is `x` (`PLIRON_BITCAST2=1`). The vector truncation lowering ends in
/// `bitcast.i8x8 (extractlane.i64 ..)` and memchr's `vreinterpret_u64_u8`
/// casts it straight back: with the round trip in the way, aarch64 lowered
/// the inner cast with the `movi; and; sqxtun` rule before the `shrn` rule
/// for the `extractlane` could match (the NEON match mask in every
/// `memchr` call).
pub fn bitcast_pairs(func: &mut Function) -> usize {
    bitcast_pairs_with(func, pliron_cfg::env_is("PLIRON_BITCAST_CHAIN", "1"))
}

/// `bitcast_pairs`; `chain` (`PLIRON_BITCAST_CHAIN`, default on since
/// 2026-12-25, `=0` off): `bitcast.T (bitcast.U x)` with `x: V != T`, both
/// casts little-endian, is `bitcast.T x` (the bytes are only reread), so a chain of any length ends at its
/// source and a pair whose ends agree folds. `vmull_p64` returns `p128`:
/// `a64_pmull`'s `i64x2` went `bitcast.i8x16`, `bitcast.i128` (stdarch's
/// transmute) and `bitcast.i64x2` (`vreinterpretq_u64_p128`), and the
/// `i128` in the middle is a GPR pair on aarch64 (crc32fast's PMULL folds:
/// four `mov`s and two `fmov`s a multiply).
pub fn bitcast_pairs_with(func: &mut Function, chain: bool) -> usize {
    let little = |f: &MemFlagsData| f.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Little);
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::LoadNoOffset { opcode: Opcode::Bitcast, flags: f1, arg } = pos.func.dfg.insts[inst] else {
                continue;
            };
            let a = pos.func.dfg.resolve_aliases(arg);
            let Some(d) = pos.func.dfg.value_def(a).inst() else { continue };
            let InstructionData::LoadNoOffset { opcode: Opcode::Bitcast, flags: f2, arg: x } = pos.func.dfg.insts[d] else {
                continue;
            };
            let x = pos.func.dfg.resolve_aliases(x);
            let res = pos.func.dfg.first_result(inst);
            if pos.func.dfg.mem_flags[f1] != pos.func.dfg.mem_flags[f2] {
                continue;
            }
            if pos.func.dfg.value_type(x) != pos.func.dfg.value_type(res) {
                if chain && little(&pos.func.dfg.mem_flags[f1]) && pliron_cfg::bisect("bitcast2") {
                    pos.func.dfg.inst_args_mut(inst)[0] = x;
                    n += 1;
                }
                continue;
            }
            if !pliron_cfg::bisect("bitcast2") {
                continue;
            }
            pos.func.dfg.clear_results(inst);
            pos.remove_inst_and_step_back();
            pos.func.dfg.change_to_alias(res, x);
            n += 1;
        }
    }
    n
}

/// `insertlane(... insertlane(base, extractlane(src, 0), 0) ..., extractlane(src, N-1), N-1)`
/// with `src` and the result sharing the same vector type simplifies to `src`
/// (`PLIRON_VREBUILD_ID=1`). Rust's `core::simd` mask-select lowerings on wasm
/// and SSE2 rebuild the comparison mask lane by lane into `vconst 0` before
/// feeding `bitselect`.
pub fn vrebuild_id(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                args: [base, lane_v],
                imm: lane,
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            let res = pos.func.dfg.first_result(inst);
            let vt = pos.func.dfg.value_type(res);
            let lc = vt.lane_count();
            if lc == 0 || lc > 64 {
                continue;
            }
            let lane_v = pos.func.dfg.resolve_aliases(lane_v);
            let Some(ex) = pos.func.dfg.value_def(lane_v).inst() else {
                continue;
            };
            let InstructionData::BinaryImm8 {
                opcode: Opcode::Extractlane,
                arg: src,
                imm: ex_lane,
            } = pos.func.dfg.insts[ex]
            else {
                continue;
            };
            if ex_lane != lane {
                continue;
            }
            let src = pos.func.dfg.resolve_aliases(src);
            if pos.func.dfg.value_type(src) != vt {
                continue;
            }
            let full_mask: u64 = if lc == 64 { u64::MAX } else { (1u64 << lc) - 1 };
            let mut seen: u64 = 1u64 << lane;
            let mut cur = pos.func.dfg.resolve_aliases(base);
            let mut steps = 1u32;
            while seen != full_mask && steps < lc {
                let Some(ci) = pos.func.dfg.value_def(cur).inst() else {
                    break;
                };
                let InstructionData::TernaryImm8 {
                    opcode: Opcode::Insertlane,
                    args: [next_base, lv],
                    imm: l,
                } = pos.func.dfg.insts[ci]
                else {
                    break;
                };
                if l >= lc as u8 {
                    break;
                }
                if (seen & (1u64 << l)) == 0 {
                    let lv = pos.func.dfg.resolve_aliases(lv);
                    let Some(ei) = pos.func.dfg.value_def(lv).inst() else {
                        break;
                    };
                    let InstructionData::BinaryImm8 {
                        opcode: Opcode::Extractlane,
                        arg: esrc,
                        imm: el,
                    } = pos.func.dfg.insts[ei]
                    else {
                        break;
                    };
                    if el != l || pos.func.dfg.resolve_aliases(esrc) != src {
                        break;
                    }
                    seen |= 1u64 << l;
                }
                cur = pos.func.dfg.resolve_aliases(next_base);
                steps += 1;
            }
            if seen != full_mask || !pliron_cfg::bisect("vrebuild_id") {
                continue;
            }
            pos.func.dfg.clear_results(inst);
            pos.remove_inst_and_step_back();
            pos.func.dfg.change_to_alias(res, src);
            n += 1;
        }
    }
    n
}

fn peek_bitcast(func: &Function, mut v: Value) -> Value {
    for _ in 0..8 {
        v = func.dfg.resolve_aliases(v);
        let Some(inst) = func.dfg.value_def(v).inst() else {
            break;
        };
        match func.dfg.insts[inst] {
            InstructionData::LoadNoOffset {
                opcode: Opcode::Bitcast,
                arg,
                ..
            } => v = arg,
            _ => break,
        }
    }
    v
}

fn scalar_const_lane_bytes(func: &Function, v: Value, lane_bytes: usize) -> Option<[u8; 8]> {
    let v = peek_bitcast(func, v);
    let inst = func.dfg.value_def(v).inst()?;
    let mut out = [0u8; 8];
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => {
            let b = imm.bits().to_le_bytes();
            out[..lane_bytes].copy_from_slice(&b[..lane_bytes]);
        }
        InstructionData::UnaryIeee16 {
            opcode: Opcode::F16const,
            imm,
        } if lane_bytes == 2 => {
            out[..2].copy_from_slice(&imm.bits().to_le_bytes());
        }
        InstructionData::UnaryIeee32 {
            opcode: Opcode::F32const,
            imm,
        } if lane_bytes == 4 => {
            out[..4].copy_from_slice(&imm.bits().to_le_bytes());
        }
        InstructionData::UnaryIeee64 {
            opcode: Opcode::F64const,
            imm,
        } if lane_bytes == 8 => {
            out[..8].copy_from_slice(&imm.bits().to_le_bytes());
        }
        _ => return None,
    }
    Some(out)
}

/// Fold a complete 128-bit `insertlane` chain whose lanes are all compile-time
/// constants (with a `vconst` or constant `splat` base, or every lane overwritten)
/// into one `vconst` (`PLIRON_VCONST_INSERT=1`). Avoids materializing constant
/// vectors via scalar `mov`/`fmov`/`mov.h` chains (e.g. CubeCL's `compute_direct`
/// `f16` seed vectors `s0..s3`).
pub fn vconst_insert(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                ..
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            let res = pos.func.dfg.first_result(inst);
            let vt = pos.func.dfg.value_type(res);
            let lc = vt.lane_count();
            let lane_bytes = vt.lane_type().bytes() as usize;
            if vt.bytes() != 16 || lc == 0 || lc > 16 || lane_bytes == 0 || lane_bytes > 8 {
                continue;
            }
            let full_mask: u32 = (1u32 << lc) - 1;
            let mut seen: u32 = 0;
            let mut bytes = [0u8; 16];
            let mut cur = res;
            let mut ok = true;
            let mut steps = 0u32;
            while seen != full_mask && steps <= lc {
                let c = peek_bitcast(pos.func, cur);
                let Some(ci) = pos.func.dfg.value_def(c).inst() else {
                    ok = false;
                    break;
                };
                match pos.func.dfg.insts[ci] {
                    InstructionData::TernaryImm8 {
                        opcode: Opcode::Insertlane,
                        args: [next_base, lv],
                        imm: l,
                    } => {
                        let cvt = pos.func.dfg.value_type(c);
                        if cvt.lane_count() != lc || (l as u32) >= lc {
                            ok = false;
                            break;
                        }
                        if (seen & (1u32 << l)) == 0 {
                            let Some(lb) = scalar_const_lane_bytes(pos.func, lv, lane_bytes) else {
                                ok = false;
                                break;
                            };
                            let off = (l as usize) * lane_bytes;
                            bytes[off..off + lane_bytes].copy_from_slice(&lb[..lane_bytes]);
                            seen |= 1u32 << l;
                        }
                        cur = next_base;
                    }
                    InstructionData::UnaryConst {
                        opcode: Opcode::Vconst,
                        constant_handle,
                    } => {
                        let data = pos.func.dfg.constants.get(constant_handle).as_slice();
                        if data.len() != 16 {
                            ok = false;
                            break;
                        }
                        for l in 0..lc as usize {
                            if (seen & (1u32 << l)) == 0 {
                                let off = l * lane_bytes;
                                bytes[off..off + lane_bytes]
                                    .copy_from_slice(&data[off..off + lane_bytes]);
                                seen |= 1u32 << l;
                            }
                        }
                        break;
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Splat,
                        arg: sv,
                    } => {
                        let s_bytes = pos.func.dfg.value_type(sv).bytes() as usize;
                        if s_bytes != lane_bytes {
                            ok = false;
                            break;
                        }
                        let Some(lb) = scalar_const_lane_bytes(pos.func, sv, lane_bytes) else {
                            ok = false;
                            break;
                        };
                        for l in 0..lc as usize {
                            if (seen & (1u32 << l)) == 0 {
                                let off = l * lane_bytes;
                                bytes[off..off + lane_bytes].copy_from_slice(&lb[..lane_bytes]);
                                seen |= 1u32 << l;
                            }
                        }
                        break;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
                steps += 1;
            }
            if !ok || seen != full_mask || !pliron_cfg::bisect("vconst_insert") {
                continue;
            }
            let h = pos.func.dfg.constants.insert(bytes.to_vec().into());
            pos.func.dfg.insts[inst] = InstructionData::UnaryConst {
                opcode: Opcode::Vconst,
                constant_handle: h,
            };
            n += 1;
        }
    }
    n
}

/// When a chain of single-use `insertlane`s overwrites every lane of a
/// 128-bit vector, replace the innermost `insertlane`'s base operand with a
/// fresh `vconst 0` (`PLIRON_VOVERWRITE_DEAD=1`). This severs dead loop-carried
/// accumulator vectors (e.g. CubeCL `copy_perpendicular` 16×16 transpose, where
/// 64 `f32x4` block params initialized to `Vector::empty()` stayed live across
/// the whole loop despite every lane being overwritten each iteration).
pub fn voverwrite_dead(func: &mut Function) -> usize {
    let mut ins_uses: FxHashMap<Value, u32> = FxHashMap::default();
    let mut ins_block: FxHashMap<Inst, Block> = FxHashMap::default();
    for bb in func.layout.blocks() {
        for inst in func.layout.block_insts(bb) {
            if func.dfg.insts[inst].opcode() == Opcode::Insertlane {
                ins_block.insert(inst, bb);
            }
            for &a in func.dfg.inst_args(inst) {
                let a = func.dfg.resolve_aliases(a);
                if func.dfg.value_type(a).is_vector() {
                    *ins_uses.entry(a).or_insert(0) += 1;
                }
            }
        }
    }
    let mut edits: Vec<(Inst, cranelift_codegen::ir::Type)> = Vec::new();
    for bb in func.layout.blocks() {
        for inst in func.layout.block_insts(bb) {
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                args: [base, _],
                imm: l0,
            } = func.dfg.insts[inst]
            else {
                continue;
            };
            let res = func.dfg.first_result(inst);
            let vt = func.dfg.value_type(res);
            let lc = vt.lane_count();
            if vt.bytes() != 16 || lc == 0 || lc > 16 || (l0 as u32) >= lc {
                continue;
            }
            let full_mask: u32 = (1u32 << lc) - 1;
            let mut seen: u32 = 1u32 << l0;
            let mut cur_val = func.dfg.resolve_aliases(base);
            let mut innermost = inst;
            let mut ok = true;
            let mut steps = 1u32;
            while seen != full_mask && steps <= lc {
                if ins_uses.get(&cur_val).copied().unwrap_or(0) != 1 {
                    ok = false;
                    break;
                }
                let Some(ci) = func.dfg.value_def(cur_val).inst() else {
                    ok = false;
                    break;
                };
                if ins_block.get(&ci) != Some(&bb) {
                    ok = false;
                    break;
                }
                let InstructionData::TernaryImm8 {
                    opcode: Opcode::Insertlane,
                    args: [next_base, _],
                    imm: l,
                } = func.dfg.insts[ci]
                else {
                    ok = false;
                    break;
                };
                if (l as u32) >= lc {
                    ok = false;
                    break;
                }
                seen |= 1u32 << l;
                innermost = ci;
                cur_val = func.dfg.resolve_aliases(next_base);
                steps += 1;
            }
            if !ok || seen != full_mask {
                continue;
            }
            // Don't rewrite if the base is already a vconst.
            let already_vconst = func.dfg.value_def(cur_val).inst().is_some_and(|bi| {
                func.dfg.insts[bi].opcode() == Opcode::Vconst
            });
            if already_vconst || !pliron_cfg::bisect("voverwrite_dead") {
                continue;
            }
            edits.push((innermost, vt));
        }
    }
    let mut n = 0;
    let mut zeros: FxHashMap<(Block, cranelift_codegen::ir::Type), Value> = FxHashMap::default();
    let mut pos = FuncCursor::new(func);
    for (innermost, vt) in edits {
        let Some(bb) = pos.func.layout.inst_block(innermost) else {
            continue;
        };
        let z = if let Some(&z) = zeros.get(&(bb, vt)) {
            z
        } else {
            let h = pos.func.dfg.constants.insert(vec![0u8; 16].into());
            pos.goto_first_insertion_point(bb);
            let zv = pos.ins().vconst(vt, h);
            zeros.insert((bb, vt), zv);
            zv
        };
        pos.func.dfg.inst_args_mut(innermost)[0] = z;
        n += 1;
    }
    n
}

/// Trace `v = extractlane(mid, el)` back to `(src, src_lane)`, peeking through
/// an `insertlane` chain on `mid` when lane `el` was itself copied from an
/// `extractlane(src, src_lane)`. Accepts either low-half (`el == l`, including
/// through an intermediate 64-bit vector) or direct high-half (`el == l + lc`)
/// extracts.
fn trace_extract(func: &Function, v: Value, l: u8, lc: u8) -> Option<(Value, u8)> {
    let v = func.dfg.resolve_aliases(v);
    let ei = func.dfg.value_def(v).inst()?;
    let InstructionData::BinaryImm8 {
        opcode: Opcode::Extractlane,
        arg: mid,
        imm: el,
    } = func.dfg.insts[ei]
    else {
        return None;
    };
    if el != l && el != l.wrapping_add(lc) {
        return None;
    }
    let mut cur = func.dfg.resolve_aliases(mid);
    let mid_lc = func.dfg.value_type(cur).lane_count();
    let mut depth = 0u32;
    while depth < mid_lc {
        let Some(ci) = func.dfg.value_def(cur).inst() else {
            break;
        };
        let InstructionData::TernaryImm8 {
            opcode: Opcode::Insertlane,
            args: [base, lv],
            imm: il,
        } = func.dfg.insts[ci]
        else {
            break;
        };
        if il == el {
            let lv = func.dfg.resolve_aliases(lv);
            let ei2 = func.dfg.value_def(lv).inst()?;
            let InstructionData::BinaryImm8 {
                opcode: Opcode::Extractlane,
                arg: src,
                imm: sl,
            } = func.dfg.insts[ei2]
            else {
                return None;
            };
            return Some((func.dfg.resolve_aliases(src), sl));
        }
        cur = func.dfg.resolve_aliases(base);
        depth += 1;
    }
    Some((func.dfg.resolve_aliases(mid), el))
}

/// Recognize an `insertlane` chain building a 128-bit vector whose every lane
/// `0..N` is `uextend`/`sextend` of `extractlane(src, lane)` (low half) or
/// `extractlane(src, lane + N)` (high half) from a 128-bit vector `src` with
/// `2*N` lanes of half width, and fold it to `uwiden_{low,high}` /
/// `swiden_{low,high}` (`PLIRON_VWIDEN_ID=1`). Handles an intermediate
/// 64-bit `insertlane` chain (as emitted for `core::arch::wasm32`
/// `u16x8_extend_{low,high}_u8x16` and `u32x4_extend_{low,high}_u16x8`).
pub fn vwiden_id(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                args: [_, _],
                imm: top_lane,
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            let res = pos.func.dfg.first_result(inst);
            let rt = pos.func.dfg.value_type(res);
            if !rt.is_vector() || rt.bits() != 128 || !rt.lane_type().is_int() {
                continue;
            }
            let lc = rt.lane_count();
            if lc == 0 || lc > 8 {
                continue;
            }
            let full_mask: u32 = (1u32 << lc) - 1;
            let mut seen: u32 = 0;
            let mut cur_val = res;
            let mut ext_op: Option<Opcode> = None;
            let mut src_vec: Option<Value> = None;
            let mut high_half: Option<bool> = None;
            let mut ok = true;
            let mut steps = 0u32;
            let _ = top_lane;
            while seen != full_mask && steps < lc {
                let Some(ci) = pos.func.dfg.value_def(cur_val).inst() else {
                    ok = false;
                    break;
                };
                let InstructionData::TernaryImm8 {
                    opcode: Opcode::Insertlane,
                    args: [next_base, lv],
                    imm: l,
                } = pos.func.dfg.insts[ci]
                else {
                    ok = false;
                    break;
                };
                if l as u32 >= lc {
                    ok = false;
                    break;
                }
                if (seen & (1u32 << l)) == 0 {
                    let lv = pos.func.dfg.resolve_aliases(lv);
                    let Some(ei) = pos.func.dfg.value_def(lv).inst() else {
                        ok = false;
                        break;
                    };
                    let InstructionData::Unary { opcode: op, arg: ev } = pos.func.dfg.insts[ei]
                    else {
                        ok = false;
                        break;
                    };
                    if !matches!(op, Opcode::Uextend | Opcode::Sextend) {
                        ok = false;
                        break;
                    }
                    let Some((s, sl)) = trace_extract(pos.func, ev, l, lc as u8) else {
                        ok = false;
                        break;
                    };
                    let st = pos.func.dfg.value_type(s);
                    if !st.is_vector()
                        || st.bits() != 128
                        || !st.lane_type().is_int()
                        || st.lane_count() != lc * 2
                        || st.lane_bits() * 2 != rt.lane_bits()
                    {
                        ok = false;
                        break;
                    }
                    let is_high = if sl == l {
                        false
                    } else if sl == l + lc as u8 {
                        true
                    } else {
                        ok = false;
                        break;
                    };
                    match (ext_op, src_vec, high_half) {
                        (None, None, None) => {
                            ext_op = Some(op);
                            src_vec = Some(s);
                            high_half = Some(is_high);
                        }
                        (Some(eo), Some(sv), Some(hh))
                            if eo == op && sv == s && hh == is_high => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                    seen |= 1u32 << l;
                }
                cur_val = pos.func.dfg.resolve_aliases(next_base);
                steps += 1;
            }
            if !ok || seen != full_mask {
                continue;
            }
            let (Some(eo), Some(s), Some(hh)) = (ext_op, src_vec, high_half) else {
                continue;
            };
            if !pliron_cfg::bisect("vwiden_id") {
                continue;
            }
            match (eo, hh) {
                (Opcode::Uextend, false) => {
                    pos.func.replace(inst).uwiden_low(s);
                }
                (Opcode::Uextend, true) => {
                    pos.func.replace(inst).uwiden_high(s);
                }
                (Opcode::Sextend, false) => {
                    pos.func.replace(inst).swiden_low(s);
                }
                (Opcode::Sextend, true) => {
                    pos.func.replace(inst).swiden_high(s);
                }
                _ => unreachable!(),
            }
            n += 1;
        }
    }
    n
}

/// Split a 128-bit `notrap` vector `Load` whose *only* uses (optionally
/// through single-use 128-bit `Bitcast`s) are `Extractlane`s of at most 2
/// distinct 32/64-bit scalar lanes into scalar `Load`s placed at the original
/// `Load` site (`PLIRON_EXTRACTLANE_LOAD=1`).
///
/// Eliminates vector-load + cross-domain `vpextrq`/`pextrd` transfers (allowing
/// x86-64 `add mem, reg` folding when no store intervenes) and removes vector
/// types from otherwise-scalar loops (e.g. `sha512::process_second_block`) so
/// `punroll` can unroll them. Strictly linear `O(N)`.
pub fn extractlane_load(func: &mut Function) -> usize {
    use cranelift_codegen::ir::{Endianness, MemFlagsData};
    // Map each eligible 128-bit vector Load result -> (load_inst, flags_data, addr, offset).
    let mut loads: FxHashMap<Value, (Inst, MemFlagsData, Value, i32)> = FxHashMap::default();
    // Map 128-bit Bitcast result -> (bc_inst, root_load_val).
    let mut bcasts: FxHashMap<Value, (Inst, Value)> = FxHashMap::default();
    let mut order: Vec<Value> = Vec::new();

    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            match func.dfg.insts[inst] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    flags,
                    offset,
                } => {
                    let fd = func.dfg.mem_flags[flags];
                    if fd.notrap()
                        && !fd.volatile()
                        && fd.endianness(Endianness::Little) == Endianness::Little
                    {
                        let res = func.dfg.first_result(inst);
                        let vt = func.dfg.value_type(res);
                        if vt.is_vector() && vt.bytes() == 16 {
                            loads.insert(res, (inst, fd, arg, i32::from(offset)));
                            order.push(res);
                        }
                    }
                }
                InstructionData::LoadNoOffset {
                    opcode: Opcode::Bitcast,
                    arg,
                    flags,
                } => {
                    let fd = func.dfg.mem_flags[flags];
                    if fd.endianness(Endianness::Little) == Endianness::Little {
                        let a = func.dfg.resolve_aliases(arg);
                        if loads.contains_key(&a) {
                            let res = func.dfg.first_result(inst);
                            let vt = func.dfg.value_type(res);
                            if vt.is_vector() && vt.bytes() == 16 {
                                bcasts.insert(res, (inst, a));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if loads.is_empty() {
        return 0;
    }

    // Collect every use of every tracked load / bitcast in one linear pass.
    let mut disq: FxHashSet<Value> = FxHashSet::default();
    // root_load_val -> Vec<(extract_inst, extract_res, lane_ty, byte_off)>
    let mut extracts: FxHashMap<Value, Vec<(Inst, Value, Type, i32)>> = FxHashMap::default();
    let mut all_bcs: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
    for &(bci, root) in bcasts.values() {
        all_bcs.entry(root).or_default().push(bci);
    }

    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            // Skip bitcasts that are themselves tracked pass-throughs.
            if let Some(&res) = func.dfg.inst_results(inst).first()
                && bcasts.contains_key(&res)
            {
                continue;
            }
            if let InstructionData::BinaryImm8 {
                opcode: Opcode::Extractlane,
                arg,
                imm,
            } = func.dfg.insts[inst]
            {
                let a = func.dfg.resolve_aliases(arg);
                let root = if loads.contains_key(&a) {
                    Some(a)
                } else {
                    bcasts.get(&a).map(|&(_, r)| r)
                };
                if let Some(root) = root {
                    let res = func.dfg.first_result(inst);
                    let lt = func.dfg.value_type(res);
                    if matches!(lt, types::I32 | types::I64 | types::F32 | types::F64) {
                        let byte_off = (imm as i32) * (lt.bytes() as i32);
                        if byte_off >= 0 && byte_off + (lt.bytes() as i32) <= 16 {
                            extracts.entry(root).or_default().push((inst, res, lt, byte_off));
                            continue;
                        }
                    }
                    disq.insert(root);
                    continue;
                }
            }
            for v in func.dfg.inst_values(inst) {
                let a = func.dfg.resolve_aliases(v);
                if loads.contains_key(&a) {
                    disq.insert(a);
                } else if let Some(&(_, root)) = bcasts.get(&a) {
                    disq.insert(root);
                }
            }
        }
    }

    let mut n = 0usize;
    let mut bcs_to_drop: Vec<Inst> = Vec::new();
    for root in order {
        if disq.contains(&root) {
            continue;
        }
        let Some(exs) = extracts.get(&root) else {
            continue;
        };
        if exs.is_empty() {
            continue;
        }
        let (load_inst, flags, addr, base_off) = loads[&root];
        let mut distinct: Vec<(Type, i32)> = Vec::with_capacity(2);
        let mut ok = true;
        for &(_, _, lt, boff) in exs {
            if base_off.checked_add(boff).is_none() {
                ok = false;
                break;
            }
            if !distinct.contains(&(lt, boff)) {
                distinct.push((lt, boff));
                if distinct.len() > 2 {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || !pliron_cfg::bisect("extractlane_load") {
            continue;
        }
        let addr_r = func.dfg.resolve_aliases(addr);
        let mut emitted: Vec<(Type, i32, Value)> = Vec::with_capacity(2);
        {
            let mut pos = FuncCursor::new(func).at_inst(load_inst);
            for &(lt, boff) in &distinct {
                let sv = pos.ins().load(lt, flags, addr_r, base_off + boff);
                emitted.push((lt, boff, sv));
            }
        }
        for &(ei, er, lt, boff) in exs {
            let sv = emitted
                .iter()
                .find(|&&(t, o, _)| t == lt && o == boff)
                .unwrap()
                .2;
            func.dfg.clear_results(ei);
            func.layout.remove_inst(ei);
            func.dfg.change_to_alias(er, sv);
        }
        if let Some(bcs) = all_bcs.get(&root) {
            for &bci in bcs {
                bcs_to_drop.push(bci);
            }
        }
        func.dfg.clear_results(load_inst);
        func.layout.remove_inst(load_inst);
        n += 1;
    }
    // Remove dead tracked bitcasts (deduplicated; reverse order handles chains).
    bcs_to_drop.sort_unstable_by_key(|i| i.as_u32());
    bcs_to_drop.dedup();
    for bci in bcs_to_drop.into_iter().rev() {
        if func.layout.inst_block(bci).is_some() {
            // Check no remaining uses in case a chained bitcast is still alive.
            func.dfg.clear_results(bci);
            func.layout.remove_inst(bci);
        }
    }
    n
}

/// Intra-block sink of single-use scalar `notrap` loads right before their
/// single same-block use when no store/call/trap/side-effect intervenes
/// (`PLIRON_X64_LOADSINK_USE=1`, x86-64 only, post-`egraph2`).
///
/// Cranelift's `egraph2` elaborator schedules all `notrap` loads as early as
/// their address is available (top of block), which both bloats live ranges in
/// unrolled blocks (forcing stack spills on x86-64's 15 GPRs) and bumps
/// Cranelift's per-load effect color so earlier loads fail `sinkable_load`'s
/// `src_color + 1 == cur_color` check and cannot fold into `add/cmp/xor mem, reg`.
/// Moving each single-use load immediately before its sole consumer restores
/// memory-operand folding and collapses live ranges. Strictly linear `O(N)`.
pub fn x64_sink_loads_to_use(func: &mut Function) -> usize {
    // Pass 1: record eligible non-volatile `notrap` 32/64-bit scalar loads.
    let mut tracked: FxHashMap<Value, (Block, Inst)> = FxHashMap::default();
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            if let InstructionData::Load {
                opcode: Opcode::Load,
                flags,
                ..
            } = func.dfg.insts[inst]
            {
                let fd = func.dfg.mem_flags[flags];
                if fd.notrap() && !fd.volatile() {
                    let res = func.dfg.first_result(inst);
                    let ty = func.dfg.value_type(res);
                    if matches!(ty, types::I32 | types::I64 | types::F32 | types::F64) {
                        tracked.insert(res, (b, inst));
                    }
                }
            }
        }
    }
    if tracked.is_empty() {
        return 0;
    }

    // Pass 2: count all uses across the entire function and record sole user.
    let mut uses: FxHashMap<Value, (u32, Block, Inst)> = FxHashMap::default();
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(inst) {
                let rv = func.dfg.resolve_aliases(v);
                if tracked.contains_key(&rv) {
                    uses.entry(rv)
                        .and_modify(|e| e.0 = e.0.saturating_add(1))
                        .or_insert((1, b, inst));
                }
            }
        }
    }

    // Pass 3: per block, track memory/effect epochs and count loads per epoch,
    // and sink eligible loads in reverse block order only when:
    //  (a) the sole consumer is an x86-64 memory-operand-foldable ALU/cmp op,
    //  (b) the effect-free epoch has >= 4 loads AND the load sits >= 8 insts
    //      before its consumer (the hoisted-load spill regime of unrolled
    //      blocks like `sha512`, not short 2-load scan/DFA blocks where
    //      extending an address operand's live range hurts register pressure),
    //  (c) the load's address is a plain base or `base + const` (so sinking
    //      never extends a 2-register indexed address's live range).
    let is_foldable_use = |func: &Function, u_inst: Inst, val: Value| -> bool {
        match func.dfg.insts[u_inst] {
            InstructionData::Binary { opcode, args } => match opcode {
                Opcode::Iadd
                | Opcode::Band
                | Opcode::Bor
                | Opcode::Bxor
                | Opcode::Imul
                | Opcode::Fadd
                | Opcode::Fmul => true,
                Opcode::Isub | Opcode::Fsub | Opcode::Fdiv => {
                    func.dfg.resolve_aliases(args[1]) == val
                }
                _ => false,
            },
            InstructionData::IntCompare { .. } | InstructionData::FloatCompare { .. } => true,
            _ => false,
        }
    };
    let is_simple_addr = |func: &Function, l_inst: Inst| -> bool {
        let InstructionData::Load { arg, .. } = func.dfg.insts[l_inst] else {
            return false;
        };
        let a = func.dfg.resolve_aliases(arg);
        let Some(ai) = func.dfg.value_def(a).inst() else {
            return true; // block param
        };
        match func.dfg.insts[ai] {
            InstructionData::StackAddr { .. } => true,
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [x, y],
            } => {
                let is_ic = |v: Value| {
                    func.dfg
                        .value_def(func.dfg.resolve_aliases(v))
                        .inst()
                        .is_some_and(|ii| {
                            matches!(
                                func.dfg.insts[ii],
                                InstructionData::UnaryImm {
                                    opcode: Opcode::Iconst,
                                    ..
                                }
                            )
                        })
                };
                is_ic(x) || is_ic(y)
            }
            _ => false,
        }
    };
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut moved = 0usize;
    for b in blocks {
        let mut epoch = 0usize;
        let mut epoch_loads: Vec<u32> = vec![0];
        let mut pos_info: FxHashMap<Inst, (usize, usize)> = FxHashMap::default();
        let mut cands: Vec<(Inst, Inst)> = Vec::new();
        for (pos, inst) in func.layout.block_insts(b).enumerate() {
            pos_info.insert(inst, (pos, epoch));
            let op = func.dfg.insts[inst].opcode();
            if op.can_load() {
                epoch_loads[epoch] += 1;
            }
            let barrier = op.can_store()
                || op.is_call()
                || op.other_side_effects()
                || (op.can_trap()
                    && !matches!(
                        func.dfg.insts[inst],
                        InstructionData::Load { flags, .. }
                            if func.dfg.mem_flags[flags].notrap()
                    ));
            if barrier {
                epoch += 1;
                epoch_loads.push(0);
            }
        }
        for inst in func.layout.block_insts(b) {
            let Some(&res) = func.dfg.inst_results(inst).first() else {
                continue;
            };
            if !tracked.contains_key(&res) {
                continue;
            }
            let Some(&(cnt, ub, u_inst)) = uses.get(&res) else {
                continue;
            };
            if cnt != 1
                || ub != b
                || u_inst == inst
                || !is_foldable_use(func, u_inst, res)
                || !is_simple_addr(func, inst)
            {
                continue;
            }
            let (l_pos, l_ep) = pos_info[&inst];
            let (u_pos, u_ep) = pos_info[&u_inst];
            if u_pos >= l_pos + 8 && l_ep == u_ep && epoch_loads[l_ep] >= 4 {
                cands.push((inst, u_inst));
            }
        }
        // Apply in reverse order so chained loads sink together cleanly.
        for (l_inst, u_inst) in cands.into_iter().rev() {
            func.layout.remove_inst(l_inst);
            func.layout.insert_inst(l_inst, u_inst);
            moved += 1;
        }
    }
    moved
}

/// Sink non-volatile `notrap` loads down to right before their first same-block
/// consumer inside load-heavy effect-free epochs (`PLIRON_A64_LOADSINK_USE=1`,
/// aarch64 only, post-`egraph2`). Also sinks a single-use `splat(load)` pair
/// together to the `splat`'s first same-block use so scalar A-loads feeding
/// groups of `fmla`s (`cpu_gemm_kernel` f32/f16) do not cluster ahead of the
/// first group and force NEON accumulator spills. Strictly linear `O(N)`.
pub fn a64_sink_loads_to_first_use(func: &mut Function) -> usize {
    let is_sinkable_load = |func: &Function, inst: Inst| -> bool {
        let fd = match func.dfg.insts[inst] {
            InstructionData::Load {
                opcode:
                    Opcode::Load
                    | Opcode::Uload8
                    | Opcode::Sload8
                    | Opcode::Uload16
                    | Opcode::Sload16
                    | Opcode::Uload32
                    | Opcode::Sload32,
                flags,
                ..
            } => func.dfg.mem_flags[flags],
            _ => return false,
        };
        fd.notrap() && !fd.volatile() && func.dfg.inst_results(inst).len() == 1
    };

    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut moved = 0usize;
    for b in blocks {
        let mut epoch = 0usize;
        let mut epoch_loads: Vec<u32> = vec![0];
        let mut load_at: FxHashMap<Value, (Inst, usize, usize)> = FxHashMap::default();
        let mut first_use: FxHashMap<Value, (Inst, usize, usize)> = FxHashMap::default();
        let mut use_cnt: FxHashMap<Value, u32> = FxHashMap::default();
        let mut splat_of: FxHashMap<Value, (Inst, Value, usize)> = FxHashMap::default();
        let mut order: Vec<Value> = Vec::new();

        for (pos, inst) in func.layout.block_insts(b).enumerate() {
            for v in func.dfg.inst_values(inst) {
                let rv = func.dfg.resolve_aliases(v);
                if load_at.contains_key(&rv) {
                    first_use.entry(rv).or_insert((inst, pos, epoch));
                    *use_cnt.entry(rv).or_default() += 1;
                }
            }
            let op = func.dfg.insts[inst].opcode();
            if op.can_load() {
                epoch_loads[epoch] += 1;
            }
            if is_sinkable_load(func, inst) {
                let res = func.dfg.first_result(inst);
                load_at.insert(res, (inst, pos, epoch));
                order.push(res);
            } else if op == Opcode::Splat
                && func.dfg.inst_results(inst).len() == 1
                && let [arg] = func.dfg.inst_args(inst)
            {
                let ra = func.dfg.resolve_aliases(*arg);
                if load_at.contains_key(&ra) {
                    let sres = func.dfg.first_result(inst);
                    // Register `sres` so we track its first use in this block.
                    load_at.insert(sres, (inst, pos, epoch));
                    splat_of.insert(ra, (inst, sres, epoch));
                }
            }
            let barrier = op.can_store()
                || op.is_call()
                || op.other_side_effects()
                || (op.can_trap()
                    && !matches!(
                        func.dfg.insts[inst],
                        InstructionData::Load { flags, .. }
                            if func.dfg.mem_flags[flags].notrap()
                    ));
            if barrier {
                epoch += 1;
                epoch_loads.push(0);
            }
        }
        if order.is_empty() {
            continue;
        }
        // Only require that a load's FIRST use is inside this block and epoch;
        // if it is also used in later blocks, it must still be live at the
        // first use in this block, so sinking to that first use is always safe
        // and strictly shortens the live range.
        // Also note: if a load feeds a single in-block `splat`, verify the load
        // has no uses outside this block before moving the pair.
        let mut cands: Vec<(Inst, Option<Inst>, Inst)> = Vec::new();
        for res in order {
            let (l_inst, l_pos, l_ep) = load_at[&res];
            if let Some(&(s_inst, s_res, s_ep)) = splat_of.get(&res)
                && use_cnt.get(&res).copied().unwrap_or(0) == 1
                && l_ep == s_ep
                && let Some(&(u_inst, u_pos, u_ep)) = first_use.get(&s_res)
                && u_inst != s_inst
                && u_ep == l_ep
                && u_pos >= l_pos + 4
                && epoch_loads[l_ep] >= 3
            {
                cands.push((l_inst, Some(s_inst), u_inst));
                continue;
            }
            let Some(&(u_inst, u_pos, u_ep)) = first_use.get(&res) else {
                continue;
            };
            if u_inst != l_inst
                && l_ep == u_ep
                && u_pos >= l_pos + 8
                && epoch_loads[l_ep] >= 4
            {
                cands.push((l_inst, None, u_inst));
            }
        }
        for (l_inst, s_inst, u_inst) in cands.into_iter().rev() {
            if let Some(si) = s_inst {
                func.layout.remove_inst(si);
                func.layout.insert_inst(si, u_inst);
                func.layout.remove_inst(l_inst);
                func.layout.insert_inst(l_inst, si);
            } else {
                func.layout.remove_inst(l_inst);
                func.layout.insert_inst(l_inst, u_inst);
            }
            moved += 1;
        }
    }
    moved
}

pub fn run(func: &mut Function, x64: bool) -> usize {
    let mut n = 0;
    // Read the checked recurrences before `deflag` rewrites their
    // overflow instructions; the proof is about the input semantics.
    let nn_ivs = nonnegative_ivs(func);
    if pliron_cfg::env_is("PLIRON_BITCAST2", "1") {
        n += bitcast_pairs(func);
    }
    if pliron_cfg::env_is("PLIRON_VREBUILD_ID", "1") {
        n += vrebuild_id(func);
    }
    if pliron_cfg::env_is("PLIRON_VCONST_INSERT", "1") {
        n += vconst_insert(func);
    }
    if pliron_cfg::env_is("PLIRON_VOVERWRITE_DEAD", "1") {
        n += voverwrite_dead(func);
    }
    if pliron_cfg::env_is("PLIRON_VWIDEN_ID", "1") {
        n += vwiden_id(func);
    }
    // x86-64 only (measured there; on AArch64 NEON `extractlane` feeds `pmull2`
    // directly in vector registers without cross-domain transfers).
    if x64 && pliron_cfg::env_is("PLIRON_EXTRACTLANE_LOAD", "1") {
        n += extractlane_load(func);
    }
    if crate::pass_enabled("PLIRON_DEFLAG") {
        n += deflag(func);
    }
    if crate::pass_enabled("PLIRON_ULOAD") {
        n += uloads(func);
    }
    let mut uses = None;
    let mut dead_sel: Vec<(Inst, Value, Value)> = Vec::new();
    let mut adj_add: Vec<(Inst, Inst, i64)> = Vec::new();
    let mut mul_id: Vec<(Inst, Value, Value)> = Vec::new();
    // `pass_enabled` is two string-keyed lookups — read once, not per
    // Load inst (AGENTS.md: config once per pass).
    let ldsel = crate::pass_enabled("PLIRON_LDSEL");
    let argspec = crate::pass_enabled("PLIRON_ARGSPEC");
    let brifnot = crate::pass_enabled("PLIRON_BRIFNOT");
    let rgpair_on = crate::pass_enabled("PLIRON_RGPAIR");
    let selnot_on = crate::pass_enabled("PLIRON_SELNOT");
    let minmax_on = crate::pass_enabled("PLIRON_MINMAX");
    let seladd = crate::pass_enabled("PLIRON_SELADD");
    let selop_early = pliron_cfg::env_is("PLIRON_SELCHAIN_EARLY", "1");
    let vmax_on = crate::pass_enabled("PLIRON_VMAX");
    let bittab_on = crate::pass_enabled("PLIRON_BITTAB");
    let icmpeq = crate::pass_enabled("PLIRON_ICMPEQFOLD");
    let divchk_on = crate::pass_enabled("PLIRON_DIVCHK");
    // The early sweep skips the rules that `opts/pliron.isle` now carries
    // (default since 11-04; `PLIRON_EGRAPH_MIGRATE=0` runs them here too);
    // the late sweep (`post_sweep`) keeps them, so its hit counts measure
    // what the egraph missed.
    let migrated = !pliron_cfg::env_is("PLIRON_EGRAPH_MIGRATE", "0");
    let icmpk_on = crate::pass_enabled("PLIRON_ICMPK") && !migrated;
    let icmpoff_on = crate::pass_enabled("PLIRON_ICMPK");
    let icmpred_on = crate::pass_enabled("PLIRON_ICMPRED");
    let addnorm_on = crate::pass_enabled("PLIRON_ADDNORM") && !migrated;
    let symsub = pliron_cfg::env_is("PLIRON_SYMSUB", "1");
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            if symsub
                && let InstructionData::Binary { opcode: Opcode::Isub, args } = pos.func.dfg.insts[inst]
                && let Some(d) = sym_delta(pos.func, args[0], args[1])
            {
                let ty = pos.func.dfg.ctrl_typevar(inst);
                pos.func.replace(inst).iconst(ty, d);
                n += 1;
                continue;
            }
            if ldsel
                && let InstructionData::Load {
                    arg, flags, offset, ..
                } = pos.func.dfg.insts[inst]
                && loadsel_pair(&mut pos, inst, arg, flags, offset)
            {
                n += 1;
                continue;
            }
            if pos.func.dfg.insts[inst].opcode() == Opcode::Brif {
                // `brif_argspec` must see the brif's own chain before
                // `brif_not` strips it.
                if argspec {
                    n += brif_argspec(pos.func, inst);
                }
                if brifnot && brif_not(pos.func, inst) {
                    n += 1;
                }
                continue;
            }
            if let InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } = pos.func.dfg.insts[inst]
            {
                // `uextend.iN (bxor.i8 (icmp cc a b), 1)` → `uextend.iN
                // (icmp !cc a b)`: rustc's `!bool` on a widened compare
                // (partition's `offset += !(x < p)`). Keeping `uextend`
                // outermost lets a consuming `iadd` fold to `add x, w,
                // uxtb` — one fused inst instead of `uxtb` + `eor`.
                let b = pos.func.dfg.resolve_aliases(arg);
                if let Some((c, 1)) = bin_k(pos.func, b, Opcode::Bxor)
                    && let Some(cd) = pos.func.dfg.resolved_value_def(c).inst()
                    && let InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond,
                        args: [l, r],
                    } = pos.func.dfg.insts[cd]
                {
                    let inv = match cond {
                        IntCC::Equal => IntCC::NotEqual,
                        IntCC::NotEqual => IntCC::Equal,
                        IntCC::SignedLessThan => IntCC::SignedGreaterThanOrEqual,
                        IntCC::SignedGreaterThanOrEqual => IntCC::SignedLessThan,
                        IntCC::SignedGreaterThan => IntCC::SignedLessThanOrEqual,
                        IntCC::SignedLessThanOrEqual => IntCC::SignedGreaterThan,
                        IntCC::UnsignedLessThan => IntCC::UnsignedGreaterThanOrEqual,
                        IntCC::UnsignedGreaterThanOrEqual => IntCC::UnsignedLessThan,
                        IntCC::UnsignedGreaterThan => IntCC::UnsignedLessThanOrEqual,
                        IntCC::UnsignedLessThanOrEqual => IntCC::UnsignedGreaterThan,
                    };
                    let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                    let i = pos.ins().icmp(inv, l, r);
                    pos.func.replace(inst).uextend(ty, i);
                    n += 1;
                } else if widen_on() && widen(&mut pos, inst, arg) {
                    n += 1;
                }
                continue;
            }
            // `urem x, 2^k` = `x & (2^k - 1)`: scalar urem is a libcall-ish
            // divide, and the mask form reaches loopvec's cond trees.
            if let InstructionData::Binary {
                opcode: Opcode::Urem,
                args,
            } = pos.func.dfg.insts[inst]
            {
                let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                if let Some(k) = iconst(pos.func, args[1])
                    && ty.is_int()
                    && !ty.is_vector()
                    && ty.bits() <= 64
                    && k > 0
                    && (k as u64).is_power_of_two()
                    && (ty.bits() == 64 || k < (1i64 << ty.bits()))
                {
                    let m = pos.ins().iconst(ty, k - 1);
                    pos.func.replace(inst).band(args[0], m);
                    n += 1;
                }
                continue;
            }
            // `bxor (uextend.iN (icmp cc a b)), 1` → `uextend.iN (icmp !cc
            // a b)`: rustc's `!bool` on a widened compare (partition's
            // `offset += !(x < p)`). Keeping `uextend` outermost lets a
            // consuming `iadd` fold to `add x, w, uxtb` — one fused inst
            // instead of materializing `uxtb` + `eor` around the `add`.
            if let InstructionData::Binary {
                opcode: Opcode::Bxor,
                args: [a0, a1],
            } = pos.func.dfg.insts[inst]
            {
                let x = if iconst(pos.func, a1) == Some(1) {
                    Some(a0)
                } else if iconst(pos.func, a0) == Some(1) {
                    Some(a1)
                } else {
                    None
                };
                if let Some(d) = x.and_then(|x| pos.func.dfg.resolved_value_def(x).inst())
                    && let InstructionData::Unary {
                        opcode: Opcode::Uextend,
                        arg: c,
                    } = pos.func.dfg.insts[d]
                    && let Some(cd) = pos.func.dfg.resolved_value_def(c).inst()
                    && let InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond,
                        args: [l, r],
                    } = pos.func.dfg.insts[cd]
                {
                    let inv = match cond {
                        IntCC::Equal => IntCC::NotEqual,
                        IntCC::NotEqual => IntCC::Equal,
                        IntCC::SignedLessThan => IntCC::SignedGreaterThanOrEqual,
                        IntCC::SignedGreaterThanOrEqual => IntCC::SignedLessThan,
                        IntCC::SignedGreaterThan => IntCC::SignedLessThanOrEqual,
                        IntCC::SignedLessThanOrEqual => IntCC::SignedGreaterThan,
                        IntCC::UnsignedLessThan => IntCC::UnsignedGreaterThanOrEqual,
                        IntCC::UnsignedGreaterThanOrEqual => IntCC::UnsignedLessThan,
                        IntCC::UnsignedGreaterThan => IntCC::UnsignedLessThanOrEqual,
                        IntCC::UnsignedLessThanOrEqual => IntCC::UnsignedGreaterThan,
                    };
                    let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                    let i = pos.ins().icmp(inv, l, r);
                    pos.func.replace(inst).uextend(ty, i);
                    n += 1;
                }
                continue;
            }
            // `iadd x, uextend(bool)` / `isub x, uextend(bool)` →
            // `select bool, x+1, x` / `select bool, x-1, x`: x64 pays
            // `setb`+`movzbq` for the widened bool inside `add`, while
            // `select(icmp)` lowers to `cmp`+`cmov` — one fewer inst and
            // a shorter loop-carried recurrence (partition's
            // `offset += is_less`). aarch64 already fuses
            // `add x, w, uxtb`, so this stays x64-only.
            if x64
                && let InstructionData::Binary {
                    opcode: op @ (Opcode::Iadd | Opcode::Isub),
                    args,
                } = pos.func.dfg.insts[inst]
            {
                let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                let cx = |v| uext01(pos.func, v);
                let sel = if ty.is_int() && !ty.is_vector() && ty.bits() <= 64 {
                    if let Some(c) = cx(args[1]) {
                        Some((c, args[0], if op == Opcode::Iadd { 1 } else { -1 }))
                    } else if op == Opcode::Iadd {
                        cx(args[0]).map(|c| (c, args[1], 1))
                    } else {
                        None
                    }
                } else {
                    None
                };
                // i64 unsigned-`icmp` bools instead fold into
                // `cmp`+`adc`/`sbb` off CF at isel — rewriting to a
                // select would hide that pattern.
                let sel = sel.filter(|(c, ..)| ty != types::I64 || !ucmp_bool(pos.func, *c));
                if let Some((c, x, d)) = sel {
                    let inc = pos.ins().iadd_imm_s(x, d);
                    pos.func.replace(inst).select(c, inc, x);
                    n += 1;
                }
                continue;
            }
            // `imul (imul x, c1), c2` → `imul x, c1·c2` (mod 2^w):
            // constant factors multiply through. A `div_u128_const`
            // quotient `(x - r)·d⁻¹` followed by the source's own `· d`
            // collapses outright — `d⁻¹·d ≡ 1 (mod 2^w)` — recovering the
            // `(x/d)·d = x - x%d` identity the IR-level fold missed. Only
            // when the inner mul is single-use; otherwise we'd clone it.
            let mut imul_folded = false;
            if let InstructionData::Binary {
                opcode: Opcode::Imul,
                args,
            } = pos.func.dfg.insts[inst]
            {
                let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                let w = ty.bits();
                if ty.is_int() && !ty.is_vector() {
                    let m = u128::MAX >> (128 - w);
                    let hit = (0..2).find_map(|i| {
                        let c2 = kval(pos.func, args[i])?;
                        let xv = pos.func.dfg.resolve_aliases(args[1 - i]);
                        if uses
                            .get_or_insert_with(|| use_counts(pos.func))
                            .get(&xv)
                            .copied()
                            .unwrap_or(0)
                            != 1
                        {
                            return None;
                        }
                        let InstructionData::Binary {
                            opcode: Opcode::Imul,
                            args: ia,
                        } = pos.func.dfg.insts[pos.func.dfg.value_def(xv).inst()?]
                        else {
                            return None;
                        };
                        (0..2).find_map(|j| {
                            let c1 = kval(pos.func, ia[j])?;
                            let x = pos.func.dfg.resolve_aliases(ia[1 - j]);
                            Some((x, c1.wrapping_mul(c2) & m))
                        })
                    });
                    if let Some((x, c)) = hit {
                        if c == 1 {
                            mul_id.push((inst, pos.func.dfg.first_result(inst), x));
                        } else {
                            let kv = kcon(&mut pos, ty, w, c);
                            pos.func.replace(inst).imul(x, kv);
                        }
                        n += 1;
                        imul_folded = true;
                    }
                }
            }
            if imul_folded {
                continue;
            }
            // `imul.i128 x, iconcat(k, 0)` → a 64×128 limb product:
            // `hi' = x_hi·k + umulhi(x_lo, k)` (one `madd` at isel) and
            // `lo' = x_lo·k`. The generic 128×128 legalization multiplies
            // x's limbs by the constant's dead zero high limb as well.
            if let InstructionData::Binary {
                opcode: Opcode::Imul,
                args,
            } = pos.func.dfg.insts[inst]
            {
                let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                if ty == types::I128 {
                    for i in 0..2 {
                        let x = pos.func.dfg.resolve_aliases(args[i]);
                        let kv = pos.func.dfg.resolve_aliases(args[1 - i]);
                        let Some(kd) = pos.func.dfg.value_def(kv).inst() else {
                            continue;
                        };
                        let InstructionData::Binary {
                            opcode: Opcode::Iconcat,
                            args: kargs,
                        } = pos.func.dfg.insts[kd]
                        else {
                            continue;
                        };
                        if iconst(pos.func, kargs[1]) != Some(0) {
                            continue;
                        }
                        let kl = kargs[0];
                        let (xl, xh) = pos.ins().isplit(x);
                        let h1 = pos.ins().umulhi(xl, kl);
                        let h2 = pos.ins().imul(xh, kl);
                        let h = pos.ins().iadd(h1, h2);
                        let l = pos.ins().imul(xl, kl);
                        pos.func.replace(inst).iconcat(l, h);
                        n += 1;
                        break;
                    }
                }
                continue;
            }
            // `band (x >= lo), (x < hi)` → `(x - lo) <u w` — the
            // `Range*::contains` merge, when rustc lowered `&&` as a
            // plain `&` on bools.
            if let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = pos.func.dfg.insts[inst]
                && rgpair_on
                && let Some(f) = rgpair(pos.func, args[0], args[1])
            {
                n += rgapply(&mut pos, inst, f);
                continue;
            }
            if matches!(
                pos.func.dfg.insts[inst].opcode(),
                Opcode::Select | Opcode::Bitselect
            ) {
                // `select c, x, x` → `x` (later GVN rounds unify equivalent
                // defs into identical arms) and `select k, a, b` → the
                // constant's arm. Defer the removal — `pos` points at the
                // inst until `next_inst` advances.
                if let InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } = pos.func.dfg.insts[inst]
                {
                    let arm = if pos.func.dfg.resolve_aliases(args[1])
                        == pos.func.dfg.resolve_aliases(args[2])
                    {
                        Some(args[1])
                    } else {
                        iconst(pos.func, args[0]).map(|c| args[if c != 0 { 1 } else { 2 }])
                    };
                    if let Some(a) = arm {
                        let a = pos.func.dfg.resolve_aliases(a);
                        let r = pos.func.dfg.first_result(inst);
                        dead_sel.push((inst, r, a));
                        n += 1;
                        continue;
                    }
                    // `select (x == k ? k : x)` → `x`: the constant arm
                    // equals `x` on exactly the domain that picks it.
                    // MIR's `Option<NonNull>` sentinel materializes this
                    // shape (`x == 0 ? 0 : x`) and, unfolded, keeps
                    // address webs from resolving to their slot.
                    if let Some(ci) = pos.func.dfg.resolved_value_def(args[0]).inst()
                        && let InstructionData::IntCompare {
                            opcode: Opcode::Icmp,
                            cond,
                            args: [ia, ib],
                        } = pos.func.dfg.insts[ci]
                    {
                        let mut folded = None;
                        for (tt, ff, cc) in [
                            (args[1], args[2], cond),
                            (args[2], args[1], cond.complement()),
                        ] {
                            if cc != IntCC::Equal || iconst(pos.func, tt).is_none() {
                                continue;
                            }
                            let matches = match (iconst(pos.func, ia), iconst(pos.func, ib)) {
                                (Some(ka), None) => Some((ib, ka)),
                                (None, Some(kb)) => Some((ia, kb)),
                                _ => None,
                            };
                            if let Some((x, kc)) = matches
                                && iconst(pos.func, tt) == Some(kc)
                                && pos.func.dfg.resolve_aliases(x)
                                    == pos.func.dfg.resolve_aliases(ff)
                            {
                                folded = Some(x);
                                break;
                            }
                        }
                        if let Some(a) = folded {
                            let a = pos.func.dfg.resolve_aliases(a);
                            let r = pos.func.dfg.first_result(inst);
                            dead_sel.push((inst, r, a));
                            n += 1;
                            continue;
                        }
                    }
                    // `select c2, .., select(c1, t, e)`: the arm reached
                    // under `c2`'s equality outcome carries the fact
                    // `x + a2 == k`, which decides a nested compare
                    // `x + a1 == k` on the same `x`/`k` — `x+3==k` and
                    // `x-5==k` can't co-hold, so `if x+3==k {a+=1}
                    // if x-5!=k {a+=2}` only ever applies `+2`. Rewrite
                    // the outer arm to the nested select's dead arm.
                    if sel_eqchain(pos.func, inst, args) {
                        n += 1;
                        continue;
                    }
                    // `select c, (x + a), (x + b)` → `x + select c, a, b`
                    // (`PLIRON_SELCHAIN_EARLY`): `selchain`'s fold, before
                    // the egraph reassociates `x + (y + k)` to `(x + y) + k`
                    // and shares `x + y` between the arms, which leaves
                    // `select c, s + k, s` on a loop-carried sum. jumpthread
                    // copies a merge's `acc + p` into both arms of eqbug's
                    // `if .. { a += 4 }`: add, add, csel on the
                    // accumulator per trip instead of one add.
                    if selop_early
                        && let Some((x, ra, rb)) = sel_common_add(pos.func, args, &mut uses)
                    {
                        let sv = pos.ins().select(args[0], ra, rb);
                        pos.func.replace(inst).iadd(x, sv);
                        n += 1;
                        continue;
                    }
                    // `select (x >= lo), (x < hi), 0` → `(x - lo) <u w` —
                    // `Range*::contains` as one sub+compare instead of a
                    // guard branch's worth of work; under loopvec a
                    // single pcmpgtd group per lane.
                    if rgpair_on
                        && iconst(pos.func, args[2]) == Some(0)
                        && let Some(f) = rgpair(pos.func, args[0], args[1])
                    {
                        n += rgapply(&mut pos, inst, f);
                        continue;
                    }
                }
                if selnot_on && sel_not(pos.func, inst) {
                    n += 1;
                }
                if minmax_on && minmax(&mut pos, inst) {
                    n += 1;
                }
                continue;
            }
            // `iadd (select c, k1, k2), K` with adjacent const arms →
            // `select c, k1+K, k2+K`: the arms stay adjacent so aarch64
            // emits a single `csinc` off one materialized register,
            // absorbing the add (3 → 2 insts once the select is dead).
            // Deferred — profitable only if the select's other uses die
            // with the arm-fact rewrite above, which runs after this
            // inst's position in the scan.
            if !x64
                && seladd
                && let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } = pos.func.dfg.insts[inst]
            {
                let sel_k = |i: usize| {
                    iconst(pos.func, args[i ^ 1])?;
                    let v = pos.func.dfg.resolve_aliases(args[i]);
                    let si = pos.func.dfg.value_def(v).inst()?;
                    let InstructionData::Ternary {
                        opcode: Opcode::Select,
                        args: sa,
                    } = pos.func.dfg.insts[si]
                    else {
                        return None;
                    };
                    let (k1, k2) = (keval(pos.func, sa[1])?, keval(pos.func, sa[2])?);
                    (k1.wrapping_sub(k2).abs() == 1).then_some((si, iconst(pos.func, args[i ^ 1])?))
                };
                if let Some((si, k)) = sel_k(0).or_else(|| sel_k(1)) {
                    adj_add.push((inst, si, k));
                    continue;
                }
            }
            // `(x ± k1) ± k2` → `x ± (k1±k2)` and `a ± (x·-1)` → `a ∓ x`:
            // normalize additive spines before the icmp dispatch so
            // compare folds see collapsed offsets.
            if addnorm_on
                && matches!(
                    pos.func.dfg.insts[inst].opcode(),
                    Opcode::Iadd | Opcode::Isub
                )
                && addnorm(&mut pos, inst)
            {
                n += 1;
                continue;
            }
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args,
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            // `icmp cc x, bound` folds to a flag constant when `bound` is
            // outside `x`'s proven range — either the operand type's extreme
            // (`x >u MAX`, `x <s MIN`, `x <=u MAX`, ...) or a tighter ceiling
            // from `vmax` (`uextend`/`band`/`ushr`/`urem`-bounded values, like
            // `x8 <u 0x100000` bounds checks on narrow indexes).
            let ty = pos.func.dfg.value_type(args[0]);
            if ty.is_int() && !ty.is_vector() && ty.bits() <= 64 {
                // `icmp cc.T (ireduce x), K` → `icmp cc x, K'` widened —
                // i8/i16 compares pay `&mask` norms at emission the
                // wider source already proved away.
                if icmpred_on && icmpred(&mut pos, inst, cond, args) {
                    n += 1;
                    continue;
                }
                if icmpoff_on && icmpoff(&mut pos, inst, cond, args, None) {
                    n += 1;
                    continue;
                }
                let (mut cc, mut k, mut x) = (cond, args[1], args[0]);
                if iconst(pos.func, args[0]).is_some() {
                    cc = cc.swap_args();
                    k = args[0];
                    x = args[1];
                }
                if let Some(k) = iconst(pos.func, k) {
                    // `icmp {eq,ne} (±terms + K), C` → `icmp {eq,ne} Σ+, Σ−`
                    // — `x+k != C` → `x != C-k`, `a-b != 0` → `a != b`.
                    if icmpk_on
                        && matches!(cc, IntCC::Equal | IntCC::NotEqual)
                        && icmpk(&mut pos, inst, cc, x, k, None)
                    {
                        n += 1;
                        continue;
                    }
                    let bits = ty.bits() as u32;
                    let umax = if bits == 64 {
                        u64::MAX
                    } else {
                        (1u64 << bits) - 1
                    };
                    let smin = (-1i128 << (bits - 1)) as i64;
                    let smax = ((1i128 << (bits - 1)) - 1) as i64;
                    let ku = k as u64 & umax;
                    // Narrow `iconst` immediates are stored zero-extended
                    // (`iconst.i32 -1` reads 0xffffffff): every signed rule
                    // below needs `k` sign-extended to the compare width
                    // (bevy_math rect_union_pt folded `x >s -1` false).
                    let k = sext(ku, bits);
                    // A monotone overflow-checked loop counter never enters
                    // the sign half, so its signed test against a positive
                    // bound is the unsigned test counted-loop unrolling
                    // recognizes.
                    if k > 0 && nn_ivs.contains(&pos.func.dfg.resolve_aliases(x)) {
                        let ucc = match cc {
                            IntCC::SignedLessThan => Some(IntCC::UnsignedLessThan),
                            IntCC::SignedLessThanOrEqual => Some(IntCC::UnsignedLessThanOrEqual),
                            IntCC::SignedGreaterThan => Some(IntCC::UnsignedGreaterThan),
                            IntCC::SignedGreaterThanOrEqual => Some(IntCC::UnsignedGreaterThanOrEqual),
                            _ => None,
                        };
                        if let Some(ucc) = ucc {
                            cc = ucc;
                            if let InstructionData::IntCompare { cond: ccp, .. } =
                                &mut pos.func.dfg.insts[inst]
                            {
                                *ccp = ucc;
                            }
                            n += 1;
                        }
                    }
                    // `icmp eq/ne (stack_addr ..), 0` → `0`/`1`: a stack
                    // slot's address is never null — hashbrown's
                    // `ctrl.is_null()` empty-table guard on a `&RawTable`
                    // local compares the `stack_addr` directly, and the
                    // surviving `select c, 0, p` keeps the slot's memory
                    // ops keyed under a second, opaque root. (`func_addr`/
                    // `symbol_value` are not folded: weak externs resolve
                    // to 0.)
                    if ku == 0
                        && matches!(cc, IntCC::Equal | IntCC::NotEqual)
                        && pos.func.dfg.resolved_value_def(x).inst().is_some_and(|d| {
                            matches!(
                                pos.func.dfg.insts[d].opcode(),
                                Opcode::StackAddr | Opcode::DynamicStackAddr
                            )
                        })
                    {
                        let c = i64::from(cc == IntCC::NotEqual);
                        pos.func.replace(inst).iconst(types::I8, c);
                        n += 1;
                        continue;
                    }
                    // `mx`: proven unsigned ceiling on the non-const operand;
                    // `nn`: x's range stays in the signed-positive half, so
                    // signed compares against `k` behave like unsigned ones.
                    let (mx, nn) = if vmax_on {
                        let m = vmax(pos.func, x);
                        (m, m <= smax as u64)
                    } else {
                        // Type max never fits the signed-positive half.
                        (umax, false)
                    };
                    let mx = mx as i64;
                    let c = match cc {
                        IntCC::UnsignedGreaterThan if ku == umax => Some(0),
                        IntCC::UnsignedLessThanOrEqual if ku == umax => Some(1),
                        IntCC::UnsignedLessThan if ku == 0 => Some(0),
                        IntCC::UnsignedGreaterThanOrEqual if ku == 0 => Some(1),
                        IntCC::SignedGreaterThan if k == smax => Some(0),
                        IntCC::SignedLessThanOrEqual if k == smax => Some(1),
                        IntCC::SignedLessThan if k == smin => Some(0),
                        IntCC::SignedGreaterThanOrEqual if k == smin => Some(1),
                        IntCC::Equal if ku > mx as u64 => Some(0),
                        IntCC::NotEqual if ku > mx as u64 => Some(1),
                        IntCC::UnsignedLessThan if ku > mx as u64 => Some(1),
                        IntCC::UnsignedLessThanOrEqual if ku >= mx as u64 => Some(1),
                        IntCC::UnsignedGreaterThan if ku >= mx as u64 => Some(0),
                        IntCC::UnsignedGreaterThanOrEqual if ku > mx as u64 => Some(0),
                        IntCC::SignedLessThan if nn && k > mx => Some(1),
                        IntCC::SignedLessThan if nn && k <= 0 => Some(0),
                        IntCC::SignedLessThanOrEqual if nn && k >= mx => Some(1),
                        IntCC::SignedLessThanOrEqual if nn && k < 0 => Some(0),
                        IntCC::SignedGreaterThan if nn && k >= mx => Some(0),
                        IntCC::SignedGreaterThan if nn && k < 0 => Some(1),
                        IntCC::SignedGreaterThanOrEqual if nn && k > mx => Some(0),
                        IntCC::SignedGreaterThanOrEqual if nn && k <= 0 => Some(1),
                        _ => None,
                    };
                    if let Some(c) = c {
                        pos.func.replace(inst).iconst(types::I8, c);
                        n += 1;
                        continue;
                    }
                    // `icmp cc (select c, ka, kb), k` with constant arms:
                    // evaluate `ka cc k` / `kb cc k` — equal results fold
                    // the compare to a flag constant; split results make it
                    // `c` or `!c`. Looking through one `uextend`/`ireduce`
                    // wrapper is just arm masking to the compare width
                    // (`x8 == (x64 (select c, 0, 1))` is `c == 1`).
                    if let Some(f) = icmp_selfold(pos.func, x, cc, ku, bits) {
                        match f {
                            SelFold::K(b) => {
                                pos.func.replace(inst).iconst(types::I8, b as i64);
                            }
                            SelFold::C(c, inv) => {
                                let cty = pos.func.dfg.value_type(c);
                                let z = pos.ins().iconst(cty, 0);
                                pos.func.replace(inst).icmp(
                                    if inv { IntCC::Equal } else { IntCC::NotEqual },
                                    c,
                                    z,
                                );
                            }
                        }
                        n += 1;
                        continue;
                    }
                    // `x <=u C` → `x <u C+1`, `x >u C` → `x >=u C+1` —
                    // the strict/swapped-bound forms keep the constant
                    // in the compare's immediate-capable rhs so isel's
                    // CF-fusion rules (`cmp $imm` + `adc`/`sbb`) don't
                    // materialize a register for a reversed compare
                    // (e.g. `count += c <=u 127`). Same result bit for
                    // every consumer.
                    let ncc = match cc {
                        IntCC::UnsignedLessThanOrEqual => Some(IntCC::UnsignedLessThan),
                        IntCC::UnsignedGreaterThan => Some(IntCC::UnsignedGreaterThanOrEqual),
                        _ => None,
                    };
                    if let Some(ncc) = ncc
                        && ku < umax
                    {
                        let c1 = pos.ins().iconst(ty, ku.wrapping_add(1) as i64);
                        if let InstructionData::IntCompare { cond, args, .. } =
                            &mut pos.func.dfg.insts[inst]
                        {
                            *cond = ncc;
                            *args = [x, c1];
                            n += 1;
                            continue;
                        }
                    }
                }
            }
            if bittab_on
                && cond == IntCC::NotEqual
                && bittab(&mut pos, inst, args)
            {
                n += 1;
                continue;
            }
            if icmpeq
                && icmp_eqfold(&mut pos, inst, cond, args, ty, &mut uses)
            {
                n += 1;
                continue;
            }
            if divchk_on
                && ty.is_int()
                && !ty.is_vector()
                && ty.bits() <= 64
                && matches!(cond, IntCC::Equal | IntCC::NotEqual)
                && divchk(&mut pos, inst, cond, args, ty)
            {
                n += 1;
                continue;
            }
            if !matches!(cond, IntCC::Equal | IntCC::NotEqual)
                || pos.func.dfg.value_type(args[0]) != types::I128
            {
                continue;
            }
            let (x, z) = if const128(pos.func, args[1]) == Some((0, 0)) {
                (args[0], args[1])
            } else {
                (args[1], args[0])
            };
            if const128(pos.func, z) != Some((0, 0)) {
                continue;
            }
            let Some(((lo, hi), amt)) = bit_test(pos.func, x) else {
                continue;
            };
            // i128 `ishl` masks its amount to 0..128: bit 6 picks the half.
            let s = match pos.func.dfg.value_type(amt) {
                types::I128 => match narrow(&mut pos, amt) {
                    Some(s) => s,
                    None => pos.ins().isplit(amt).0,
                },
                types::I64 => amt,
                _ => continue,
            };
            let c64 = pos.ins().iconst(types::I64, 64);
            let half = pos.ins().band(s, c64);
            let l = pos.ins().iconst(types::I64, lo);
            let h = pos.ins().iconst(types::I64, hi);
            let w = pos.ins().select(half, h, l);
            let sh = pos.ins().ushr(w, s);
            let one = pos.ins().iconst(types::I64, 1);
            let b = pos.ins().band(sh, one);
            let zero = pos.ins().iconst(types::I64, 0);
            pos.func.replace(inst).icmp(cond, b, zero);
            n += 1;
        }
    }
    for (inst, res, arm) in dead_sel {
        pos.func.dfg.clear_results(inst);
        pos.func.layout.remove_inst(inst);
        pos.func.dfg.change_to_alias(res, arm);
    }
    for (inst, res, x) in mul_id {
        pos.func.dfg.clear_results(inst);
        pos.func.layout.remove_inst(inst);
        pos.func.dfg.change_to_alias(res, x);
    }
    // Apply the deferred adjacent-const `iadd+select` folds: the inner
    // select must be down to the `iadd` as its only use (the arm-fact
    // rewrite can kill a second use), otherwise the rewrite would add a
    // select on top of a still-live one.
    if !adj_add.is_empty() {
        let uses = use_counts(func);
        for (inst, si, k) in adj_add {
            // PLIRON: `si`/`inst` were captured during the scan; the
            // dead_sel/mul_id apply loops above may have deleted them.
            if func.layout.inst_block(si).is_none()
                || func.layout.inst_block(inst).is_none()
            {
                continue;
            }
            let res = func.dfg.first_result(si);
            if uses
                .get(&func.dfg.resolve_aliases(res))
                .copied()
                .unwrap_or(0)
                > 1
            {
                continue;
            }
            let InstructionData::Ternary {
                opcode: Opcode::Select,
                args: sa,
            } = func.dfg.insts[si]
            else {
                continue;
            };
            let (Some(k1), Some(k2)) = (keval(func, sa[1]), keval(func, sa[2])) else {
                continue;
            };
            let ty = func.dfg.value_type(func.dfg.first_result(inst));
            let mut cur = FuncCursor::new(func).at_inst(inst);
            let c = sa[0];
            let t = cur.ins().iconst(ty, k1.wrapping_add(k));
            let f = cur.ins().iconst(ty, k2.wrapping_add(k));
            cur.func.replace(inst).select(c, t, f);
            n += 1;
        }
    }
    // Region collapse after `brif_not` has normalised `brif` args to the
    // underlying conditions.
    if crate::pass_enabled("PLIRON_SELREGION") {
        n += sel_regions(func);
    }
    if crate::pass_enabled("PLIRON_BITMERGE") {
        n += bitmerge(func);
    }
    if crate::pass_enabled("PLIRON_BANDK") {
        n += bandk(func);
    }
    // i64→i32 low-word demotion of `uloads`' i64 loads and rustc's
    // `Option<u32>`/`usize` widenings — wasm's `i64.*`+`i32.wrap_i64`
    // per-iteration overhead; a no-op fold on x64 where the narrow
    // ops cost the same. Late `dem64` step catches residuals too.
    if crate::pass_enabled("PLIRON_DEM64") {
        n += dem64(func);
    }
    n
}

/// `ovkill`'s per-value proven unsigned ceiling — shared with
/// `divconst`'s bounded-dividend narrowing.
pub(crate) type BoundsMap = FxHashMap<Value, u64>;

pub(crate) fn umax_ty(ty: Type) -> u64 {
    let b = ty.bits();
    if b >= 64 { u64::MAX } else { (1u64 << b) - 1 }
}
pub(crate) fn bnd(m: &BoundsMap, func: &Function, v: Value) -> u64 {
    // Bounds are recorded under the result value as-written; an
    // `ovkill` rewrite can turn it into an alias afterwards, so check
    // both spellings and keep the tighter (either is a valid bound).
    let mut b = u64::MAX;
    if let Some(&k) = m.get(&v) {
        b = b.min(k);
    }
    let v = func.dfg.resolve_aliases(v);
    if let Some(&k) = m.get(&v) {
        b = b.min(k);
    }
    if b != u64::MAX {
        return b;
    }
    if let Some(k) = iconst(func, v) {
        return (k as u64) & umax_ty(func.dfg.value_type(v));
    }
    vmax(func, v)
}
pub(crate) fn inst_bounds(func: &Function, m: &mut BoundsMap, i: Inst) {
        for &r in func.dfg.inst_results(i) {
            let t = func.dfg.value_type(r);
            if !t.is_int() || t.is_vector() || t.bits() > 64 {
                continue;
            }
            let um = umax_ty(t);
            let b = match func.dfg.insts[i] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => (imm.bits() as u64) & um,
                InstructionData::Binary { opcode, args } => {
                    let (a, x) = (bnd(m, func, args[0]), bnd(m, func, args[1]));
                    match opcode {
                        Opcode::Iadd | Opcode::UaddOverflow => {
                            a.checked_add(x).map_or(um, |s| s.min(um))
                        }
                        Opcode::Imul | Opcode::UmulOverflow => {
                            a.checked_mul(x).map_or(um, |s| s.min(um))
                        }
                        Opcode::Band => a.min(x),
                        _ => continue,
                    }
                }
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } => bnd(m, func, args[1]).max(bnd(m, func, args[2])),
                _ => continue,
            };
            if b < um {
                m.insert(r, b);
            }
        }
    }

// `brif (icmp cc x, k)` edge facts: `x <= k-1` on the `ult`/`uge`-fail
// edges, `x <= k` on `ule`/`ugt`-fail, `x == k` on `eq`-hit. Only
// meaningful when the cond selects this edge — if every destination
// is `b` there is no fact.
fn edge_fact(func: &Function, pi: Inst, matches: &[(usize, &BlockCall)]) -> BoundsMap {
    let mut f = BoundsMap::default();
        if matches.len() != 1 {
            return f;
        }
        let InstructionData::Brif { arg, .. } = func.dfg.insts[pi] else {
            return f;
        };
        let Some(ci) = func.dfg.resolved_value_def(arg).inst() else {
            return f;
        };
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc0,
            args: ca,
        } = func.dfg.insts[ci]
        else {
            return f;
        };
        let norm = if let Some(k) = iconst(func, ca[1]) {
            Some((cc0, func.dfg.resolve_aliases(ca[0]), k))
        } else {
            iconst(func, ca[0]).map(|k| (cc0.swap_args(), func.dfg.resolve_aliases(ca[1]), k))
        };
        if let Some((cc, x, k)) = norm {
            let ub = match (cc, matches[0].0) {
                (IntCC::UnsignedLessThan, 0) => k.checked_sub(1),
                (IntCC::UnsignedLessThanOrEqual, 0) => Some(k),
                (IntCC::Equal, 0) => Some(k),
                (IntCC::NotEqual, 1) => Some(k),
                (IntCC::UnsignedGreaterThan, 1) => Some(k),
                (IntCC::UnsignedGreaterThanOrEqual, 1) => k.checked_sub(1),
                _ => None,
            };
            if let Some(ub) = ub {
                f.insert(x, (ub as u64) & umax_ty(func.dfg.value_type(x)));
            }
        }
        f
    }

// `ememo`: bounds provable at block entry; `memo`: bounds at end.
// `visiting`: in-progress `end_b`s — a backedge re-entry returns empty
// (unbounded), which is conservative and breaks CFG cycles.
pub(crate) fn entry_b(
    func: &Function,
    cfg: &ControlFlowGraph,
    ememo: &mut BMap<Rc<BoundsMap>>,
    memo: &mut BMap<Rc<BoundsMap>>,
    visiting: &mut BSet,
    b: Block,
    depth: usize,
) -> Rc<BoundsMap> {
    if let Some(m) = ememo.get(&b) {
        return m.clone();
    }
    let mut m: Rc<BoundsMap> = Rc::new(BoundsMap::default());
        let preds: Vec<_> = cfg.pred_iter(b).collect();
        if !preds.is_empty() && depth > 0 {
            // Edge args → this block's params: `max` over every incoming
            // edge — a pred's matching edges included (an unsigned bound is
            // an upper bound; the join must cover every incoming value).
            // `brif c, b(0), b(x)` binds the param to either arg: a `min`
            // there bounded it by 0 and ovkill2 folded `icmp eq p, -1` in
            // uiua's `derive_sortedness` (an `Ordering` of -1, 2026-10-22).
            // Each pred's `icmp` fact qualifies its own edge args (facts
            // only exist for a single matching edge).
            let ebnd = |pe: &BoundsMap, f: &BoundsMap, v: Value| {
                let v = func.dfg.resolve_aliases(v);
                f.get(&v)
                    .map_or_else(|| bnd(pe, func, v), |&fb| fb.min(bnd(pe, func, v)))
            };
            // Single-pred: every bound at the pred's end still holds here —
            // seed the whole map (arg-less `jump` successors see nothing
            // otherwise). Facts and param bindings may tighten it below.
            if preds.len() == 1 {
                let pe = end_b(func, cfg, ememo, memo, visiting, preds[0].block, depth - 1);
                m = pe;
            }
            for (pix, p) in func.dfg.block_params(b).iter().enumerate() {
                let pty = func.dfg.value_type(*p);
                if !pty.is_int() || pty.is_vector() || pty.bits() > 64 {
                    continue;
                }
                let mut bv = Some(0u64);
                for pred in &preds {
                    let (pb, pi) = (pred.block, pred.inst);
                    let pe = end_b(func, cfg, ememo, memo, visiting, pb, depth - 1);
                    let dests = func.dfg.insts[pi]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    let matches: Vec<(usize, &BlockCall)> = dests
                        .iter()
                        .enumerate()
                        .filter(|(_, bc)| bc.block(&func.dfg.value_lists) == b)
                        .collect();
                    let fact = edge_fact(func, pi, &matches);
                    let eb = matches
                        .iter()
                        .filter_map(|(_, bc)| {
                            bc.args(&func.dfg.value_lists)
                                .nth(pix)
                                .and_then(|a| match a {
                                    BlockArg::Value(v) => Some(v),
                                    _ => None,
                                })
                        })
                        .map(|v| ebnd(&pe, &fact, v))
                        .max();
                    bv = match (bv, eb) {
                        (Some(a), Some(e)) => Some(a.max(e)),
                        _ => None,
                    };
                }
                if let Some(bv) = bv
                    && bv < umax_ty(pty)
                {
                    Rc::make_mut(&mut m).insert(*p, bv);
                }
            }
            // Single-pred: the `icmp` edge fact also bounds `x` itself in
            // this block (`brif (ult d, 10)` → `d <= 9` on the taken edge).
            // Skip the destination scan unless the pred is a `brif` —
            // `edge_fact` only reads those, and a `br_table` pred lists
            // every arm (O(arms²) on a giant dispatch).
            if preds.len() == 1
                && matches!(func.dfg.insts[preds[0].inst], InstructionData::Brif { .. })
            {
                let pi = preds[0].inst;
                let dests = func.dfg.insts[pi]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let matches: Vec<(usize, &BlockCall)> = dests
                    .iter()
                    .enumerate()
                    .filter(|(_, bc)| bc.block(&func.dfg.value_lists) == b)
                    .collect();
                for (x, ub) in edge_fact(func, pi, &matches) {
                    Rc::make_mut(&mut m)
                        .entry(x)
                        .and_modify(|e| *e = (*e).min(ub))
                        .or_insert(ub);
                }
            }
        }
        ememo.insert(b, m.clone());
        m
    }
pub(crate) fn end_b(
    func: &Function,
    cfg: &ControlFlowGraph,
    ememo: &mut BMap<Rc<BoundsMap>>,
    memo: &mut BMap<Rc<BoundsMap>>,
    visiting: &mut BSet,
    b: Block,
    depth: usize,
) -> Rc<BoundsMap> {
    if let Some(m) = memo.get(&b) {
        return m.clone();
    }
    if !visiting.insert(b) {
        return Rc::new(BoundsMap::default());
    }
    let mut m = entry_b(func, cfg, ememo, memo, visiting, b, depth);
    {
        let mm = Rc::make_mut(&mut m);
        for i in func.layout.block_insts(b) {
            inst_bounds(func, mm, i);
        }
    }
    visiting.remove(&b);
    memo.insert(b, m.clone());
    m
}

/// `x`'s proven unsigned ceiling at the top of `b` — `ovkill`'s bound
/// walk exposed for one-off queries (divconst's dividend narrowing).
/// `u64::MAX` when nothing is provable. Memo tables are caller-owned:
/// build them once per function and reuse across queries.
pub(crate) fn bound_at(
    func: &Function,
    cfg: &ControlFlowGraph,
    ememo: &mut BMap<Rc<BoundsMap>>,
    memo: &mut BMap<Rc<BoundsMap>>,
    visiting: &mut BSet,
    b: Block,
    x: Value,
) -> u64 {
    let m = entry_b(func, cfg, ememo, memo, visiting, b, 512);
    val_bnd(&m, func, x, 8)
}

/// `x`'s bound against entry-map `m`, descending `x`'s own def tree so
/// facts on intermediates (`iadd (bound-param), c`) stay tight. Leaves
/// resolve via the map, then `iconst`/`vmax`.
fn val_bnd(m: &BoundsMap, func: &Function, x: Value, depth: usize) -> u64 {
    if let Some(&u) = m.get(&x) {
        return u;
    }
    let x = func.dfg.resolve_aliases(x);
    if let Some(&u) = m.get(&x) {
        return u;
    }
    let ty = func.dfg.value_type(x);
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return vmax(func, x);
    }
    let um = umax_ty(ty);
    if depth == 0 {
        return vmax(func, x);
    }
    let Some(d) = func.dfg.value_def(x).inst() else {
        return m.get(&x).copied().unwrap_or_else(|| {
            iconst(func, x).map_or_else(|| vmax(func, x), |k| (k as u64) & um)
        });
    };
    let b = match func.dfg.insts[d] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => (imm.bits() as u64) & um,
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => val_bnd(m, func, arg, depth - 1),
        InstructionData::Binary { opcode, args } => {
            let (a, b) = (
                val_bnd(m, func, args[0], depth - 1),
                val_bnd(m, func, args[1], depth - 1),
            );
            match opcode {
                Opcode::Iadd | Opcode::UaddOverflow => {
                    a.checked_add(b).map_or(um, |s| s.min(um))
                }
                Opcode::Imul | Opcode::UmulOverflow => {
                    a.checked_mul(b).map_or(um, |s| s.min(um))
                }
                Opcode::Band => a.min(b),
                // `a - b` wraps to ~um when `b > a` — `a`'s bound only
                // carries through when `b` is provably 0.
                Opcode::Isub => {
                    if b == 0 {
                        a
                    } else {
                        um
                    }
                }
                Opcode::Ushr => {
                    if let Some(s) = iconst(func, args[1]) {
                        um >> ((s as u64) % u64::from(ty.bits()))
                    } else {
                        um
                    }
                }
                Opcode::Urem => iconst(func, args[1])
                    .filter(|&d| d > 0)
                    .map_or(um, |d| um.min((d as u64) - 1)),
                _ => return vmax(func, x),
            }
        }
        InstructionData::Ternary {
            opcode: Opcode::Select | Opcode::SelectSpectreGuard,
            args,
        } => val_bnd(m, func, args[1], depth - 1).max(val_bnd(m, func, args[2], depth - 1)),
        InstructionData::IntCompare { .. } => 1,
        _ => return vmax(func, x),
    };
    b.min(um)
}

/// Forward-propagate unsigned upper bounds across CFG edges — a
/// `brif (icmp uge d, 10)` proves `d <= 9` in the fall-through, params
/// join as the `max` of their edge args — and through add/mul/band
/// chains; kill provably-dead checks:
/// `umul_overflow`/`uadd_overflow` flags, `ult (iadd a,b), a` carries, and
/// compares vs constant the bounds decide. The peeled `acc*10+d` parse
/// chains (`d <= 9`, <= 8 digits) can't overflow their type.
pub fn ovkill(func: &mut Function, cfg: &ControlFlowGraph) -> usize {
    let mut ememo = BMap::default();
    let mut memo = BMap::default();
    let mut visiting = BSet::default();
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        let mut m = entry_b(func, &cfg, &mut ememo, &mut memo, &mut visiting, b, 512);
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            match func.dfg.insts[i] {
                InstructionData::Binary {
                    opcode: op @ (Opcode::UaddOverflow | Opcode::UmulOverflow),
                    args,
                } => {
                    let res = func.dfg.inst_results(i).to_vec();
                    if res.len() != 2 {
                        continue;
                    }
                    let um = umax_ty(func.dfg.value_type(res[0]));
                    let (a, x) = (bnd(&m, func, args[0]), bnd(&m, func, args[1]));
                    let ok = match op {
                        Opcode::UaddOverflow => a.checked_add(x),
                        _ => a.checked_mul(x),
                    };
                    let Some(lo) = ok.filter(|&s| s <= um) else {
                        inst_bounds(func, Rc::make_mut(&mut m), i);
                        continue;
                    };
                    let mut pos = FuncCursor::new(func).at_inst(i);
                    let nv = match op {
                        Opcode::UaddOverflow => pos.ins().iadd(args[0], args[1]),
                        _ => pos.ins().imul(args[0], args[1]),
                    };
                    let z = pos.ins().iconst(types::I8, 0);
                    pos.func.dfg.clear_results(i);
                    pos.func.dfg.change_to_alias(res[0], nv);
                    pos.func.dfg.change_to_alias(res[1], z);
                    pos.func.layout.remove_inst(i);
                    Rc::make_mut(&mut m).insert(nv, lo);
                    n += 1;
                }
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } => {
                    let ty = func.dfg.value_type(args[0]);
                    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                        inst_bounds(func, Rc::make_mut(&mut m), i);
                        continue;
                    }
                    let um = umax_ty(ty);
                    // `ult (a+b), a` / `ult (a+b), b`: the uadd carry —
                    // dead when `max(a)+max(b)` can't wrap.
                    if cond == IntCC::UnsignedLessThan {
                        let s = func.dfg.resolve_aliases(args[0]);
                        let c = func.dfg.resolve_aliases(args[1]);
                        let isum = func.dfg.value_def(s).inst();
                        let add = isum.and_then(|si| match func.dfg.insts[si] {
                            InstructionData::Binary {
                                opcode: Opcode::Iadd,
                                args: aa,
                            } => Some(aa),
                            _ => None,
                        });
                        if let Some(aa) = add {
                            let (a0, a1) = (
                                func.dfg.resolve_aliases(aa[0]),
                                func.dfg.resolve_aliases(aa[1]),
                            );
                            if (a0 == c || a1 == c)
                                && bnd(&m, func, aa[0])
                                    .checked_add(bnd(&m, func, aa[1]))
                                    .is_some_and(|s| s <= um)
                            {
                                func.replace(i).iconst(types::I8, 0);
                                n += 1;
                                continue;
                            }
                        }
                    }
                    // compares a bound decides outright.
                    let (cc, x, k) = if let Some(k) = iconst(func, args[1]) {
                        (cond, func.dfg.resolve_aliases(args[0]), k)
                    } else if let Some(k) = iconst(func, args[0]) {
                        (cond.swap_args(), func.dfg.resolve_aliases(args[1]), k)
                    } else {
                        inst_bounds(func, Rc::make_mut(&mut m), i);
                        continue;
                    };
                    let ku = (k as u64) & um;
                    let b = bnd(&m, func, x);
                    let f = match cc {
                        IntCC::UnsignedLessThan if b < ku => Some(1),
                        IntCC::UnsignedLessThanOrEqual if b <= ku => Some(1),
                        IntCC::UnsignedGreaterThan if b <= ku => Some(0),
                        IntCC::UnsignedGreaterThanOrEqual if b < ku => Some(0),
                        IntCC::Equal if b < ku => Some(0),
                        IntCC::NotEqual if b < ku => Some(1),
                        _ => None,
                    };
                    if let Some(f) = f {
                        func.replace(i).iconst(types::I8, f);
                        n += 1;
                        continue;
                    }
                    inst_bounds(func, Rc::make_mut(&mut m), i);
                }
                _ => inst_bounds(func, Rc::make_mut(&mut m), i),
            }
        }
    }
    n
}

/// `x % C ==/!= 0` needs only a divisibility test, not the remainder.
/// For odd C, `x·M` (M = C⁻¹ mod 2^w) is the quotient exactly when C|x:
/// unsigned `x·M <=u B`; signed `x·M + floor(B/2) <=u B`, B = (2^w-1)/C.
/// (LLVM emits the same magic for `x % 3 != 0` filters.)
fn divchk(pos: &mut FuncCursor, inst: Inst, cond: IntCC, args: [Value; 2], ty: Type) -> bool {
    // Multiplicative inverse of odd `c` mod 2^64 via Newton iteration —
    // doubles correct bits each step (c already has 3 from x₀ = c).
    fn modinv(c: u64) -> u64 {
        let mut x = c;
        for _ in 0..6 {
            x = x.wrapping_mul(2u64.wrapping_sub(c.wrapping_mul(x)));
        }
        x
    }
    let w = ty.bits() as u32;
    let umax = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
    // Normalize `icmp cc rem, 0` with the constant on the right.
    let (x, _d) = match (iconst(pos.func, args[0]), iconst(pos.func, args[1])) {
        (None, Some(0)) => (args[0], args[1]),
        (Some(0), None) => (args[1], args[0]),
        _ => return false,
    };
    let Some(i) = pos.func.dfg.resolved_value_def(x).inst() else {
        return false;
    };
    let InstructionData::Binary { opcode, args: ra } = pos.func.dfg.insts[i] else {
        return false;
    };
    let signed = match opcode {
        Opcode::Urem => false,
        Opcode::Srem => true,
        _ => return false,
    };
    // `x % C == 0` iff `x % |C| == 0` — take the magnitude; the masked
    // value must itself be odd and >= 3 for the magic form. (`iconst`
    // returns the raw bit pattern — sign-extend to the operand width
    // for `srem` so a stored -3 isn't read as a huge divisor.)
    let Some(c) = iconst(pos.func, ra[1]).map(|c| {
        let cu = c as u64 & umax;
        if signed && cu >> (w - 1) != 0 {
            ((cu | !umax) as i64).unsigned_abs()
        } else {
            cu
        }
    }) else {
        return false;
    };
    if c < 3 || c % 2 == 0 {
        return false;
    }
    let m = modinv(c) & umax;
    let b = umax / c;
    let xv = ra[0];
    let mk = |pos: &mut FuncCursor, k: u64| pos.ins().iconst(ty, k as i64);
    let km = mk(pos, m);
    let p = pos.ins().imul(xv, km);
    let p = if signed {
        let ko = mk(pos, b / 2);
        pos.ins().iadd(p, ko)
    } else {
        p
    };
    let cc = if cond == IntCC::Equal {
        IntCC::UnsignedLessThanOrEqual
    } else {
        IntCC::UnsignedGreaterThan
    };
    let k = mk(pos, b);
    pos.func.replace(inst).icmp(cc, p, k);
    true
}

/// `imul x, d·2^k` (d ∈ {3,5,9}, k ∈ 1..=3) → `ishl (imul x, d), k` —
/// the odd factor lowers to one `lea (x, x·(d-1))` (x64
/// `PLIRON_FPEEL64_IMULEA` rule) and the `ishl` folds into a consuming
/// `iadd`'s amode as `base + idx<<k`. `parse::<u32>`'s `acc·10 + digit`
/// then emits `lea` + `lea` like LLVM instead of `imul` + `lea`.
/// Gated on every use being an `iadd`: anywhere else the `ishl`
/// materializes and the split is a wash. Runs in `post_sweep` — the
/// `umul_overflow → imul` rewrite (`ovf`) only produces the plain
/// `imul x, 10` there. x64 only — the `·2^k` tail is a real extra
/// inst everywhere else.
/// `(x << k) * C` -> `x * (C << k)` (exact mod `2^W` for constant `k`, `C`).
/// Cranelift's `arithmetic.isle:733` handles only `k == 1`; multiplicative
/// hashes such as `lz4_flex`'s `((x << 24) * 0x00cf_1bbc_dcbb) >> 52` keep an
/// extra shift on every probe (`PLIRON_MUL_SHL_FOLD=1`, default-off).
fn mul_shl_fold(func: &mut Function) -> usize {
    let mut edits: Vec<(Inst, Value, types::Type, u64)> = Vec::new();
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            let InstructionData::Binary {
                opcode: Opcode::Imul,
                args,
            } = func.dfg.insts[inst]
            else {
                continue;
            };
            let res = func.dfg.first_result(inst);
            let ty = func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
                continue;
            }
            let hit = (0..2).find_map(|i| {
                let c = iconst(func, args[i])? as u64;
                let other = func.dfg.resolve_aliases(args[1 - i]);
                let si = func.dfg.value_def(other).inst()?;
                let InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    args: sargs,
                } = func.dfg.insts[si]
                else {
                    return None;
                };
                let k = iconst(func, sargs[1])? as u64;
                let x = func.dfg.resolve_aliases(sargs[0]);
                Some((x, c, k))
            });
            let Some((x, c, k)) = hit else { continue };
            let sh = (k as u32) & (ty.bits() - 1);
            if sh == 0 {
                continue;
            }
            let c_new = c.wrapping_shl(sh) & umax_ty(ty);
            edits.push((inst, x, ty, c_new));
        }
    }
    let n = edits.len();
    for (inst, x, ty, c_new) in edits {
        let mut pos = FuncCursor::new(func).at_inst(inst);
        if c_new == 0 {
            let r = pos.func.dfg.first_result(inst);
            let z = pos.ins().iconst(ty, 0);
            pos.func.dfg.clear_results(inst);
            pos.func.dfg.change_to_alias(r, z);
            pos.func.layout.remove_inst(inst);
        } else {
            let kc = pos.ins().iconst(ty, c_new as i64);
            pos.func.replace(inst).imul(x, kc);
        }
    }
    n
}

/// Fold `iadd.T(ireduce.T(a), ireduce.T(b))` to `ireduce.T(s)` when the same
/// block already computes `s = iadd.W(a, b)` (or `b, a`). Eliminates the
/// duplicate narrow add in `lz4_flex::compress_internal`'s hash update
/// (`PLIRON_RED_ADD_CSE=1`, default-off).
fn red_add_cse(func: &mut Function) -> usize {
    let mut n = 0;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        // Map canonical wide pair -> (first index, inst, result).
        let mut wide: rustc_hash::FxHashMap<(Value, Value), (usize, Inst, Value)> =
            rustc_hash::FxHashMap::default();
        let mut pos_in_b: rustc_hash::FxHashMap<Value, usize> = rustc_hash::FxHashMap::default();
        for (idx, &i) in insts.iter().enumerate() {
            for &r in func.dfg.inst_results(i) {
                pos_in_b.insert(func.dfg.resolve_aliases(r), idx);
            }
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let res = func.dfg.first_result(i);
            let ty = func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() {
                continue;
            }
            let a = func.dfg.resolve_aliases(args[0]);
            let c = func.dfg.resolve_aliases(args[1]);
            let key = if a.as_u32() <= c.as_u32() { (a, c) } else { (c, a) };
            wide.entry(key).or_insert((idx, i, res));
        }
        if wide.is_empty() {
            continue;
        }
        let reduce_src = |func: &Function, v: Value, dst_ty: types::Type| -> Option<Value> {
            let rv = func.dfg.resolve_aliases(v);
            let di = func.dfg.value_def(rv).inst()?;
            let InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } = func.dfg.insts[di]
            else {
                return None;
            };
            if func.dfg.value_type(rv) != dst_ty {
                return None;
            }
            Some(func.dfg.resolve_aliases(arg))
        };
        let mut moved: rustc_hash::FxHashSet<Inst> = rustc_hash::FxHashSet::default();
        for (idx, &i) in insts.iter().enumerate() {
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let res = func.dfg.first_result(i);
            let dst_ty = func.dfg.value_type(res);
            if !dst_ty.is_int() || dst_ty.is_vector() {
                continue;
            }
            let (Some(a), Some(c)) = (
                reduce_src(func, args[0], dst_ty),
                reduce_src(func, args[1], dst_ty),
            ) else {
                continue;
            };
            let wide_ty = func.dfg.value_type(a);
            if wide_ty != func.dfg.value_type(c) || wide_ty.bits() <= dst_ty.bits() {
                continue;
            }
            let key = if a.as_u32() <= c.as_u32() { (a, c) } else { (c, a) };
            let Some(&(widx, wi, wres)) = wide.get(&key) else {
                continue;
            };
            if wi == i {
                continue;
            }
            // If `wi` sits later in this block, it is pure so hoist it before
            // `i` provided both operands are already available before `i`.
            if widx > idx {
                if moved.contains(&wi) {
                    continue;
                }
                let ok_a = pos_in_b.get(&a).is_none_or(|&p| p < idx);
                let ok_c = pos_in_b.get(&c).is_none_or(|&p| p < idx);
                if !(ok_a && ok_c) {
                    continue;
                }
                func.layout.remove_inst(wi);
                func.layout.insert_inst(wi, i);
                moved.insert(wi);
                if let Some(slot) = wide.get_mut(&key) {
                    slot.0 = idx;
                }
            }
            let mut pos = FuncCursor::new(func).at_inst(i);
            let nr = pos.ins().ireduce(dst_ty, wres);
            pos.func.dfg.clear_results(i);
            pos.func.dfg.change_to_alias(res, nr);
            pos.func.layout.remove_inst(i);
            n += 1;
        }
    }
    n
}

fn mulea_sweep(func: &mut Function) -> usize {
    let mut n = 0;
    let mut uses: Option<crate::uses::Uses> = None;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::Binary {
                opcode: Opcode::Imul,
                args,
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            let res = pos.func.dfg.first_result(inst);
            let ty = pos.func.dfg.value_type(res);
            if !ty.is_int() || ty.is_vector() || !(ty.bits() == 32 || ty.bits() == 64) {
                continue;
            }
            let hit = (0..2).find_map(|i| {
                let c = iconst(pos.func, args[i])? as u64;
                let x = pos.func.dfg.resolve_aliases(args[1 - i]);
                (1..=3).find_map(|k| {
                    let d = c >> k;
                    (d << k == c && matches!(d, 3 | 5 | 9)).then_some((x, d, k))
                })
            });
            let Some((x, d, k)) = hit else { continue };
            if !mulea_all_iadd(pos.func, res, &mut uses) {
                continue;
            }
            let dc = pos.ins().iconst(ty, d as i64);
            let t = pos.ins().imul(x, dc);
            pos.func.replace(inst).ishl_imm_s(t, k as i64);
            n += 1;
        }
    }
    n
}

/// Every use of `v` is an `iadd` — the `PLIRON_FPEEL64_IMULEA` split of
/// `x·(d·2^k)` into `imul x, d` + `ishl …, k` is a strict win only
/// then: x64 folds the `ishl` into each `iadd`'s `base + idx<<k` amode.
/// Lazily builds one `Uses` index for the whole sweep.
fn mulea_all_iadd(
    func: &Function,
    v: Value,
    uses: &mut Option<crate::uses::Uses>,
) -> bool {
    let u = uses.get_or_insert_with(|| crate::uses::Uses::new(func));
    let sites = u.sites(func.dfg.resolve_aliases(v));
    !sites.is_empty()
        && sites
            .iter()
            .all(|&(_, i)| func.dfg.insts[i].opcode() == Opcode::Iadd)
}

/// Inst-arg + branch-arg use counts for every value, built on demand.
fn use_counts(func: &Function) -> FxHashMap<Value, usize> {
    let mut m: FxHashMap<Value, usize> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                *m.entry(func.dfg.resolve_aliases(a)).or_default() += 1;
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(x) = a {
                        *m.entry(func.dfg.resolve_aliases(x)).or_default() += 1;
                    }
                }
            }
        }
    }
    m
}

/// What `icmp cc (select c, ka, kb), k` reduced to.
enum SelFold {
    /// The compare is constant regardless of `c`.
    K(bool),
    /// The compare is `c`'s truth value, or its negation.
    C(Value, bool),
}

/// Lane constant: `iconst`, `splat(k)`, or a uniform `vconst` — the
/// per-lane value as u64 (vector bounds reach the compares as splats).
fn kof(func: &Function, v: Value) -> Option<u64> {
    let v = func.dfg.resolve_aliases(v);
    let d = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[d] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits() as u64),
        InstructionData::Unary {
            opcode: Opcode::Splat,
            arg,
        } => kof(func, arg),
        InstructionData::UnaryConst {
            opcode: Opcode::Vconst,
            constant_handle,
        } => {
            let ty = func.dfg.value_type(func.dfg.first_result(d));
            let lb = (ty.lane_bits() / 8) as usize;
            if lb == 0 || lb > 8 {
                return None;
            }
            let d = func.dfg.constants.get(constant_handle).as_slice();
            if d.is_empty() || d.len() % lb != 0 || !d.chunks(lb).all(|c| c == &d[..lb]) {
                return None;
            }
            let mut k = 0u64;
            for (i, &b) in d[..lb].iter().enumerate() {
                k |= (b as u64) << (8 * i);
            }
            Some(k)
        }
        _ => None,
    }
}

/// What `a && b` reduced to when both are unsigned compares on `x`.
enum RgFold {
    /// `(x - lo) <u w` — one sub+compare; `lo`'s bound value is reused
    /// for the subtract. The `Option` is a `& 1`-per-lane mask a side
    /// carried — vector `icmp` lanes are all-ones and the merged
    /// compare must be re-normalized to 0/1.
    Ck(Value, Value, u64, Option<Value>),
    /// The range is empty or covers the whole type.
    K(bool),
}

/// `a && b` as the range test `x ∈ [lo, hi)` / `[lo, hi]` — the
/// two-compare predicate `Range*::contains`/`matches!` emit — rewritten
/// as `(x - lo) <u w`: one sub+icmp instead of two icmps and the merge
/// op, and one `pcmpgtd` group per lane under loopvec.
fn rgpair(func: &Function, a: Value, b: Value) -> Option<RgFold> {
    // `(x, cc, k, kv, m01)` for `icmp cc x, k` or `icmp cc k, x` —
    // `kv` the bound value itself (`iconst`/`splat`) so the subtract
    // can reuse the materialized splat instead of minting a second
    // one; `m01` a `& 1`-per-lane normalizer the merge must reapply.
    let cmp = |v: Value| -> Option<(Value, IntCC, u64, Value, Option<Value>)> {
        let mut v = func.dfg.resolve_aliases(v);
        // `band c, m` around an `icmp` is i1-normalization residue: a
        // scalar compare is already 0/1 so an odd mask is a no-op; a
        // vector compare's all-ones lanes need the `& splat(1)` kept
        // (and only the all-ones mask vanishes outright).
        let mut m01 = None;
        loop {
            let d = func.dfg.value_def(v).inst()?;
            let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = func.dfg.insts[d]
            else {
                break;
            };
            let mut next = None;
            for &a in args.iter() {
                let other = if a == args[0] { args[1] } else { args[0] };
                let Some(k) = kof(func, a) else { continue };
                let lb = func.dfg.value_type(other).lane_bits();
                let lm = if lb >= 64 { u64::MAX } else { (1u64 << lb) - 1 };
                if !func.dfg.value_type(v).is_vector() {
                    if k & 1 == 1 {
                        next = Some(other);
                        break;
                    }
                } else if k & lm == lm {
                    next = Some(other);
                    break;
                } else if k == 1 {
                    m01 = Some(func.dfg.resolve_aliases(a));
                    next = Some(other);
                    break;
                }
            }
            v = func.dfg.resolve_aliases(next?);
        }
        let d = func.dfg.value_def(v).inst()?;
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args,
        } = func.dfg.insts[d]
        else {
            return None;
        };
        if let Some(k) = kof(func, args[1]) {
            Some((
                func.dfg.resolve_aliases(args[0]),
                cond,
                k,
                func.dfg.resolve_aliases(args[1]),
                m01,
            ))
        } else {
            Some((
                func.dfg.resolve_aliases(args[1]),
                cond.swap_args(),
                kof(func, args[0])?,
                func.dfg.resolve_aliases(args[0]),
                m01,
            ))
        }
    };
    let (x1, c1, k1, v1, m1) = cmp(a)?;
    let (x2, c2, k2, v2, m2) = cmp(b)?;
    if x1 != x2 {
        return None;
    }
    let ty = func.dfg.value_type(x1);
    if !ty.lane_type().is_int() || ty.lane_bits() > 64 {
        return None;
    }
    let lb = ty.lane_bits();
    let umax = if lb == 64 { u64::MAX } else { (1u64 << lb) - 1 };
    // One side must give the lo bound (`x >= k`), the other the
    // exclusive hi bound (`x < k`); extra same-side compares just
    // tighten their bound.
    let (mut lo, mut hi, mut lo_v) = (None::<u128>, None::<u128>, x1);
    for (cc, k, kv) in [(c1, k1 & umax, v1), (c2, k2 & umax, v2)] {
        match cc {
            IntCC::UnsignedGreaterThanOrEqual => {
                if lo.is_none_or(|s| k as u128 >= s) {
                    lo_v = kv;
                }
                lo = Some(lo.map_or(k as u128, |s| s.max(k as u128)))
            }
            IntCC::UnsignedGreaterThan => {
                if lo.is_none_or(|s| k as u128 + 1 >= s) {
                    lo_v = kv;
                }
                lo = Some(lo.map_or(k as u128 + 1, |s| s.max(k as u128 + 1)))
            }
            IntCC::UnsignedLessThan => hi = Some(hi.map_or(k as u128, |s| s.min(k as u128))),
            IntCC::UnsignedLessThanOrEqual => {
                hi = Some(hi.map_or(k as u128 + 1, |s| s.min(k as u128 + 1)))
            }
            _ => return None,
        }
    }
    let (lo, hi) = (lo?, hi?);
    if hi <= lo {
        return Some(RgFold::K(false));
    }
    if lo == 0 && hi > umax as u128 {
        return Some(RgFold::K(true));
    }
    Some(RgFold::Ck(x1, lo_v, (hi - lo) as u64, m1.or(m2)))
}

/// `band`/`select c1,c2,0` merges of unsigned range compares —
/// `ifconv2` mints the select form, which the main `clifpeep` run is
/// too early to see, so this also runs as its own step right after it
/// (before `loopvec`, which turns the single compare into one
/// `pcmpgtd` group per lane).
pub fn rgmerge(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let f = match pos.func.dfg.insts[inst] {
                InstructionData::Binary {
                    opcode: Opcode::Band,
                    args,
                } => rgpair(pos.func, args[0], args[1]),
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } if iconst(pos.func, args[2]) == Some(0) => rgpair(pos.func, args[0], args[1]),
                // `bitselect m, t, 0` is `band m, t` — loopvec's
                // vectorized `select` arrives this way.
                InstructionData::Ternary {
                    opcode: Opcode::Bitselect,
                    args,
                } if kof(pos.func, args[2]) == Some(0) => {
                    if let Some(f) = rgpair(pos.func, args[0], args[1]) {
                        Some(f)
                    } else {
                        let (m, t) = (args[0], args[1]);
                        pos.func.replace(inst).band(m, t);
                        n += 1;
                        continue;
                    }
                }
                _ => None,
            };
            if let Some(f) = f {
                n += rgapply(&mut pos, inst, f);
            }
        }
    }
    n
}

/// A `ty`-typed materialized `k` — `iconst` scalar or a splat `vconst`
/// for vectors.
fn kvconst(pos: &mut FuncCursor, ty: Type, k: u64) -> Value {
    if !ty.is_vector() {
        return pos.ins().iconst(ty, k as i64);
    }
    let lb = (ty.lane_bits() / 8) as usize;
    let k = k & if lb == 8 {
        u64::MAX
    } else {
        (1u64 << (lb * 8)) - 1
    };
    let mut bytes = Vec::with_capacity(lb * ty.lane_count() as usize);
    for _ in 0..ty.lane_count() {
        bytes.extend_from_slice(&k.to_le_bytes()[..lb]);
    }
    let h = pos.func.dfg.constants.insert(bytes.into());
    pos.ins().vconst(ty, h)
}

/// Emit an `rgpair` fold in place of `inst`. Scalar `select`s/`band`s
/// of `icmp`s yield `i8` like the replacement compare; vector bands
/// keep the all-ones lane mask.
fn rgapply(pos: &mut FuncCursor, inst: Inst, f: RgFold) -> usize {
    match f {
        RgFold::K(b) => {
            let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
            if ty.is_vector() {
                let n = (ty.lane_bits() / 8) as usize * ty.lane_count() as usize;
                let h = pos
                    .func
                    .dfg
                    .constants
                    .insert(vec![if b { 0xff } else { 0 }; n].into());
                pos.func.replace(inst).vconst(ty, h);
            } else {
                pos.func.replace(inst).iconst(ty, b as i64);
            }
        }
        RgFold::Ck(x, lo_v, w, m01) => {
            let ty = pos.func.dfg.value_type(x);
            // `lo_v` is the compare's own bound operand — the splat or
            // `iconst` as-materialized, so `x - lo` costs one inst.
            let x = if kof(pos.func, lo_v) == Some(0) {
                x
            } else {
                pos.ins().isub(x, lo_v)
            };
            let w = kvconst(pos, ty, w);
            match m01 {
                Some(m) => {
                    let c = pos.ins().icmp(IntCC::UnsignedLessThan, x, w);
                    pos.func.replace(inst).band(c, m);
                }
                None => {
                    pos.func.replace(inst).icmp(IntCC::UnsignedLessThan, x, w);
                }
            }
        }
    }
    1
}

/// `icmp cc (select c, ka, kb), k` with `ka`/`kb` constants: evaluate
/// `ka cc k` and `kb cc k` at the compare width — equal results make the
/// compare a flag constant, a split makes it `c` (`K(false)`) or `!c`
/// (`K(true)`). One `uextend`/`ireduce` around the `select` is just arm
/// masking to the compare width, so it looks through a single wrapper.
fn icmp_selfold(func: &Function, x: Value, cc: IntCC, k: u64, w: u32) -> Option<SelFold> {
    let mut v = func.dfg.resolve_aliases(x);
    if let Some(d) = func.dfg.value_def(v).inst()
        && let InstructionData::Unary {
            opcode: Opcode::Uextend | Opcode::Ireduce,
            arg,
        } = func.dfg.insts[d]
    {
        v = func.dfg.resolve_aliases(arg);
    }
    let d = func.dfg.value_def(v).inst()?;
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: [c, a, b],
    } = func.dfg.insts[d]
    else {
        return None;
    };
    let (Some(ka), Some(kb)) = (iconst(func, a), iconst(func, b)) else {
        return None;
    };
    if w > 64 {
        return None;
    }
    // Arm values at the compare width: `ireduce` truncates them to `w`
    // bits, `uextend` zero-pads from the select's own (narrower) width —
    // masking to `min(aw, w)` covers both.
    let aw = func.dfg.value_type(func.dfg.first_result(d)).bits();
    let am = if aw.min(w) == 64 {
        u64::MAX
    } else {
        (1u64 << aw.min(w)) - 1
    };
    let m = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
    let s = |v: i64| (v as u64) & am;
    let (sa, sb, sk) = (s(ka), s(kb), k & m);
    let sx = |a: u64| {
        let (x, y) = (sext(a, w), sext(sk, w));
        match cc {
            IntCC::Equal => a == sk,
            IntCC::NotEqual => a != sk,
            IntCC::SignedLessThan => x < y,
            IntCC::SignedGreaterThanOrEqual => x >= y,
            IntCC::SignedGreaterThan => x > y,
            IntCC::SignedLessThanOrEqual => x <= y,
            IntCC::UnsignedLessThan => a < sk,
            IntCC::UnsignedGreaterThanOrEqual => a >= sk,
            IntCC::UnsignedGreaterThan => a > sk,
            IntCC::UnsignedLessThanOrEqual => a <= sk,
        }
    };
    let c = func.dfg.resolve_aliases(c);
    match (sx(sa), sx(sb)) {
        (t, f) if t == f => Some(SelFold::K(t)),
        (true, false) => Some(SelFold::C(c, false)),
        (false, true) => Some(SelFold::C(c, true)),
        _ => unreachable!(),
    }
}

/// Guarded bit-table probe: `icmp ne (band (ushr s, c), 1), 0` where
/// `s = select(icmp ult c, N), K, 0` — rustc's unicode tables emit this
/// (`char::is_whitespace` picks `K` when `c < 64` so the shift can't
/// wrap). The probe is nonzero only when bit `c` of `K` is set, which
/// requires `c <= msb(K)` anyway — so the `select` collapses into a
/// tightened bound: `(c <=u msb(K)) && (K >> c) & 1`. Drops the `cmov`
/// `select` and lets `K` ride a register/`bt` index directly — LLVM's
/// `cmp c,msb+1; ja; bt` shape.
fn bittab(pos: &mut FuncCursor, inst: Inst, args: [Value; 2]) -> bool {
    // `icmp ne x, 0` (const on either side).
    let x = if iconst(pos.func, args[1]) == Some(0) {
        args[0]
    } else if iconst(pos.func, args[0]) == Some(0) {
        args[1]
    } else {
        return false;
    };
    // `x` must be `(ushr s, e) & 1`.
    let Some((u, 1)) = bin_k(pos.func, x, Opcode::Band) else {
        return false;
    };
    let u = pos.func.dfg.resolve_aliases(u);
    let Some(ui) = pos.func.dfg.value_def(u).inst() else {
        return false;
    };
    let InstructionData::Binary {
        opcode: Opcode::Ushr,
        args: ua,
    } = pos.func.dfg.insts[ui]
    else {
        return false;
    };
    // `s` must be `select g, K, 0`.
    let s = pos.func.dfg.resolve_aliases(ua[0]);
    let Some(si) = pos.func.dfg.value_def(s).inst() else {
        return false;
    };
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: sa,
    } = pos.func.dfg.insts[si]
    else {
        return false;
    };
    let Some(kv) = iconst(pos.func, sa[1]) else {
        return false;
    };
    if kv == 0 || iconst(pos.func, sa[2]) != Some(0) {
        return false;
    }
    // `g` must be `icmp ult c, N` (either operand order) with `msb(K) < N`.
    let g = pos.func.dfg.resolve_aliases(sa[0]);
    let Some(gi) = pos.func.dfg.value_def(g).inst() else {
        return false;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: gcc,
        args: ga,
    } = pos.func.dfg.insts[gi]
    else {
        return false;
    };
    let (c, n, gty) = if iconst(pos.func, ga[1]).is_some() {
        (
            pos.func.dfg.resolve_aliases(ga[0]),
            iconst(pos.func, ga[1]).unwrap(),
            gcc,
        )
    } else if iconst(pos.func, ga[0]).is_some() {
        (
            pos.func.dfg.resolve_aliases(ga[1]),
            iconst(pos.func, ga[0]).unwrap(),
            gcc.swap_args(),
        )
    } else {
        return false;
    };
    if gty != IntCC::UnsignedLessThan {
        return false;
    }
    let gbits = pos.func.dfg.value_type(c).bits();
    if gbits > 64 || n <= 0 || (gbits < 64 && n as u64 >= 1u64 << gbits) {
        return false;
    }
    // `n` past the mask's shift width would let `c >= width` reach the
    // `ushr`, which wraps its index mod width — the tightened
    // `c <= msb` guard must cut every such `c`, so `n <= width`.
    let sbits = pos.func.dfg.value_type(s).bits();
    if n > sbits as i64 {
        return false;
    }
    let msb = 63 - (kv as u64).leading_zeros() as i64;
    if msb < 0 || msb >= n {
        return false;
    }
    // The shift index must be `c` itself or `uextend c`.
    let e = pos.func.dfg.resolve_aliases(ua[1]);
    let e_ok = e == c
        || pos
            .func
            .dfg
            .value_def(e)
            .inst()
            .is_some_and(|d| match pos.func.dfg.insts[d] {
                InstructionData::Unary {
                    opcode: Opcode::Uextend,
                    arg,
                } => pos.func.dfg.resolve_aliases(arg) == c,
                _ => false,
            });
    if !e_ok {
        return false;
    }
    // `c <=u msb(K) && (K >> e) & 1 != 0`.
    let cty = pos.func.dfg.value_type(c);
    let lim = pos.ins().iconst(cty, msb);
    let g2 = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, c, lim);
    let sty = pos.func.dfg.value_type(s);
    let sh = pos.ins().ushr(sa[1], e);
    let one = pos.ins().iconst(sty, 1);
    let m = pos.ins().band(sh, one);
    let z = pos.ins().iconst(sty, 0);
    let b = pos.ins().icmp(IntCC::NotEqual, m, z);
    pos.func.replace(inst).band(g2, b);
    true
}

/// `x >=u 1`, `x >u 0`, `x <=u 0`, `x <u 1` are equality tests;
/// `icmp eq/ne (x + c1), c2` → `icmp eq/ne x, c2 - c1` (wrapping add is a
/// bijection, so equality survives the shift). Together they fold peeled
/// countdowns `x - k >=u 1` to a single `cmp x, k`.
fn icmp_eqfold(
    pos: &mut FuncCursor,
    inst: Inst,
    cond: IntCC,
    args: [Value; 2],
    ty: Type,
    uses: &mut Option<FxHashMap<Value, usize>>,
) -> bool {
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return false;
    }
    let ck = iconst(pos.func, args[1])
        .map(|k| (cond, args[0], k))
        .or_else(|| iconst(pos.func, args[0]).map(|k| (cond.swap_args(), args[1], k)));
    let eqcc = match ck {
        Some((IntCC::UnsignedGreaterThanOrEqual, _, 1))
        | Some((IntCC::UnsignedGreaterThan, _, 0)) => Some(IntCC::NotEqual),
        Some((IntCC::UnsignedLessThanOrEqual, _, 0)) | Some((IntCC::UnsignedLessThan, _, 1)) => {
            Some(IntCC::Equal)
        }
        _ => None,
    };
    if let Some(ncc) = eqcc {
        let x0 = ck.unwrap().1;
        let z = pos.ins().iconst(ty, 0);
        pos.func.replace(inst).icmp(ncc, x0, z);
        return true;
    }
    let Some((cc0, x0, k0)) = ck else {
        return false;
    };
    // Sound for eq/ne at any width: `(x + c1) == k` and `x == k - c1` are
    // the same test mod 2^bits. (Narrow widths were once gated off after a
    // strwork miscompile that was never traced to this fold; if it
    // resurfaces the downstream bug is still there to fix.)
    if !matches!(cc0, IntCC::Equal | IntCC::NotEqual) {
        return false;
    }
    // `isub` must be `x - c` — `c - x` doesn't shift.
    let issub = |v: Value| {
        let i = pos.func.dfg.resolved_value_def(v).inst()?;
        let InstructionData::Binary {
            opcode: Opcode::Isub,
            args: aa,
        } = pos.func.dfg.insts[i]
        else {
            return None;
        };
        iconst(pos.func, aa[1]).map(|c1| (aa[0], c1))
    };
    let adj = bin_k(pos.func, x0, Opcode::Iadd)
        .map(|(v, c1)| (v, k0.wrapping_sub(c1)))
        .or_else(|| issub(x0).map(|(v, c1)| (v, k0.wrapping_add(c1))))
        // `x ^ K == C` → `x == C ^ K` — `bandk`'s `band(bxor x,K),m →
        // bxor(band x,m),K&m` leaves exactly this shape; folding `^K`
        // into the compare makes the `band` the operand (UTF8-boundary
        // `b&0xC0==0x80` → `and;icmp` like LLVM emits).
        .or_else(|| bin_k(pos.func, x0, Opcode::Bxor).map(|(v, c1)| (v, k0 ^ c1)));
    let Some((v, kk)) = adj else { return false };
    // Only shift when `x0` is dead apart from this compare — then the
    // add/sub folds away entirely. When it's still needed (e.g. a loop's
    // latch `iv - c` passed back as the next IV), `icmp x0, 0` rides that
    // def for free and keeps the countdown-mergeable `x - c != 0` shape;
    // shifting to `icmp x, c` forced `lea`+`mov`+`cmp`+`jcc` on x64.
    if uses
        .get_or_insert_with(|| use_counts(pos.func))
        .get(&pos.func.dfg.resolve_aliases(x0))
        .copied()
        .unwrap_or(0)
        > 1
    {
        return false;
    }
    let c = pos.ins().iconst(ty, kk);
    pos.func.replace(inst).icmp(cc0, v, c);
    true
}

/// `isub x, k` → `iadd x, -k`: x64 lowers scalar iadd as `lea`, which
/// writes any reg without destroying the input — `sub`'s operand
/// destruction forces a `mov` when the input stays live (e.g. `n-1` as a
/// call arg next to loop-carried `n-2`). Runs late so the earlier loop
/// passes keep seeing canonical `isub` IV updates — which also makes it
/// the first icmp fold after punroll's peeled countdowns.
pub fn sublea(func: &mut Function, cfg: Option<&ControlFlowGraph>) -> usize {
    let mut n = 0;
    let mut uses = None;
    // Once per pass — `pass_enabled` is two string-keyed lookups.
    let icmpeq = crate::pass_enabled("PLIRON_ICMPEQFOLD");
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            // Post-punroll icmp normalization: the peeled countdowns and
            // shifted compares only exist once punroll has run.
            if icmpeq
                && let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } = pos.func.dfg.insts[inst]
            {
                let ty = pos.func.dfg.value_type(args[0]);
                if icmp_eqfold(&mut pos, inst, cond, args, ty, &mut uses) {
                    n += 1;
                }
                continue;
            }
            let InstructionData::Binary {
                opcode: Opcode::Isub,
                args,
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
            if !ty.is_int()
                || ty.is_vector()
                || ty.bits() > 64
                || iconst(pos.func, args[1]).is_none()
            {
                continue;
            }
            let k = iconst(pos.func, args[1]).unwrap();
            let nk = pos.ins().iconst(ty, k.wrapping_neg());
            pos.func.replace(inst).iadd(args[0], nk);
            n += 1;
        }
    }
    // Bound-propagated dead-check elimination — sees punroll's peeled
    // `acc*10+d` chains, which is where it pays.
    if crate::pass_enabled("PLIRON_OVKILL") {
        let k = ovkill(func, cfg.expect("PLIRON_OVKILL callers pass cfg"));
        if k > 0
            && pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
        {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::stats", "ovkill {k} {}", func.name)
            };
        }
        n += k;
    }
    n
}

/// `umin`/`umax`/`smin`/`smax` on scalar ints wider than a register (i128):
/// no Cranelift target lowers them — the egraph's `select(icmp)->min` rules
/// don't restrict by width, and loopvec's scalar reduction epilogue emits
/// `umin` for `u128` accumulators — so split them back into `icmp` + `select`
/// (which do lower on i128: cmp/sbcs + a pair of csel).
pub fn wide_minmax(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::Binary { opcode, args } = pos.func.dfg.insts[inst] else {
                continue;
            };
            let cc = match opcode {
                Opcode::Umin => IntCC::UnsignedLessThan,
                Opcode::Umax => IntCC::UnsignedGreaterThan,
                Opcode::Smin => IntCC::SignedLessThan,
                Opcode::Smax => IntCC::SignedGreaterThan,
                _ => continue,
            };
            let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
            if ty.is_vector() || !ty.is_int() || ty.bits() <= 64 {
                continue;
            }
            let [x, y] = args;
            let c = pos.ins().icmp(cc, x, y);
            pos.func.replace(inst).select(c, x, y);
            n += 1;
        }
    }
    n
}

// ===== selord: bool algebra over compare-outcome masks ===============
//
// An integer comparison's result partitions operand space into five
// disjoint classes: equal, unsigned-less ∧ signed-less, unsigned-less
// only (`x <u y` with `y` negative), signed-less only (`x` negative),
// and greater under both orders. Every `IntCC` is a subset of them, so
// booleans built from compares of the same pair collapse by mask
// arithmetic — `Ordering`'s `lt ? -1 : (ne ? 1 : 0)` nested `select`s
// answer `ord == Greater` as `ne & !lt` = `ugt` on the original
// operands, and `Option` tag decodes/`!c` spellings peel the same
// way.

/// x == y (all orders agree).
const OC_EQ: u8 = 1;
/// x <u y and x <s y.
const OC_LL: u8 = 2;
/// x <u y but x >=s y (x non-negative, y negative).
const OC_UL: u8 = 4;
/// x >=u y but x <s y (x negative, y non-negative).
const OC_SU: u8 = 8;
/// x >u y and x >s y.
const OC_GG: u8 = 16;
const OC_ALL: u8 = OC_EQ | OC_LL | OC_UL | OC_SU | OC_GG;

fn cc_mask(cc: IntCC) -> u8 {
    match cc {
        IntCC::Equal => OC_EQ,
        IntCC::NotEqual => OC_ALL & !OC_EQ,
        IntCC::UnsignedLessThan => OC_LL | OC_UL,
        IntCC::UnsignedLessThanOrEqual => OC_EQ | OC_LL | OC_UL,
        IntCC::UnsignedGreaterThan => OC_SU | OC_GG,
        IntCC::UnsignedGreaterThanOrEqual => OC_EQ | OC_SU | OC_GG,
        IntCC::SignedLessThan => OC_LL | OC_SU,
        IntCC::SignedLessThanOrEqual => OC_EQ | OC_LL | OC_SU,
        IntCC::SignedGreaterThan => OC_UL | OC_GG,
        IntCC::SignedGreaterThanOrEqual => OC_EQ | OC_UL | OC_GG,
    }
}

/// The negated compare (`!m` stays a single cc for every `IntCC`).
fn cc_inv(cc: IntCC) -> IntCC {
    match cc {
        IntCC::Equal => IntCC::NotEqual,
        IntCC::NotEqual => IntCC::Equal,
        IntCC::UnsignedLessThan => IntCC::UnsignedGreaterThanOrEqual,
        IntCC::UnsignedLessThanOrEqual => IntCC::UnsignedGreaterThan,
        IntCC::UnsignedGreaterThan => IntCC::UnsignedLessThanOrEqual,
        IntCC::UnsignedGreaterThanOrEqual => IntCC::UnsignedLessThan,
        IntCC::SignedLessThan => IntCC::SignedGreaterThanOrEqual,
        IntCC::SignedLessThanOrEqual => IntCC::SignedGreaterThan,
        IntCC::SignedGreaterThan => IntCC::SignedLessThanOrEqual,
        IntCC::SignedGreaterThanOrEqual => IntCC::SignedLessThan,
    }
}

/// The unique `IntCC` whose outcome set is `m`, if it's a single cc.
fn mask_cc(m: u8) -> Option<IntCC> {
    [
        IntCC::Equal,
        IntCC::NotEqual,
        IntCC::UnsignedLessThan,
        IntCC::UnsignedLessThanOrEqual,
        IntCC::UnsignedGreaterThan,
        IntCC::UnsignedGreaterThanOrEqual,
        IntCC::SignedLessThan,
        IntCC::SignedLessThanOrEqual,
        IntCC::SignedGreaterThan,
        IntCC::SignedGreaterThanOrEqual,
    ]
    .into_iter()
    .find(|&cc| cc_mask(cc) == m)
}

/// `a CC b` on `w`-bit constants (operands masked to width).
fn cc_eval(cc: IntCC, a: u64, b: u64, w: u32) -> bool {
    let m = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
    let (a, b) = (a & m, b & m);
    let (sa, sb) = (sext(a, w), sext(b, w));
    match cc {
        IntCC::Equal => a == b,
        IntCC::NotEqual => a != b,
        IntCC::UnsignedLessThan => a < b,
        IntCC::UnsignedLessThanOrEqual => a <= b,
        IntCC::UnsignedGreaterThan => a > b,
        IntCC::UnsignedGreaterThanOrEqual => a >= b,
        IntCC::SignedLessThan => sa < sb,
        IntCC::SignedLessThanOrEqual => sa <= sb,
        IntCC::SignedGreaterThan => sa > sb,
        IntCC::SignedGreaterThanOrEqual => sa >= sb,
    }
}

/// `v` as a 0/1 predicate over one fixed operand pair: returns
/// `(x, y, mask, src)` — `v != 0` exactly on `mask`'s outcome classes
/// of `x ? y`, and `src` is a canonical 0/1 value computing `mask`
/// when the peel found one (the innermost `icmp`). Peels
/// `uextend`/`ireduce`, `x & 1`, `x ^ 1`, `select c, 0, 1` / `1, 0`,
/// `icmp cc z, K` re-based through `z`'s own pair, and `select`s whose
/// cond and arms all live on the same pair. Anything non-bool (or a
/// select arm on a different pair) bails with `None`.
fn bool_mask(func: &Function, v: Value, depth: u32) -> Option<(Value, Value, u8, Option<Value>)> {
    if depth == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    let d = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[d] {
        InstructionData::Unary {
            opcode: Opcode::Uextend | Opcode::Ireduce,
            arg,
        } => bool_mask(func, arg, depth - 1),
        InstructionData::Binary { opcode, args } => {
            let inv = match opcode {
                Opcode::Band => false,
                Opcode::Bxor => true,
                _ => return None,
            };
            let (x, k) = bin_k_data(func, args)?;
            if k != 1 {
                return None;
            }
            let (x, y, m, src) = bool_mask(func, x, depth - 1)?;
            // `b ^ 1` flips the predicate only when `b` is 0/1 — which
            // `bool_mask`'s domain guarantees by construction. The inner
            // source computes `m`, not its complement: an inverted peel
            // has none (handing it on let `selord_icmp` alias
            // `icmp eq 1, (c ^ 1)` straight to `c`).
            Some((x, y, if inv { !m & OC_ALL } else { m }, if inv { None } else { src }))
        }
        InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args,
            ..
        } => {
            // `icmp cc z, K` where `z` is itself a bool re-bases onto
            // z's operand pair: `z ? cc(1,K) : cc(0,K)` in mask space.
            let pick = if let Some(k) = iconst(func, args[1]) {
                Some((cond, args[0], k))
            } else {
                iconst(func, args[0]).map(|k| (cond.swap_args(), args[1], k))
            };
            if let Some((c2, z, k)) = pick {
                // `z`'s mask is only its nonzero-ness: `select c, 2, -1`
                // is "always nonzero" yet never 1. The `cc(0,K)`/`cc(1,K)`
                // table needs `z` to be 0/1; `eq`/`ne` against 0 is the
                // truth test, valid for any `z`. Otherwise this compare is
                // a predicate on its own pair (below). Stage-2 rustc's
                // `collect_and_apply` read `uextend(select c,2,-1) == 1` as
                // `true` and kept NLL vars in opaque keys (2026-10-24).
                let zw = func.dfg.value_type(z).bits();
                let zmask = if zw >= 64 { u64::MAX } else { (1u64 << zw) - 1 };
                let truth = (k as u64) & zmask == 0 && matches!(c2, IntCC::Equal | IntCC::NotEqual);
                if (truth || is01(func, z, depth - 1))
                    && let Some((x, y, m, _)) = bool_mask(func, z, depth - 1)
                {
                    let ku = k as u64;
                    let m2 = (if cc_eval(c2, 0, ku, zw) { !m } else { 0 }
                        | if cc_eval(c2, 1, ku, zw) { m } else { 0 })
                        & OC_ALL;
                    // This icmp is the 0/1 value computing `m2`; `z`
                    // computes `m`, which differs whenever the compare
                    // negates (`icmp eq z, 0`).
                    return Some((x, y, m2, Some(v)));
                }
            }
            // Canonical pair names: consumers compare pairs for equality
            // (`sel_cmp`/`selord_bit`/`selord_sel`), and an alias spelling
            // (`icmp ne v120, v_alias`) must not hide a shared pair.
            Some((
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
                cc_mask(cond),
                Some(v),
            ))
        }
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => {
            let c = func.dfg.resolve_aliases(args[0]);
            let (x, y, mc, cs) = bool_mask(func, c, depth - 1)?;
            // Arm masks over the same pair; a constant arm is all/none.
            let arm = |v: Value| -> Option<(u8, Option<Value>)> {
                let v = func.dfg.resolve_aliases(v);
                if let Some(k) = iconst(func, v) {
                    return Some((if k != 0 { OC_ALL } else { 0 }, None));
                }
                let (x2, y2, m, s) = bool_mask(func, v, depth - 1)?;
                (func.dfg.resolve_aliases(x2) == func.dfg.resolve_aliases(x)
                    && func.dfg.resolve_aliases(y2) == func.dfg.resolve_aliases(y))
                .then_some((m, s))
            };
            let (ma, sa) = arm(args[1])?;
            let (mb, sb) = arm(args[2])?;
            let m = (ma & mc) | (mb & !mc & OC_ALL);
            // The composed select is a canonical bool — remember a
            // source value whenever the mask happens to be a known one.
            let src = if m == mc {
                cs
            } else if m == ma {
                sa
            } else if m == mb {
                sb
            } else {
                None
            };
            Some((x, y, m, src))
        }
        _ => None,
    }
}

/// What `icmp cc v, K` evaluates to.
enum CmpVal {
    /// Decided constant.
    K(bool),
    /// `mask` over operand pair `(x, y)` — materializes as `icmp`.
    P(Value, Value, u8),
    /// An existing canonical 0/1 value (negated when `neg`).
    V(Value, bool),
}

/// `v` coerced to an i8 bool at `pos` (`ireduce` of a wider 0/1).
fn bool_i8(pos: &mut FuncCursor, v: Value) -> Value {
    let v = pos.func.dfg.resolve_aliases(v);
    if pos.func.dfg.value_type(v) == types::I8 {
        v
    } else {
        pos.ins().ireduce(types::I8, v)
    }
}

/// Emit `!b` as an i8 bool: inverse `icmp` when `b` is one, else
/// `icmp eq b, 0`.
fn bool_not(pos: &mut FuncCursor, b: Value) -> Value {
    let b = pos.func.dfg.resolve_aliases(b);
    if let Some(d) = pos.func.dfg.value_def(b).inst()
        && let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args,
            ..
        } = pos.func.dfg.insts[d]
    {
        return pos.ins().icmp(cc_inv(cond), args[0], args[1]);
    }
    let b = bool_i8(pos, b);
    let z = pos.ins().iconst(types::I8, 0);
    pos.ins().icmp(IntCC::Equal, b, z)
}

/// What `v`'s truth reduces to given the compare `cc(·, K)` of a bool:
/// `z` is 0/1, so only `cc(0, K)`/`cc(1, K)` matter.
fn bool_cmp_k(func: &Function, v: Value, cc: IntCC, k: u64) -> CmpVal {
    let w = func.dfg.value_type(v).bits();
    match (cc_eval(cc, 0, k, w), cc_eval(cc, 1, k, w)) {
        (false, false) => CmpVal::K(false),
        (true, true) => CmpVal::K(true),
        (false, true) => CmpVal::V(v, false),
        (true, false) => CmpVal::V(v, true),
    }
}

/// Evaluate `icmp cc v, k` (`w` = operand width): constants decide,
/// bools re-base through `bool_mask`, and a `select` recurses arm-wise
/// so `icmp eq (select lt, -1, select ne, 1, 0), 1` reads
/// `!lt & ne` on the shared pair = `ugt`.
fn eval_cmp(func: &mut Function, v: Value, cc: IntCC, k: u64, w: u32, depth: u32) -> Option<CmpVal> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(kv) = ceval(func, v, 6) {
        return Some(CmpVal::K(cc_eval(cc, kv as u64, k, w)));
    }
    if is01(func, v, 4) {
        if let Some((x, y, m, src)) = bool_mask(func, v, 4) {
            let zw = func.dfg.value_type(v).bits();
            let t0 = cc_eval(cc, 0, k, zw);
            let t1 = cc_eval(cc, 1, k, zw);
            let m2 = (if t0 { !m } else { 0 } | if t1 { m } else { 0 }) & OC_ALL;
            // Mask survived untouched → the peeled source already is
            // the answer (`icmp ne (icmp ult), 0` → the inner icmp).
            if m2 == m && let Some(s) = src {
                return Some(CmpVal::V(s, false));
            }
            return Some(match m2 {
                0 => CmpVal::K(false),
                OC_ALL => CmpVal::K(true),
                m => CmpVal::P(x, y, m),
            });
        }
        return Some(bool_cmp_k(func, v, cc, k));
    }
    if depth >= 3 {
        return None;
    }
    let d = func.dfg.value_def(v).inst()?;
    // Opt-in `PLIRON_SELORD_BSWAP=1`: `iadd(b, c)` / `isub(b, c)` / `isub(c, b)`
    // where `b` is 0/1 takes only two values (`0±c`, `1±c`), e.g. the
    // `iadd(uext(x >u K), -1)` arm of egraph-lowered `memcmp`/`Ord::cmp`.
    if pliron_cfg::env_is("PLIRON_SELORD_BSWAP", "1")
        && let InstructionData::Binary {
            opcode: op @ (Opcode::Iadd | Opcode::Isub),
            args,
        } = func.dfg.insts[d]
    {
        let hit = match op {
            Opcode::Iadd => {
                if let Some(kv) = iconst(func, args[1])
                    && is01(func, args[0], 4)
                {
                    Some((args[0], kv as u64, (kv as u64).wrapping_add(1)))
                } else if let Some(kv) = iconst(func, args[0])
                    && is01(func, args[1], 4)
                {
                    Some((args[1], kv as u64, (kv as u64).wrapping_add(1)))
                } else {
                    None
                }
            }
            Opcode::Isub => {
                if let Some(kv) = iconst(func, args[1])
                    && is01(func, args[0], 4)
                {
                    Some((
                        args[0],
                        0u64.wrapping_sub(kv as u64),
                        1u64.wrapping_sub(kv as u64),
                    ))
                } else if let Some(kv) = iconst(func, args[0])
                    && is01(func, args[1], 4)
                {
                    Some((args[1], kv as u64, (kv as u64).wrapping_sub(1)))
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((b, v0, v1)) = hit {
            let b = func.dfg.resolve_aliases(b);
            let t0 = cc_eval(cc, v0, k, w);
            let t1 = cc_eval(cc, v1, k, w);
            if let Some((x, y, m, src)) = bool_mask(func, b, 4) {
                let m2 = (if t0 { !m } else { 0 } | if t1 { m } else { 0 }) & OC_ALL;
                if m2 == m
                    && let Some(s) = src
                {
                    return Some(CmpVal::V(s, false));
                }
                return Some(match m2 {
                    0 => CmpVal::K(false),
                    OC_ALL => CmpVal::K(true),
                    m => CmpVal::P(x, y, m),
                });
            }
            return Some(match (t0, t1) {
                (false, false) => CmpVal::K(false),
                (true, true) => CmpVal::K(true),
                (false, true) => CmpVal::V(b, false),
                (true, false) => CmpVal::V(b, true),
            });
        }
    }
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args,
    } = func.dfg.insts[d]
    else {
        return None;
    };
    let c = func.dfg.resolve_aliases(args[0]);
    let ea = eval_cmp(func, args[1], cc, k, w, depth + 1)?;
    let eb = eval_cmp(func, args[2], cc, k, w, depth + 1)?;
    sel_cmp(func, c, ea, eb)
}

/// `select c, ea, eb` where `ea`/`eb` are evaluated compare results.
/// Only fires when `c`'s own predicate shares the pair (so the select
/// mask-combines) or both arms collapsed to constants.
fn sel_cmp(func: &mut Function, c: Value, ea: CmpVal, eb: CmpVal) -> Option<CmpVal> {
    use CmpVal::*;
    if let (K(a), K(b)) = (&ea, &eb) {
        let (a, b) = (*a, *b);
        if a == b {
            return Some(K(a));
        }
        // `c ? 1 : 0` is truthy(c), `c ? 0 : 1` its negation — re-base
        // on c's pair when it has one so the Ordering decode keeps
        // collapsing.
        if let Some((x, y, mc, _)) = bool_mask(func, c, 4) {
            return Some(P(x, y, if a { mc } else { !mc & OC_ALL }));
        }
        if is01(func, c, 4) {
            return Some(V(c, !a));
        }
        return None;
    }
    let (x, y, mc, _) = bool_mask(func, c, 4)?;
    let pair = |e: &CmpVal| -> Option<u8> {
        match e {
            K(t) => Some(if *t { OC_ALL } else { 0 }),
            P(x2, y2, m) => (*x2 == x && *y2 == y).then_some(*m),
            V(v, neg) => bool_mask(func, *v, 4)
                .filter(|&(x2, y2, _, _)| {
                    func.dfg.resolve_aliases(x2) == x && func.dfg.resolve_aliases(y2) == y
                })
                .map(|(_, _, m, _)| if *neg { !m & OC_ALL } else { m }),
        }
    };
    let (ma, mb) = (pair(&ea)?, pair(&eb)?);
    Some(P(x, y, (ma & mc) | (mb & !mc & OC_ALL)))
}

/// Lazily-built `icmp` reuse table: `(cc, a, b)` → producing insts, plus
/// the domtree for the dominance check. An Ordering decode repeats the
/// same compares in every sibling block — reuse avoids minting a second
/// `icmp ne` next to the one it replaced.
pub(crate) struct CmpReuse {
    imap: FxHashMap<(IntCC, Value, Value), Vec<Inst>>,
    /// For `PLIRON_SELORD_BSWAP`: `icmp eq/ne x, K` indexed by masked `K` bits
    /// so `bswap(x) == bswap(K)` can alias directly to a dominating compare
    /// with a different `iconst` Value ID (letting `edgeknown::retests` fire).
    eq_k: FxHashMap<(IntCC, Value, u64), Vec<Inst>>,
    dt: DominatorTree,
}

impl CmpReuse {
    fn new(func: &Function) -> Self {
        use cranelift_codegen::dominator_tree::DominatorTree;
        let cfg = ControlFlowGraph::with_function(func);
        let mut imap: FxHashMap<(IntCC, Value, Value), Vec<Inst>> = FxHashMap::default();
        let mut eq_k: FxHashMap<(IntCC, Value, u64), Vec<Inst>> = FxHashMap::default();
        let bswap_on = pliron_cfg::env_is("PLIRON_SELORD_BSWAP", "1");
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                if let InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                    ..
                } = func.dfg.insts[i]
                {
                    let a0 = func.dfg.resolve_aliases(args[0]);
                    let a1 = func.dfg.resolve_aliases(args[1]);
                    imap.entry((cond, a0, a1)).or_default().push(i);
                    if bswap_on && matches!(cond, IntCC::Equal | IntCC::NotEqual) {
                        let mask = umax_ty(func.dfg.value_type(a0));
                        if let Some(k) = iconst(func, a1) {
                            eq_k.entry((cond, a0, (k as u64) & mask))
                                .or_default()
                                .push(i);
                        } else if let Some(k) = iconst(func, a0) {
                            eq_k.entry((cond, a1, (k as u64) & mask))
                                .or_default()
                                .push(i);
                        }
                    }
                }
            }
        }
        Self {
            imap,
            eq_k,
            dt: DominatorTree::with_function(func, &cfg),
        }
    }

    fn get_eq_k(&self, func: &Function, cc: IntCC, x: Value, k: i64, at: Inst) -> Option<Value> {
        let mask = umax_ty(func.dfg.value_type(x));
        let ku = (k as u64) & mask;
        for &ci in self.eq_k.get(&(cc, x, ku))? {
            if func.layout.inst_block(ci).is_none() {
                continue;
            }
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: c2,
                args,
                ..
            } = func.dfg.insts[ci]
            else {
                continue;
            };
            if c2 != cc || !self.dt.try_dominates(ci, at, &func.layout) {
                continue;
            }
            let a0 = func.dfg.resolve_aliases(args[0]);
            let a1 = func.dfg.resolve_aliases(args[1]);
            let ok = (a0 == x && iconst(func, a1).is_some_and(|c| (c as u64) & mask == ku))
                || (a1 == x && iconst(func, a0).is_some_and(|c| (c as u64) & mask == ku));
            if ok {
                return Some(func.dfg.first_result(ci));
            }
        }
        None
    }

    /// A dominating `icmp cc x, y` already producing this compare.
    /// Re-checks the cached inst's data — selord's in-place rewrites
    /// can retarget a compare since the table was built.
    fn get(&self, func: &Function, cc: IntCC, x: Value, y: Value, at: Inst) -> Option<Value> {
        for &ci in self.imap.get(&(cc, x, y))? {
            if func.layout.inst_block(ci).is_none() {
                continue;
            }
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: c2,
                args,
                ..
            } = func.dfg.insts[ci]
            else {
                continue;
            };
            if c2 == cc
                && func.dfg.resolve_aliases(args[0]) == x
                && func.dfg.resolve_aliases(args[1]) == y
                && self.dt.try_dominates(ci, at, &func.layout)
            {
                return Some(func.dfg.first_result(ci));
            }
        }
        None
    }
}

/// Materialize `cv` as an i8 bool at `pos`; `reuse` finds an existing
/// dominating `icmp` first.
fn mkcmp(
    pos: &mut FuncCursor,
    cv: CmpVal,
    reuse: &mut Option<CmpReuse>,
    at: Inst,
) -> Option<Value> {
    let v = match cv {
        CmpVal::K(b) => pos.ins().iconst(types::I8, b as i64),
        CmpVal::V(v, neg) => {
            let b = bool_i8(pos, v);
            if neg { bool_not(pos, b) } else { b }
        }
        CmpVal::P(x, y, m) => {
            if m == 0 {
                return Some(pos.ins().iconst(types::I8, 0));
            }
            if m == OC_ALL {
                return Some(pos.ins().iconst(types::I8, 1));
            }
            let cc = mask_cc(m)?;
            let (x, y) = (pos.func.dfg.resolve_aliases(x), pos.func.dfg.resolve_aliases(y));
            let r = reuse.get_or_insert_with(|| CmpReuse::new(pos.func));
            match r.get(pos.func, cc, x, y, at) {
                Some(v) => v,
                None => pos.ins().icmp(cc, x, y),
            }
        }
    };
    Some(v)
}

/// Unwrap `bswap` under `icmp eq/ne`: `bswap(x) == K` -> `x == bswap(K)`,
/// `bswap(x) == bswap(y)` -> `x == y` (widths 16/32/64).
fn unwrap_bswap_eq(func: &Function, x: Value, y: Value) -> Option<(Value, Option<Value>, Option<i64>)> {
    let x = func.dfg.resolve_aliases(x);
    let y = func.dfg.resolve_aliases(y);
    let bits = func.dfg.value_type(x).bits();
    if !matches!(bits, 16 | 32 | 64) {
        return None;
    }
    let bswap_arg = |v: Value| -> Option<Value> {
        let d = func.dfg.value_def(v).inst()?;
        match func.dfg.insts[d] {
            InstructionData::Unary {
                opcode: Opcode::Bswap,
                arg,
            } => Some(func.dfg.resolve_aliases(arg)),
            _ => None,
        }
    };
    let swap = |k: i64| -> i64 {
        match bits {
            16 => (k as u16).swap_bytes() as i16 as i64,
            32 => (k as u32).swap_bytes() as i32 as i64,
            64 => (k as u64).swap_bytes() as i64,
            _ => unreachable!(),
        }
    };
    if let (Some(a), Some(b)) = (bswap_arg(x), bswap_arg(y)) {
        return Some((a, Some(b), None));
    }
    if let Some(a) = bswap_arg(x)
        && let Some(k) = iconst(func, y)
    {
        return Some((a, None, Some(swap(k))));
    }
    if let Some(b) = bswap_arg(y)
        && let Some(k) = iconst(func, x)
    {
        return Some((b, None, Some(swap(k))));
    }
    None
}

/// `icmp cc x, K` where `x` is a bool chain or a `select` of
/// evaluable arms — rewrite/alias to the collapsed form.
pub(crate) fn selord_icmp(
    pos: &mut FuncCursor,
    inst: Inst,
    cond: IntCC,
    args: [Value; 2],
    reuse: &mut Option<CmpReuse>,
) -> bool {
    let bswap_on = pliron_cfg::env_is("PLIRON_SELORD_BSWAP", "1");
    if bswap_on
        && matches!(cond, IntCC::Equal | IntCC::NotEqual)
        && let Some((a, b, sk)) = unwrap_bswap_eq(pos.func, args[0], args[1])
    {
        let r = reuse.get_or_insert_with(|| CmpReuse::new(pos.func));
        if let Some(k) = sk
            && let Some(existing) = r.get_eq_k(pos.func, cond, a, k, inst)
        {
            let old = pos.func.dfg.first_result(inst);
            pos.func.dfg.clear_results(inst);
            pos.remove_inst_and_step_back();
            pos.func.dfg.change_to_alias(old, existing);
            return true;
        }
        let rhs = match (b, sk) {
            (Some(b), _) => b,
            (None, Some(k)) => {
                let ty = pos.func.dfg.value_type(a);
                pos.ins().iconst(ty, k)
            }
            _ => unreachable!(),
        };
        if let Some(existing) = r.get(pos.func, cond, a, rhs, inst) {
            let old = pos.func.dfg.first_result(inst);
            pos.func.dfg.clear_results(inst);
            pos.remove_inst_and_step_back();
            pos.func.dfg.change_to_alias(old, existing);
        } else {
            pos.func.dfg.insts[inst] = InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args: [a, rhs],
            };
        }
        return true;
    }
    let (cond, x, k) = if let Some(k) = iconst(pos.func, args[1]) {
        (cond, args[0], k)
    } else if let Some(k) = iconst(pos.func, args[0]) {
        (cond.swap_args(), args[1], k)
    } else {
        return false;
    };
    let x = pos.func.dfg.resolve_aliases(x);
    let w = pos.func.dfg.value_type(x).bits();
    if w > 64 {
        return false; // `cc_eval` truncates past u64
    }
    // `icmp cc z, K` on a bool operand re-bases through z's pair —
    // `icmp eq (icmp2), 0` → `icmp !cc2` on the inner operands. The
    // `cc(0,K)`/`cc(1,K)` table is only valid when `z` is 0/1; the bare
    // truth tests `ne z, 0`/`eq z, 0` are just `m`/`!m` for any `z`.
    if let Some((a, b, m, src)) = bool_mask(pos.func, x, 4) {
        let zw = pos.func.dfg.value_type(x).bits();
        let ku = (k as u64) & if zw >= 64 { u64::MAX } else { (1u64 << zw) - 1 };
        let m2 = if ku == 0 && matches!(cond, IntCC::NotEqual) {
            Some(m) // `z != 0` is the truth mask itself
        } else if ku == 0 && matches!(cond, IntCC::Equal) {
            Some(!m & OC_ALL)
        } else if is01(pos.func, x, 4) {
            let t0 = cc_eval(cond, 0, ku, zw);
            let t1 = cc_eval(cond, 1, ku, zw);
            Some((if t0 { !m } else { 0 } | if t1 { m } else { 0 }) & OC_ALL)
        } else {
            None // not 0/1 — try the select push-down below instead
        };
        if let Some(m2) = m2 {
            if m2 == m && let Some(s) = src {
                // `cc z, K` is the un-modified predicate — alias to `src`.
                if pos.func.dfg.value_type(s) == types::I8 {
                    let res = pos.func.dfg.first_result(inst);
                    pos.func.dfg.clear_results(inst);
                    pos.remove_inst_and_step_back();
                    pos.func.dfg.change_to_alias(res, s);
                    return true;
                }
            }
            if let Some(cc2) = mask_cc(m2) {
                pos.func.dfg.insts[inst] = InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cc2,
                    args: [a, b],
                };
                return true;
            }
            if m2 == 0 || m2 == OC_ALL {
                let ty = pos.func.dfg.value_type(pos.func.dfg.first_result(inst));
                pos.func.replace(inst).iconst(ty, (m2 == OC_ALL) as i64);
                return true;
            }
        }
    }
    // `icmp cc (select c, a, b), K` — evaluate each arm under the
    // compare; the push-down only fires when both arms reduce.
    let Some(d) = pos.func.dfg.value_def(x).inst() else {
        return false;
    };
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: sa,
    } = pos.func.dfg.insts[d]
    else {
        return false;
    };
    let ea = eval_cmp(pos.func, sa[1], cond, k as u64, w, 0);
    let eb = eval_cmp(pos.func, sa[2], cond, k as u64, w, 0);
    let (Some(ea), Some(eb)) = (ea, eb) else {
        return false;
    };
    let Some(mut cv) = sel_cmp(pos.func, pos.func.dfg.resolve_aliases(sa[0]), ea, eb) else {
        return false;
    };
    if bswap_on
        && let CmpVal::P(x, y, m) = cv
        && let Some(cc2 @ (IntCC::Equal | IntCC::NotEqual)) = mask_cc(m)
        && let Some((a, b, sk)) = unwrap_bswap_eq(pos.func, x, y)
    {
        let r = reuse.get_or_insert_with(|| CmpReuse::new(pos.func));
        if let Some(k) = sk
            && let Some(existing) = r.get_eq_k(pos.func, cc2, a, k, inst)
        {
            let old = pos.func.dfg.first_result(inst);
            pos.func.dfg.clear_results(inst);
            pos.remove_inst_and_step_back();
            pos.func.dfg.change_to_alias(old, existing);
            return true;
        }
        let rhs = match (b, sk) {
            (Some(b), _) => b,
            (None, Some(k)) => {
                let ty = pos.func.dfg.value_type(a);
                pos.ins().iconst(ty, k)
            }
            _ => unreachable!(),
        };
        cv = CmpVal::P(a, rhs, if cc2 == IntCC::Equal { OC_EQ } else { !OC_EQ & OC_ALL });
    }
    let Some(res) = mkcmp(pos, cv, reuse, inst) else {
        return false;
    };
    let old = pos.func.dfg.first_result(inst);
    pos.func.dfg.clear_results(inst);
    pos.remove_inst_and_step_back();
    pos.func.dfg.change_to_alias(old, res);
    true
}

/// `band`/`bor`/`bxor` of two bools over the same operand pair → a
/// single `icmp` — `ne & !lt` = `ugt` and friends, the tail of every
/// `Ordering` decode after `selord_icmp` flattens the selects.
fn selord_bit(func: &mut Function, inst: Inst) -> bool {
    let InstructionData::Binary { opcode, args } = func.dfg.insts[inst] else {
        return false;
    };
    if !matches!(opcode, Opcode::Band | Opcode::Bor | Opcode::Bxor) {
        return false;
    }
    let res = func.dfg.first_result(inst);
    if func.dfg.value_type(res) != types::I8 {
        return false;
    }
    // `bool_mask` answers *nonzero-ness*, not value: `select eq,1,2`
    // has mask `ALL` but yields 2. The rewrite mints a 0/1 `icmp`, so
    // both operands must actually be 0/1-valued.
    if !is01(func, args[0], 4) || !is01(func, args[1], 4) {
        return false;
    }
    let Some((x, y, ma, _)) = bool_mask(func, args[0], 4) else {
        return false;
    };
    let Some((x2, y2, mb, _)) = bool_mask(func, args[1], 4) else {
        return false;
    };
    if func.dfg.resolve_aliases(x2) != x || func.dfg.resolve_aliases(y2) != y {
        return false;
    }
    let m = match opcode {
        Opcode::Band => ma & mb,
        Opcode::Bor => ma | mb,
        _ => ma ^ mb,
    };
    let Some(cc) = mask_cc(m) else {
        return false;
    };
    func.dfg.insts[inst] = InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: cc,
        args: [x, y],
    };
    true
}

/// `select c, KA, KB` value forms: `select c, 0, 1` ≡ `!c`,
/// `select c, 1, 0` ≡ `c`, `select c, k, k` ≡ `k` — and the
/// pair-masked `select c, 0, b`/`select c, b, 0` (`b & !c` / `b & c`)
/// merging to one `icmp` when `b`/`c` share operands. i8 results only —
/// wider selects keep their (wider) arms.
fn selord_sel(pos: &mut FuncCursor, inst: Inst) -> bool {
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args,
    } = pos.func.dfg.insts[inst]
    else {
        return false;
    };
    let res = pos.func.dfg.first_result(inst);
    if pos.func.dfg.value_type(res) != types::I8 {
        return false;
    }
    let c = pos.func.dfg.resolve_aliases(args[0]);
    let (a, b) = (
        pos.func.dfg.resolve_aliases(args[1]),
        pos.func.dfg.resolve_aliases(args[2]),
    );
    // Const arms.
    if let (Some(ka), Some(kb)) = (iconst(pos.func, a), iconst(pos.func, b)) {
        let canon = match (ka, kb) {
            (x, y) if x == y => return alias_to(pos, inst, res, a),
            (1, 0) => Some((c, false)),
            (0, 1) => Some((c, true)),
            _ => None,
        };
        let Some((c, neg)) = canon else {
            return false;
        };
        // `select c, 1, 0` ≡ truthy(c): alias a canonical bool c, else
        // `icmp ne/eq c, 0`. `c` can be wider than the i8 result
        // (`band.i64 x, 1` proves 0/1 through `is01`) — the alias is only
        // same-type, and the compare's zero rides `c`'s width.
        let ct = pos.func.dfg.value_type(c);
        if !ct.is_int() || ct.is_vector() {
            return false;
        }
        if !neg {
            if ct == types::I8 && is01(pos.func, c, 4) {
                return alias_to(pos, inst, res, c);
            }
            let z = kcon(pos, ct, ct.bits(), 0);
            pos.func.dfg.insts[inst] = InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: IntCC::NotEqual,
                args: [c, z],
            };
            return true;
        }
        if let Some((x, y, mc, _)) = bool_mask(pos.func, c, 4)
            && let Some(cc) = mask_cc(!mc & OC_ALL)
        {
            pos.func.dfg.insts[inst] = InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: cc,
                args: [x, y],
            };
            return true;
        }
        let z = kcon(pos, ct, ct.bits(), 0);
        pos.func.dfg.insts[inst] = InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: IntCC::Equal,
            args: [c, z],
        };
        return true;
    }
    // `select c, 0, b` / `select c, b, 0` where `b` is pair-masked —
    // mask combine needs `c` on the same pair.
    for (a0, b0, negate_c) in [(a, b, true), (b, a, false)] {
        if iconst(pos.func, a0) != Some(0) {
            continue;
        }
        // The select yields `b0`'s *value*, not just its truth: `b0`
        // must be 0/1-valued for the `icmp` rewrite to preserve it.
        if !is01(pos.func, b0, 4) {
            return false;
        }
        let Some((x, y, mc, _)) = bool_mask(pos.func, c, 4) else {
            return false;
        };
        let Some((x2, y2, mb, _)) = bool_mask(pos.func, b0, 4) else {
            return false;
        };
        if pos.func.dfg.resolve_aliases(x2) != x || pos.func.dfg.resolve_aliases(y2) != y {
            return false;
        }
        let m = if negate_c { mb & !mc & OC_ALL } else { mb & mc };
        let Some(cc) = mask_cc(m) else {
            return false;
        };
        pos.func.dfg.insts[inst] = InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc,
            args: [x, y],
        };
        return true;
    }
    false
}

fn alias_to(pos: &mut FuncCursor, inst: Inst, res: Value, v: Value) -> bool {
    pos.func.dfg.clear_results(inst);
    pos.remove_inst_and_step_back();
    pos.func.dfg.change_to_alias(res, v);
    true
}

/// `PLIRON_CARRYCHAIN` (opt-in): the add-with-carry idiom
///
///   sum = iadd.i64 a, b
///   cf  = icmp ult sum, a            (or `sum, b`; `ugt a, sum` too)
///   c   = select.i64 cf, 1, 0        (or `uextend.i64 cf`)
///   out = iadd.i64 h, c
///
/// is one 128-bit pair add `(h + carry) : (a + b)` — `isplit (iadd.i128
/// (iconcat a, h), (uextend b))`. The pair add lowers to `adds lo, a, b;
/// adc hi, h, xzr` on aarch64 and `add lo, a, b; adc hi, 0` on x64: the
/// sum's own add produces the carry in flags and the chain's tail rides
/// it — no separate `cmp`, no materialized 0/1. On aarch64 the
/// `PLIRON_CARRYCINC` isel fold plus vcode `flag_twin` already reach an
/// equivalent `adds; csinc` from the i64 spelling, so the rewrite is a
/// wash there (measured: csinc↔adc swap, blind-sig montgomery); x64 has
/// no fold for the `select` form (`iadd_uext_ucmp` only matches
/// `uextend(icmp)`), so this is the route to `add;adc` there — vs
/// `add;cmp;cmov;add` for the select. num-bigint-dig `add_mul_vvw`'s
/// `c = c_ + z1` pays the pair for every montgomery inner-loop element
/// (blind-sig). Native only: i128 on wasm legalizes to more i64 ops
/// than the select it replaces. i64 limbs only: an i32 `iconcat`
/// materializes a shift+or instead of riding a register pair. `cf` and
/// `c` must be single-use — with another reader the flag still
/// materializes and the split is a wash. The sum's other uses all move
/// to the pair's `lo` half, which is exactly its value.
pub fn carrychain(func: &mut Function) -> usize {
    // (out-iadd, carry-materialization, flag-icmp, sum-iadd, hi, a, b)
    let mut cands: Vec<(Inst, Inst, Inst, Inst, Value, Value, Value)> = Vec::new();
    let mut uses: Option<FxHashMap<Value, usize>> = None;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            if func.dfg.value_type(func.dfg.first_result(i)) != types::I64 {
                continue;
            }
            for k in 0..2 {
                let c = func.dfg.resolve_aliases(args[k]);
                let h = func.dfg.resolve_aliases(args[k ^ 1]);
                let Some(sc) = func.dfg.value_def(c).inst() else {
                    continue;
                };
                let cf = match func.dfg.insts[sc] {
                    InstructionData::Ternary {
                        opcode: Opcode::Select,
                        args: [f, t, e],
                    } => {
                        if iconst(func, t) != Some(1) || iconst(func, e) != Some(0) {
                            continue;
                        }
                        f
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Uextend,
                        arg: f,
                    } => f,
                    _ => continue,
                };
                let cf = func.dfg.resolve_aliases(cf);
                let Some(fc) = func.dfg.value_def(cf).inst() else {
                    continue;
                };
                let (sv, u) = match func.dfg.insts[fc] {
                    InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond: IntCC::UnsignedLessThan,
                        args: [s, u],
                    } => (s, u),
                    // `a >u sum` is `sum <u a` — the same carry.
                    InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond: IntCC::UnsignedGreaterThan,
                        args: [u, s],
                    } => (s, u),
                    _ => continue,
                };
                let s = func.dfg.resolve_aliases(sv);
                let u = func.dfg.resolve_aliases(u);
                let Some(sd) = func.dfg.value_def(s).inst() else {
                    continue;
                };
                let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [a, b],
                } = func.dfg.insts[sd]
                else {
                    continue;
                };
                if func.dfg.value_type(s) != types::I64 {
                    continue;
                }
                let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
                if (u != a && u != b) || h == s {
                    continue;
                }
                // The carry chain is single-use: the icmp feeds only
                // the 0/1 materialization and that feeds only this
                // iadd. The sum's uses are unconstrained — they all
                // move to the pair's `lo` half.
                let u_map = uses.get_or_insert_with(|| use_counts(func));
                if u_map.get(&cf).copied() != Some(1) || u_map.get(&c).copied() != Some(1) {
                    continue;
                }
                cands.push((i, sc, fc, sd, h, a, b));
                break;
            }
        }
    }
    let mut n = 0;
    let mut dom: Option<DominatorTree> = None;
    let mut dead: FxHashSet<Inst> = FxHashSet::default();
    for (i, sc, fc, sd, h, a, b) in cands {
        if dead.contains(&i) || dead.contains(&sc) || dead.contains(&fc) || dead.contains(&sd) {
            continue;
        }
        // The pair add emits at `sd`'s site (so `lo` inherits the
        // sum's dominance); `h` must reach that site too.
        let d = dom.get_or_insert_with(|| {
            let cfg = ControlFlowGraph::with_function(func);
            DominatorTree::with_function(func, &cfg)
        });
        let h_ok = match func.dfg.value_def(h) {
            ValueDef::Result(hd, _) => hd != sd && d.try_dominates(hd, sd, &func.layout),
            ValueDef::Param(hb, _) => func
                .layout
                .inst_block(sd)
                .is_some_and(|sb| d.block_dominates(hb, sb)),
            _ => false,
        };
        if !h_ok {
            continue;
        }
        let (a, b, h) = (
            func.dfg.resolve_aliases(a),
            func.dfg.resolve_aliases(b),
            func.dfg.resolve_aliases(h),
        );
        let s = func.dfg.first_result(sd);
        let i_res = func.dfg.first_result(i);
        let (lo2, hi2) = {
            let mut pos = FuncCursor::new(func).at_inst(sd);
            let pair = pos.ins().iconcat(a, h);
            let ub = pos.ins().uextend(types::I128, b);
            let res = pos.ins().iadd(pair, ub);
            pos.ins().isplit(res)
        };
        // Detach the results before aliasing (`change_to_alias`
        // requires unattached values); every use of the sum goes to the
        // pair's `lo`, every use of the chain's tail to `hi`.
        for d in [i, sc, fc, sd] {
            func.dfg.clear_results(d);
            func.layout.remove_inst(d);
            dead.insert(d);
        }
        func.dfg.change_to_alias(s, lo2);
        func.dfg.change_to_alias(i_res, hi2);
        n += 1;
    }
    n
}

/// The last-sweep cleanups `iconst128` runs after the pipeline's final
/// mutating step — the wasm emitter walks every inst into a real op
/// with no DCE behind it, so pure leftovers cost real code:
///
/// - dead pure insts (`remove_dead_insts`): rangefold's bypassed
///   compares, dem64's stale i64 wrappers, paramsink's sunk spares.
/// - identity aliases: `x+0`, `x-0`, `x|0`, `x^0`, `x&-1`, `x*1`,
///   `x<<0`, `x>>0`, and `uextend (ireduce v)` when `v` fits — all
///   minted post-`lcse4` by dem64/coldret/selargs emission.
/// - covered `band` masks: `x & m` where `x`'s set bits all live in `m`
///   (`uextend.i32 x8 & 255` — unicode lookup results).
/// - `icmpk`/`addnorm` on the survivors, for chains the earlier sweeps
///   predated.
fn post_sweep(func: &mut Function, x64: bool) -> usize {
    let mut n = crate::jumpthread::remove_dead_insts(func, true);
    let mut hits = Vec::new();
    let ovfk_on = crate::pass_enabled("PLIRON_OVFK");
    let mut ovf: Vec<(Inst, Value, u64)> = Vec::new();
    // `band.iN (uextend.iN x_M), K` → `uextend.iN (band.iM x, K & maskM)`:
    // the `uextend` emits a `& mask` on wasm, and `band.iM` results are
    // already `normed` there — same mask work for free.
    let mut bue: Vec<(Inst, Value, i64, Type)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            // `umul_overflow x, K` → `imul x, K` + `icmp ugt x, MAX/K`:
            // the emitter expands `umulhi` for the flag (a widened
            // multiply + shift on wasm); the dividend-side compare is
            // two ops. `K == 0` → flag false, product 0.
            if ovfk_on
                && let InstructionData::Binary {
                    opcode: Opcode::UmulOverflow,
                    args,
                } = func.dfg.insts[i]
            {
                let rs = func.dfg.inst_results(i);
                let ty = rs
                    .first()
                    .map(|&r| func.dfg.value_type(r))
                    .unwrap_or(types::INVALID);
                if rs.len() == 2 && ty.is_int() && !ty.is_vector() && ty.bits() <= 64 {
                    let (ka, kb) = (iconst(func, args[0]), iconst(func, args[1]));
                    let um = umax_ty(ty);
                    let pick = |k: Option<i64>, x: Value| k.map(|k| (x, (k as u64) & um));
                    if let Some((x, k)) = pick(kb, args[0]).or_else(|| pick(ka, args[1])) {
                        ovf.push((i, x, k));
                    }
                }
                continue;
            }
            let rs = func.dfg.inst_results(i);
            if rs.len() != 1 {
                continue;
            }
            let alias = match func.dfg.insts[i] {
                InstructionData::Binary { opcode, args } => {
                    let ty = func.dfg.value_type(rs[0]);
                    let (ka, kb) = (iconst(func, args[0]), iconst(func, args[1]));
                    match opcode {
                        Opcode::Iadd | Opcode::Bor | Opcode::Bxor => {
                            if ka == Some(0) {
                                Some(args[1])
                            } else {
                                (kb == Some(0)).then_some(args[0])
                            }
                        }
                        Opcode::Isub => (kb == Some(0)).then_some(args[0]),
                        Opcode::Imul => {
                            if ka == Some(1) {
                                Some(args[1])
                            } else {
                                (kb == Some(1)).then_some(args[0])
                            }
                        }
                        Opcode::Band => {
                            if ty.is_int()
                                && !ty.is_vector()
                                && (allones(func, args[0], ty)
                                    || allones(func, args[1], ty))
                            {
                                if allones(func, args[0], ty) {
                                    Some(args[1])
                                } else {
                                    Some(args[0])
                                }
                            } else {
                                // `x & m` is `x` when `x`'s possibly-set
                                // bits all live inside `m`.
                                let om = kb.map(|m| (args[0], m)).or_else(|| {
                                    ka.map(|m| (args[1], m))
                                });
                                match om {
                                    Some((other, m)) => (cover(func, other, 6) & !(m as u64)
                                        == 0)
                                    .then_some(other),
                                    None => None,
                                }
                            }
                            // `band (uextend x), K`: the uextend's
                            // high-half zeros are masked anyway — do
                            // the band at the source width and widen
                            // after (`&255 &1` on call results).
                            .or_else(|| {
                                if !ty.is_int() || ty.is_vector() {
                                    return None;
                                }
                                for (a, k) in [(args[0], kb), (args[1], ka)] {
                                    let (a, Some(k)) = (a, k) else { continue };
                                    let a = func.dfg.resolve_aliases(a);
                                    let Some(d) = func.dfg.value_def(a).inst() else {
                                        continue;
                                    };
                                    let InstructionData::Unary {
                                        opcode: Opcode::Uextend,
                                        arg: x,
                                    } = func.dfg.insts[d]
                                    else {
                                        continue;
                                    };
                                    let st = func.dfg.value_type(x);
                                    if st.is_int() && !st.is_vector() && st.bits() < ty.bits()
                                    {
                                        bue.push((i, func.dfg.resolve_aliases(x), k, st));
                                        return None;
                                    }
                                }
                                None
                            })
                        }
                        Opcode::Ishl | Opcode::Ushr | Opcode::Sshr => {
                            (kb == Some(0)).then_some(args[0])
                        }
                        _ => None,
                    }
                }
                // `uextend (ireduce v)` == `v` when `v` fits the reduced
                // width — late widen/dem64 pairs past `lcse`'s extred.
                InstructionData::Unary {
                    opcode: Opcode::Uextend,
                    arg,
                } => (|| {
                    let a = func.dfg.resolve_aliases(arg);
                    let d = func.dfg.value_def(a).inst()?;
                    let InstructionData::Unary {
                        opcode: Opcode::Ireduce,
                        arg: x,
                    } = func.dfg.insts[d]
                    else {
                        return None;
                    };
                    let x = func.dfg.resolve_aliases(x);
                    let rt = func.dfg.value_type(rs[0]);
                    let w = func.dfg.value_type(func.dfg.first_result(d)).bits();
                    (func.dfg.value_type(x) == rt && w < 64 && (vmax(func, x) >> w) == 0)
                        .then_some(x)
                })(),
                _ => None,
            };
            if let Some(a) = alias {
                hits.push((i, rs[0], func.dfg.resolve_aliases(a)));
            }
        }
    }
    n += hits.len();
    for (i, r, a) in hits {
        func.dfg.clear_results(i);
        func.layout.remove_inst(i);
        func.dfg.change_to_alias(r, a);
    }
    if !ovf.is_empty() || !bue.is_empty() {
        let mut pos = FuncCursor::new(func);
        for (i, x, k) in ovf {
            pos.goto_inst(i);
            let rs = pos.func.dfg.inst_results(i).to_vec();
            let args = match pos.func.dfg.insts[i] {
                InstructionData::Binary { args, .. } => args,
                _ => continue,
            };
            let ty = pos.func.dfg.value_type(rs[0]);
            let um = umax_ty(ty);
            let (prod, flag) = match k {
                0 => (pos.ins().iconst(ty, 0), pos.ins().iconst(types::I8, 0)),
                1 => (x, pos.ins().iconst(types::I8, 0)),
                _ => {
                    let p = pos.ins().imul(args[0], args[1]);
                    // `x * K` overflows `um` iff `x > um / K`.
                    let c = pos.ins().iconst(ty, (um / k) as i64);
                    let f = pos.ins().icmp(IntCC::UnsignedGreaterThan, x, c);
                    (p, f)
                }
            };
            pos.func.dfg.clear_results(i);
            pos.func.dfg.change_to_alias(rs[0], prod);
            pos.func.dfg.change_to_alias(rs[1], flag);
            pos.func.layout.remove_inst(i);
            n += 1;
        }
        for (i, x, k, st) in bue {
            pos.goto_inst(i);
            let rs = pos.func.dfg.inst_results(i).to_vec();
            let ty = pos.func.dfg.value_type(rs[0]);
            let km = pos.ins().iconst(st, k & umax_ty(st) as i64);
            let nb = pos.ins().band(x, km);
            let ne = pos.ins().uextend(ty, nb);
            pos.func.dfg.clear_results(i);
            pos.func.dfg.change_to_alias(rs[0], ne);
            pos.func.layout.remove_inst(i);
            n += 1;
        }
    }
    if crate::env_is("PLIRON_MUL_SHL_FOLD", "1") {
        n += mul_shl_fold(func);
    }
    if crate::env_is("PLIRON_RED_ADD_CSE", "1") {
        n += red_add_cse(func);
    }
    if x64 && crate::pass_enabled("PLIRON_FPEEL64_IMULEA") {
        n += mulea_sweep(func);
    }
    if crate::pass_enabled("PLIRON_BITMERGE") {
        n += bitmerge(func);
    }
    if crate::pass_enabled("PLIRON_BANDK") {
        n += bandk(func);
    }
    let icmpk_on = crate::pass_enabled("PLIRON_ICMPK");
    let icmpred_on = crate::pass_enabled("PLIRON_ICMPRED");
    let addnorm_on = crate::pass_enabled("PLIRON_ADDNORM");
    let selord_on = crate::pass_enabled("PLIRON_SELORD");
    let selnot_on = crate::pass_enabled("PLIRON_SELNOT");
    let brifnot_on = crate::pass_enabled("PLIRON_BRIFNOT");
    if !(icmpk_on || icmpred_on || addnorm_on || selord_on || selnot_on || brifnot_on) {
        return n;
    }
    let mut reuse = None;
    let shared_isub: Option<FxHashSet<Value>> =
        (icmpk_on && pliron_cfg::env_is("PLIRON_ICMPK_KEEP_SHARED", "1")).then(|| {
            let mut cnt: FxHashMap<Value, u32> = FxHashMap::default();
            for b in func.layout.blocks() {
                for i in func.layout.block_insts(b) {
                    for &v in func.dfg.inst_args(i) {
                        let v = func.dfg.resolve_aliases(v);
                        *cnt.entry(v).or_default() += 1;
                    }
                    for bc in func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    {
                        for a in bc.args(&func.dfg.value_lists) {
                            if let BlockArg::Value(v) = a {
                                let v = func.dfg.resolve_aliases(v);
                                *cnt.entry(v).or_default() += 1;
                            }
                        }
                    }
                }
            }
            cnt.into_iter()
                .filter_map(|(v, c)| {
                    (c >= 2
                        && func
                            .dfg
                            .value_def(v)
                            .inst()
                            .is_some_and(|d| func.dfg.insts[d].opcode() == Opcode::Isub))
                    .then_some(v)
                })
                .collect()
        });
    // The decrement boundary idiom often sits on a loop-carried clamp
    // (miniz_oxide's `match_len`): a definition-local nonzero proof cannot
    // see through the loop param, but the range edge facts can use the
    // incoming clamp and guard edges. Build them only when the syntactic
    // shape exists at all.
    let want_ranges = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .any(|i| icmpoff_candidate(func, i));
    let mut range_ctx = want_ranges.then(|| {
        let cfg = ControlFlowGraph::with_function(func);
        let dt = DominatorTree::with_function(func, &cfg);
        let rs = crate::ranges::Ranges::new(func, &cfg);
        (cfg, dt, rs)
    });
    let mut prev_n = n;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            if n != prev_n {
                if let Some((_, _, rs)) = range_ctx.as_mut() {
                    rs.invalidate_fact_vars();
                }
                prev_n = n;
            }
            match pos.func.dfg.insts[inst] {
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } => {
                    if selord_on && selord_icmp(&mut pos, inst, cond, args, &mut reuse) {
                        n += 1;
                        continue;
                    }
                    if icmpred_on && icmpred(&mut pos, inst, cond, args) {
                        n += 1;
                        continue;
                    }
                    if icmpk_on
                        && icmpoff(
                            &mut pos,
                            inst,
                            cond,
                            args,
                            range_ctx.as_mut().map(|(cfg, dt, rs)| (&*cfg, &*dt, rs)),
                        )
                    {
                        n += 1;
                        continue;
                    }
                    if !icmpk_on || !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
                        continue;
                    }
                    let (cc, x, k) = if let Some(c) = iconst(pos.func, args[0]) {
                        (cond.swap_args(), args[1], Some(c))
                    } else {
                        (cond, args[0], iconst(pos.func, args[1]))
                    };
                    if let Some(k) = k
                        && icmpk(&mut pos, inst, cc, x, k, shared_isub.as_ref())
                    {
                        n += 1;
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Iadd | Opcode::Isub,
                    ..
                } if addnorm_on => {
                    n += usize::from(addnorm(&mut pos, inst));
                }
                // `band`/`bor`/`bxor` of two bools on one compare pair
                // → one `icmp` (`ne & !lt` = `ugt` — Ordering decode
                // tails).
                InstructionData::Binary {
                    opcode: Opcode::Band | Opcode::Bor | Opcode::Bxor,
                    ..
                } if selord_on => {
                    n += usize::from(selord_bit(pos.func, inst));
                }
                // `select c, 0, 1` ≡ `!c`, `select c, b, 0` ≡ `b & c`
                // — canonical bools collapse to an `icmp` on the pair.
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    ..
                } => {
                    if selnot_on && sel_not(pos.func, inst) {
                        n += 1;
                        continue;
                    }
                    if selord_on && selord_sel(&mut pos, inst) {
                        n += 1;
                    }
                }
                // `brif (select c, 0, 1)` ≡ `brif c` with the targets
                // swapped (`select c,0,1` is `!c`); `select c,1,0` is
                // `c` — the `is-some` tests the iter machinery emits.
                InstructionData::Brif { arg, .. } => {
                    let s = pos.func.dfg.resolve_aliases(arg);
                    let mut done = false;
                    if let Some(d) = pos.func.dfg.value_def(s).inst()
                        && let InstructionData::Ternary {
                            opcode: Opcode::Select,
                            args: sa,
                        } = pos.func.dfg.insts[d]
                        && let Some(swap) = match (
                            iconst(pos.func, sa[1]),
                            iconst(pos.func, sa[2]),
                        ) {
                            (Some(0), Some(1)) => Some(true),
                            (Some(1), Some(0)) => Some(false),
                            _ => None,
                        }
                        && let InstructionData::Brif {
                            arg, blocks, ..
                        } = &mut pos.func.dfg.insts[inst]
                    {
                        *arg = sa[0];
                        if swap {
                            blocks.swap(0, 1);
                        }
                        n += 1;
                        done = true;
                    }
                    // Deeper peel: `brif (ireduce (band (select ..),1))`
                    // chains — the `Option`-niche tests sroa/paramsink
                    // leave after the early `brif_fold` ran.
                    if !done && brifnot_on && brif_not(pos.func, inst) {
                        n += 1;
                    }
                }
                _ => {}
            }
        }
    }
    // The folds above strand fresh dead values (`icmpk`'s collapsed
    // spines, `brif`-dropped selects, `bitmerge`'s inner links) — one
    // more reap, params first so arg-held values can die too.
    if crate::pass_enabled("PLIRON_POSTSWEEP") {
        let cfg = ControlFlowGraph::with_function(func);
        crate::jumpthread::remove_dead_params(func, &cfg);
        n += crate::jumpthread::remove_dead_insts(func, true);
    }
    if crate::pass_enabled("PLIRON_LIH") {
        n += hoist_invariants(func);
    }
    n
}

/// `icmpk`/`addnorm` collapse a compare's operand spine where the compare
/// sits — inside loops that re-materializes `base + len - 1` invariants
/// every iteration (`parse`'s residual checked loop, `chars`' end test),
/// and the wasm emitter has no LICM behind this sweep to lift them back.
/// Pull speculatable single-result insts whose operands are all defined
/// outside the loop to the entry edge — `licm`'s move, scoped to pure ops
/// so no aliasing/clobber audit is needed (`PLIRON_LIH=0` off).
fn hoist_invariants(func: &mut Function) -> usize {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(func, &cfg, &dt);
    // Innermost first: an inst hoisted out of an inner loop lands in the
    // parent body and can hoist again on the same pass.
    let mut loops: Vec<Loop> = la.loops().collect();
    loops.sort_by_key(|&lp| {
        std::cmp::Reverse(
            func.layout
                .blocks()
                .filter(|&b| la.is_in_loop(b, lp))
                .map(|b| la.loop_level(b).level())
                .max()
                .unwrap_or(0),
        )
    });
    let mut n = 0;
    for lp in loops {
        let h = la.loop_header(lp);
        // Exactly one branch destination in from outside (same entry scan
        // as `licm`'s: multi-entry headers get no safe anchor).
        let mut entry: Option<Inst> = None;
        let mut ok = true;
        for p in cfg.pred_iter(h) {
            if la.is_in_loop(p.block, lp) {
                continue;
            }
            for bc in func.dfg.insts[p.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc.block(&func.dfg.value_lists) != h {
                    continue;
                }
                if entry.is_some() {
                    ok = false;
                    break;
                }
                entry = Some(p.inst);
            }
            if !ok {
                break;
            }
        }
        let Some(pinst) = entry.filter(|_| ok) else {
            continue;
        };
        let pb = func.layout.inst_block(pinst).unwrap();
        let body: FxHashSet<Block> = func
            .layout
            .blocks()
            .filter(|&b| la.is_in_loop(b, lp))
            .collect();
        // The entry block must dominate the header and the header the
        // body — otherwise `pinst`'s position can't dominate every use.
        if !dt.try_dominates(pb, h, &func.layout)
            || !body
                .iter()
                .all(|&b| dt.try_dominates(h, b, &func.layout))
        {
            continue;
        }
        // `v` is loop-invariant when defined outside the body and
        // dominating `pinst` — it stays valid at `pinst`'s position.
        let inv = |func: &Function, v: Value| {
            let v = func.dfg.resolve_aliases(v);
            match func.dfg.value_def(v) {
                ValueDef::Result(d, _) => {
                    func.layout
                        .inst_block(d)
                        .is_some_and(|db| !body.contains(&db))
                        && dt.try_dominates(d, pinst, &func.layout)
                }
                ValueDef::Param(b2, _) => {
                    !body.contains(&b2) && dt.try_dominates(b2, pinst, &func.layout)
                }
                _ => false,
            }
        };
        // Two rounds: results of moved insts become outside-the-loop
        // operands themselves, exposing chains.
        for _ in 0..2 {
            let mut moved = 0;
            for &b in &body.iter().copied().collect::<Vec<_>>() {
                for i in func.layout.block_insts(b).collect::<Vec<_>>() {
                    if !crate::licm::speculatable(func, i)
                        && !matches!(func.dfg.insts[i].opcode(), Opcode::Iconst)
                    {
                        continue;
                    }
                    if func.dfg.inst_results(i).len() != 1
                        || !func.dfg.inst_args(i).iter().all(|&a| inv(func, a))
                    {
                        continue;
                    }
                    // Inserting before `pinst` runs the inst on `pb`'s
                    // non-loop edges too — speculatable, so just a little
                    // extra work, never wrong.
                    func.layout.remove_inst(i);
                    func.layout.insert_inst(i, pinst);
                    n += 1;
                    moved += 1;
                }
            }
            if moved == 0 {
                break;
            }
        }
    }
    n
}

/// `iconst.i128` is legal CLIF but no target lowers it (the aarch64 ISLE
/// `imm` helper has no I128 rule, so it panics in isel). Any pass that
/// materializes a scalar constant through `iconst(ty, …)` can mint one —
/// sweep the whole function last rather than audit every emitter. The
/// Imm64 sign-extends, so the high half is `k >> 63`.
///
/// Runs last in the pipeline, so it also drives `post_sweep`
/// (`PLIRON_POSTSWEEP=0` off): the dead-inst/identity/covered-mask
/// residue late passes leave for the emitter.
fn iconst128_sweep(func: &mut Function) -> usize {
    let mut n = 0;
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        while let Some(inst) = pos.next_inst() {
            let InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } = pos.func.dfg.insts[inst]
            else {
                continue;
            };
            if pos.func.dfg.value_type(pos.func.dfg.first_result(inst)) != types::I128 {
                continue;
            }
            let k = imm.bits();
            let lo = pos.ins().iconst(types::I64, k);
            let hi = pos.ins().iconst(types::I64, k >> 63);
            pos.func.replace(inst).iconcat(lo, hi);
            n += 1;
        }
    }
    n
}

pub fn iconst128(func: &mut Function, reap: bool, x64: bool, i128: bool) -> usize {
    let mut n = if i128 { iconst128_sweep(func) } else { 0 };
    // `post_sweep` is three whole-function walks; with no mutation
    // since entry they can only re-scan already-clean IR. `reap` is the
    // pipeline's "edits since last reap" bit; our own i128 rewrites
    // count too.
    if crate::pass_enabled("PLIRON_POSTSWEEP") && (reap || n > 0) {
        let m = post_sweep(func, x64);
        n += m;
        // `post_sweep`'s folds materialize constants of widened types
        // (`icmpred`, `bandk`) — the i128 sweep must stay literally
        // last, or a fresh `iconst.i128` escapes to isel. The widened
        // types come from existing operands, so `i128 == false` proves
        // none was minted.
        if m > 0 && i128 {
            n += iconst128_sweep(func);
        }
    }
    n
}

/// Loads within the dereferenceable bytes of a frozen param (rustc `noalias
/// readonly` `&T`: immutable and live for the whole call) become `readonly
/// can_move`, which Cranelift's egraph treats as pure: it merges repeats and
/// hoists them out of loops, as LLVM's LICM/GVN do with the same facts.
pub fn frozen_loads(func: &mut Function, frozen: &rustc_hash::FxHashMap<Value, u64>) -> usize {
    let fpeel = crate::env_is("PLIRON_FPEEL", "1");
    let mut n = 0;
    let mut hoist = Vec::new();
    let insts: Vec<Inst> = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .collect();
    for i in insts {
        let InstructionData::Load {
            opcode,
            arg,
            flags,
            offset,
        } = func.dfg.insts[i]
        else {
            continue;
        };
        let bytes = match opcode {
            Opcode::Load => func.dfg.value_type(func.dfg.first_result(i)).bytes(),
            Opcode::Uload8 | Opcode::Sload8 => 1,
            Opcode::Uload16 | Opcode::Sload16 => 2,
            Opcode::Uload32 | Opcode::Sload32 => 4,
            _ => continue,
        };
        let a = func.dfg.resolve_aliases(arg);
        // Peel nested `iadd` chains to the frozen base (`PLIRON_FPEEL=0` off):
        // `x.data.heap.cap` (smallvec's `capacity()`, montgomery's
        // per-iteration min decode) lowers as `iadd(iadd(x, 8), 8)` and a
        // single-level peel missed it.
        let mut base = a;
        let mut k: i64 = 0;
        if fpeel {
            for _ in 0..8 {
                if frozen.contains_key(&base) {
                    break;
                }
                match bin_k(func, base, Opcode::Iadd) {
                    Some((b, c)) => {
                        base = b;
                        k = k.wrapping_add(c);
                    }
                    None => break,
                }
            }
        } else if !frozen.contains_key(&base) {
            match bin_k(func, base, Opcode::Iadd) {
                Some((b, c)) => {
                    base = b;
                    k = c;
                }
                None => {}
            }
        }
        let Some(&size) = frozen.get(&base) else {
            continue;
        };
        let lo = k + i64::from(offset);
        if lo < 0 || lo as u64 + u64::from(bytes) > size {
            continue;
        }
        let d = func.dfg.mem_flags[flags];
        if !d.notrap() || (d.readonly() && d.can_move()) {
            continue;
        }
        let nf = func
            .dfg
            .mem_flags
            .insert_unchecked(d.with_readonly(true).with_can_move(true));
        if let InstructionData::Load { flags, .. } = &mut func.dfg.insts[i] {
            *flags = nf;
        }
        n += 1;
        if let Ok(off) = i32::try_from(lo) {
            // Without `can_move` the egraph keeps the load where we put it
            // instead of sinking it back to its (in-loop) uses.
            let hf = func.dfg.mem_flags.insert_unchecked(d.with_readonly(true));
            hoist.push((i, opcode, base, off, hf));
        }
    }
    // Opt-in: on hm.rs it pins the key's fields in callee-saved registers
    // across the probe loop and costs +7% instructions.
    if !hoist.is_empty() && crate::env_is("PLIRON_FROZEN_HOIST", "1") {
        hoist_frozen(func, hoist);
    }
    n
}

/// Frozen memory is dereferenceable and immutable for the whole call, so a
/// load of it inside a loop can be done once in the entry block. Cranelift's
/// own LICM skips these when they are `uload8/16` (not "pure" for its egraph).
fn hoist_frozen(
    func: &mut Function,
    hoist: Vec<(Inst, Opcode, Value, i32, cranelift_codegen::ir::MemFlags)>,
) {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use cranelift_codegen::loop_analysis::LoopAnalysis;
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(func, &cfg, &dt);
    let mut done: rustc_hash::FxHashMap<(Opcode, cranelift_codegen::ir::Type, Value, i32), Value> =
        Default::default();
    for (i, opcode, base, off, flags) in hoist {
        let Some(b) = func.layout.inst_block(i) else {
            continue;
        };
        if la.innermost_loop(b).is_none() || !dt.is_reachable(b) {
            continue;
        }
        let r = func.dfg.first_result(i);
        let ty = func.dfg.value_type(r);
        let nv = *done.entry((opcode, ty, base, off)).or_insert_with(|| {
            let mut pos = FuncCursor::new(func).at_first_insertion_point(entry);
            let (ni, dfg) = pos.ins().Load(opcode, ty, flags, off.into(), base);
            dfg.first_result(ni)
        });
        func.layout.remove_inst(i);
        func.dfg.clear_results(i);
        func.dfg.change_to_alias(r, nv);
    }
}

/// Shared value-numbering key for `lcse`/`dgvn`: duplicate pure insts
/// collapse to the earliest value computing them, so redundant chains —
/// the vectorizer's separate c-load/c-store address streams, rustc's
/// repeated index math — become one block arg where `sameargs` can merge
/// the params. Keyed on (opcode, result type, resolved args, imm/cond).
#[derive(Clone, PartialEq, Eq, Hash)]
enum CseKey {
    U(Opcode, Type, Value),
    UI(Opcode, Type, i64),
    F32(Type, u32),
    F64(Type, u64),
    B(Opcode, Type, Value, Value),
    B8(Opcode, Type, Value, u8),
    IC(IntCC, Type, Value, Value),
    FC(FloatCC, Type, Value, Value),
    T(Opcode, Type, Value, Value, Value),
    G(cranelift_codegen::ir::GlobalValue),
}

// Commutative integer ops get sorted args; fadd/fmul are bitwise
// commutative too (same NaN semantics both ways).
fn cse_comm(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Iadd
            | Opcode::Imul
            | Opcode::Band
            | Opcode::Bor
            | Opcode::Bxor
            | Opcode::Umin
            | Opcode::Umax
            | Opcode::Smin
            | Opcode::Smax
            | Opcode::Fadd
            | Opcode::Fmul
    )
}

fn cse_key(func: &Function, i: Inst) -> Option<CseKey> {
    let r = |v: Value| func.dfg.resolve_aliases(v);
    let t = func.dfg.value_type(func.dfg.first_result(i));
    match func.dfg.insts[i] {
        // `black_box` is not a value: two executions give two opaque
        // results. Numbering it merged the barriers of unrolled loop
        // iterations, and with them everything computed from them
        // (`a += black_box(7) * black_box(6)` became one multiply).
        InstructionData::Unary { opcode: Opcode::BlackBox, .. } => None,
        InstructionData::Unary { opcode, arg } => Some(CseKey::U(opcode, t, r(arg))),
        InstructionData::UnaryImm { opcode, imm } => Some(CseKey::UI(opcode, t, imm.bits())),
        InstructionData::UnaryIeee32 { opcode: _, imm } => Some(CseKey::F32(t, imm.bits())),
        InstructionData::UnaryIeee64 { opcode: _, imm } => Some(CseKey::F64(t, imm.bits())),
        InstructionData::Binary { opcode, args } => {
            let (mut a, mut b) = (r(args[0]), r(args[1]));
            if cse_comm(opcode) && a > b {
                std::mem::swap(&mut a, &mut b);
            }
            Some(CseKey::B(opcode, t, a, b))
        }
        InstructionData::BinaryImm8 { opcode, arg, imm } => {
            Some(CseKey::B8(opcode, t, r(arg), imm))
        }
        InstructionData::IntCompare {
            opcode: _,
            cond: mut cc,
            args,
        } => {
            let (mut a, mut b) = (r(args[0]), r(args[1]));
            if a > b {
                std::mem::swap(&mut a, &mut b);
                cc = cc.swap_args();
            }
            Some(CseKey::IC(cc, t, a, b))
        }
        InstructionData::FloatCompare {
            opcode: _,
            cond: mut cc,
            args,
        } => {
            let (mut a, mut b) = (r(args[0]), r(args[1]));
            if a > b {
                std::mem::swap(&mut a, &mut b);
                cc = cc.swap_args();
            }
            Some(CseKey::FC(cc, t, a, b))
        }
        InstructionData::Ternary { opcode, args } => {
            Some(CseKey::T(opcode, t, r(args[0]), r(args[1]), r(args[2])))
        }
        // `PLIRON_CSE_SYM=1`: one `symbol_value` per global and block (or
        // dominator scope, under dgvn). Separate copies hid `(sym + n) -
        // sym` and `sym + a == sym + b` from every fold keyed on values.
        InstructionData::UnaryGlobalValue { opcode: Opcode::SymbolValue, global_value } if *CSE_SYM => {
            Some(CseKey::G(global_value))
        }
        _ => None,
    }
}

static CSE_SYM: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| {
    pliron_cfg::env_is("PLIRON_CSE_SYM", "1") || pliron_cfg::env_is("PLIRON_CSE_SYM", "2")
});
/// `PLIRON_CSE_SYM=2`: one `symbol_value` per global within a block only
/// (`lcse`), not across a dominator scope (`dgvn`): one copy that lives
/// through a large function spills and reloads where separate copies are
/// rematerialized (pulldown's `parse_block`, +14k loads with `=1`).
static CSE_SYM_BLOCK: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_CSE_SYM", "2"));

/// Per-block CSE with the shared keying: later insts in a block alias
/// the earliest equivalent def, which dominates them.
pub fn lcse(func: &mut Function) -> usize {
    lcse_facts(func, &crate::vfacts::VFacts::default())
}

/// `lcse` with rustc's value facts (`vfacts`): `nuw` on a mul lets the
/// ident fold take `(x*2^k)>>k` to `x` without a `vmax` bound.
pub fn lcse_facts(func: &mut Function, vf: &crate::vfacts::VFacts) -> usize {
    lcse_facts_target(func, vf, crate::target::Target::host())
}

/// `lcse` with rustc's value facts (`vfacts`) and target facts.
pub fn lcse_facts_target(
    func: &mut Function,
    vf: &crate::vfacts::VFacts,
    target: crate::target::Target,
) -> usize {
    // `pass_enabled` is two string-keyed lookups — read once per pass,
    // not per inst/candidate.
    let extred = crate::pass_enabled("PLIRON_EXTRED");
    let memoff_on = crate::pass_enabled("PLIRON_MEMOFF");
    let memoff_nest = crate::pass_enabled("PLIRON_MEMOFF_NEST");
    let memoff_hoist = crate::pass_enabled("PLIRON_MEMOFF_HOIST");
    let negfold = crate::pass_enabled("PLIRON_NEGFOLD");
    let subsub = crate::pass_enabled("PLIRON_SUBSUB");
    // In-loop ident folds onto a value already live into the loop
    // (`PLIRON_LCSLIVE=0` off — relaxes the live-range guard when the alias
    // target is already paid for).
    let xlive = crate::env_is("PLIRON_LCSLIVE", "1");
    let key = cse_key;
    type Seen = FxHashMap<CseKey, Value>;
    // `uses`/`dec`/`inc` maintain an exact use tally (`usecnt` below) —
    // `uses_of`'s whole-function scan per query is quadratic here, where
    // the memoff/neg guards run it per candidate.
    let uses = |func: &Function, cnt: &FxHashMap<Value, u32>, v: Value| -> u32 {
        cnt.get(&func.dfg.resolve_aliases(v)).copied().unwrap_or(0)
    };
    let dec = |func: &Function, cnt: &mut FxHashMap<Value, u32>, v: Value| {
        if let Some(c) = cnt.get_mut(&func.dfg.resolve_aliases(v)) {
            *c = c.saturating_sub(1);
        }
    };
    let inc = |func: &Function, cnt: &mut FxHashMap<Value, u32>, v: Value| {
        *cnt.entry(func.dfg.resolve_aliases(v)).or_default() += 1;
    };
    // In-place arg mutation (memoff reassociation, `neg`'s imul peel)
    // changes what `d`'s result computes, but `seen` may already map its old
    // key to it — a later identical inst would then alias to a value that no
    // longer matches. Drop the stale entry before mutating.
    let untrack = |func: &Function, seen: &mut Seen, d: Inst| {
        let Some(k) = key(func, d) else { return };
        let res = func.dfg.first_result(d);
        if seen.get(&k) == Some(&res) {
            seen.remove(&k);
        }
    };
    // Def block of a value: the inst's block for results, the param's own
    // block for block params, `None` for unions.
    let def_block = |func: &Function, v: Value| -> Option<Block> {
        match func.dfg.value_def(v) {
            ValueDef::Result(d, _) => func.layout.inst_block(d),
            ValueDef::Param(p, _) => Some(p),
            ValueDef::Union(_, _) => None,
        }
    };
    // Loop structure for the ident-alias guard at the fold site below —
    // built on first use: most calls find no `ident` candidate at all,
    // and CFG/DT/LA construction dominates this pass's fixed cost.
    // `lcse` only removes insts, never edges, so a lazily-built `la`
    // sees the same CFG an eager one would.
    let mut la: Option<cranelift_codegen::loop_analysis::LoopAnalysis> = None;
    // In-loop use tally per (value, ancestor loop) — built on first
    // in-loop ident-alias candidate (see `live_into_loop` below).
    let mut use_loops: Option<
        FxHashMap<Value, FxHashMap<cranelift_codegen::loop_analysis::Loop, u32>>,
    > = None;
    // `x*1` / `x+0` / `x|0` / `x^0` / `x&-1` / `x<<0` / `x>>0` -> `x`: these
    // survive GVN when rustc's `index*elemsize` idiom degenerates to *1.
    let ident = |func: &Function, data: InstructionData, res_ty: Type| -> Option<Value> {
        // `uextend (ireduce v)` == `v` when `v` provably fits the reduced
        // width (`clz`/`ctz`/`popcnt` counts, masked values) — kills the
        // `mov wN, wN` isel emits to re-zero the top half.
        if let InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } = data
        {
            let a = func.dfg.resolve_aliases(arg);
            if !extred {
                return None;
            }
            if let Some(d) = func.dfg.value_def(a).inst()
                && let InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg: x,
                } = func.dfg.insts[d]
            {
                let x = func.dfg.resolve_aliases(x);
                let w = func.dfg.value_type(func.dfg.first_result(d)).bits();
                if func.dfg.value_type(x) == res_ty && w < 64 && (vmax(func, x) >> w) == 0 {
                    return Some(x);
                }
            }
            return None;
        }
        // `select c, x, x` is `x` — a decided discriminant select left
        // behind by spec folds.
        if let InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } = data
        {
            let (t, f) = (
                func.dfg.resolve_aliases(args[1]),
                func.dfg.resolve_aliases(args[2]),
            );
            if t == f {
                return Some(t);
            }
            return None;
        }
        let InstructionData::Binary { opcode, args } = data else {
            return None;
        };
        let [a, b] = args.map(|v| func.dfg.resolve_aliases(v));
        let (ka, kb) = (iconst(func, a), iconst(func, b));
        match opcode {
            Opcode::Imul => {
                if ka == Some(1) {
                    Some(b)
                } else {
                    (kb == Some(1)).then_some(a)
                }
            }
            Opcode::Iadd | Opcode::Bor | Opcode::Bxor => {
                if ka == Some(0) {
                    Some(b)
                } else {
                    (kb == Some(0)).then_some(a)
                }
            }
            Opcode::Band => {
                if ka == Some(-1) {
                    Some(b)
                } else {
                    (kb == Some(-1)).then_some(a)
                }
            }
            Opcode::Ishl | Opcode::Sshr => (kb == Some(0)).then_some(a),
            Opcode::Ushr | Opcode::Udiv => {
                // `udiv x, 0` still traps — only the shift folds `>>0`.
                if opcode == Opcode::Ushr && kb == Some(0) {
                    return Some(a);
                }
                // `(x*C)>>k` / `(x<<k)>>k` / `(x*C)/C` is `x` — `C` is
                // `1<<k` for the shift forms, `k` for the div — when
                // the product provably keeps the result's top `k` bits:
                // `mul nuw` recorded by lowering (`vfacts.nw`, rustc's
                // `unchecked_*` or a `gep nuw` index scale) or `x`
                // bounded to `umax/C`. rustc's `len*size >> log2(size)`
                // byte/element round-trips (`min(n, len)` inside
                // `data()[i..n+i]`, `slice::Iter::len`'s
                // `end.sub_ptr(start)`) cost a mul+lsr per slice op
                // otherwise. An unbounded `x` keeps the pair — the
                // round-trip is a real clamp there, and a masked form
                // would only move the work.
                let w = res_ty.bits();
                if w > 64 {
                    return None;
                }
                let Some(k) = kb.filter(|&k| k > 0) else { return None };
                let (x, c) = 'm: {
                    let Some(d) = func.dfg.value_def(a).inst() else {
                        return None;
                    };
                    let InstructionData::Binary { opcode: mop, args: ma } = func.dfg.insts[d]
                    else {
                        return None;
                    };
                    let [m0, m1] = ma.map(|m| func.dfg.resolve_aliases(m));
                    if mop == Opcode::Imul {
                        if let Some(c) = iconst(func, m1) {
                            break 'm (m0, c as u64);
                        }
                        if let Some(c) = iconst(func, m0) {
                            break 'm (m1, c as u64);
                        }
                        return None;
                    }
                    if mop == Opcode::Ishl
                        && opcode == Opcode::Ushr
                        && let Some(s) = iconst(func, m1)
                        && let Some(c) = 1u64.checked_shl(s as u32)
                    {
                        break 'm (m0, c);
                    }
                    return None;
                };
                let mask = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
                // The mul's constant must be exactly the divisor: `1<<k`
                // for an in-range shift, `k` for the divide.
                let want = if opcode == Opcode::Ushr {
                    if k as u64 >= w as u64 {
                        return None;
                    }
                    1u64 << k
                } else {
                    k as u64 & mask
                };
                if c & mask != want {
                    return None;
                }
                let nuw =
                    vf.nw_of(func, a).is_some_and(|b| b & crate::vfacts::NUW != 0);
                if nuw || vmax(func, x) <= mask / c {
                    Some(x)
                } else {
                    None
                }
            }
            Opcode::Isub => {
                // `isub (iadd x, y), x` → `y` — cursor deltas like
                // `(cur + len) - cur` collapse to the byte length. Only
                // the single-step case produces an alias; constant chains
                // (`+2`/`+3`/`+4` decode paths) fold in the main loop.
                let d = func.dfg.value_def(a).inst()?;
                let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [x, y],
                } = func.dfg.insts[d]
                else {
                    return None;
                };
                let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                if b == x {
                    Some(y)
                } else {
                    (b == y).then_some(x)
                }
            }
            _ => None,
        }
    };
    // `load/store (iadd base, K)` → `load/store base, off+K`: the
    // constant rides the memory operand's offset field instead of
    // costing an in-loop add (`hashbrown` slot addressing). Nested
    // `(a + k) + x` chains: rewrite the outer add's args to
    // `(a, x)` — in-place, so its operands still dominate it — and
    // carry `k` into the offset too (outer add must be single-use).
    let bigoff = bigoff_on();
    let memoff = |func: &mut Function,
                  cur_b: Block,
                  la: &mut Option<cranelift_codegen::loop_analysis::LoopAnalysis>,
                  v: &mut Value,
                  off: &mut i64,
                  ty: Type,
                  seen: &mut Seen,
                  cnt: &mut FxHashMap<Value, u32>|
     -> usize {
        if !memoff_on {
            return 0;
        }
        let mut depth = 0;
        loop {
            // A single-use `iadd` chain costs O(len) per inst — O(N²) on
            // encoder-style fns (stage2's `FileEncoder` spent ~75s here).
            // Chains this deep are rare; cap the peel.
            if depth >= 64 {
                break;
            }
            let a = func.dfg.resolve_aliases(*v);
            if let Some((b, k)) = bin_k(func, a, Opcode::Iadd) {
                match off.checked_add(k).and_then(|x| i32::try_from(x).ok()) {
                    // A peel that leaves an offset the encoder would
                    // materialize at the access stays an `iadd` (it is
                    // the split's hoistable base, or will become it).
                    Some(no) if bigoff && !amode_off_fits(ty, i64::from(no)) => break,
                    Some(no) => {
                        *off = i64::from(no);
                        // The peel moves the memory operand from the
                        // folded add to its base — move the use tally
                        // with it, or the nested rewrite below sees a
                        // stale `uses == 1` on a value the peeled add
                        // still reads and mutates a live def.
                        dec(func, cnt, *v);
                        inc(func, cnt, b);
                        *v = b;
                        depth += 1;
                        continue;
                    }
                    None => break,
                }
            }
            let Some(d) = func.dfg.value_def(a).inst() else {
                break;
            };
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[d]
            else {
                break;
            };
            if !memoff_nest {
                break;
            }
            if uses(func, cnt, a) != 1 {
                break;
            }
            let mut inner = None;
            for (ix, &c) in args.iter().enumerate() {
                let cv = func.dfg.resolve_aliases(c);
                if let Some((b, k)) = bin_k(func, cv, Opcode::Iadd) {
                    // `PLIRON_MEMOFF_HOIST=1`: on targets without
                    // `[base + idx + disp]` addressing (aarch64), never
                    // peel a loop-invariant `base + k` out of `(base + k) + idx`
                    // — that destroys LICM's preheader hoist and turns one
                    // `[x_hoisted, x_idx]` load into `add; ldr [t, #k]`.
                    if memoff_hoist && !target.amode_index_disp() {
                        let db = def_block(func, cv);
                        if db != Some(cur_b) {
                            let la_ref = lcse_la(func, la);
                            if let Some(lp) = la_ref.innermost_loop(cur_b)
                                && db.is_some_and(|db| !la_ref.is_in_loop(db, lp))
                            {
                                continue;
                            }
                        }
                    }
                    inner = Some((ix, b, k));
                    break;
                }
            }
            let Some((ix, b, k)) = inner else {
                break;
            };
            let Some(no) = off.checked_add(k).and_then(|x| i32::try_from(x).ok()) else {
                break;
            };
            if bigoff && !amode_off_fits(ty, i64::from(no)) {
                break;
            }
            *off = i64::from(no);
            let other = args[1 - ix];
            untrack(func, seen, d);
            func.dfg.insts[d] = InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [b, other],
            };
            dec(func, cnt, args[ix]);
            inc(func, cnt, b);
            depth += 1;
        }
        depth
    };
    let mut n = 0;
    let mut seen: Seen = FxHashMap::default();
    // A `uses_of` query scans the whole function — quadratic when the
    // memoff/neg guards run it per candidate (stage2 hit a function where
    // lcse dominated for hours). Count every use once, then keep the
    // tally exact at each in-place arg swap and alias fold below.
    let mut usecnt: FxHashMap<Value, u32> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                *usecnt.entry(func.dfg.resolve_aliases(a)).or_default() += 1;
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(x) = a {
                        *usecnt.entry(func.dfg.resolve_aliases(x)).or_default() += 1;
                    }
                }
            }
        }
    }
    // bigoff (`PLIRON_BIGOFF=0` disables): an access whose folded offset the encoder would
    // materialize becomes `q = iadd base, hi; access [q + lo]`, `q`
    // shared per block by `(base, hi)` and hoisted/merged by licm and
    // dgvn later (`memoff` above no longer folds it back). The x64
    // encoder takes any 32-bit displacement, so the pipeline sets the
    // flag only for aarch64.
    let mut bigmap: FxHashMap<(Value, i64), Value> = FxHashMap::default();
    let split = |func: &mut Function,
                 at: Inst,
                 a: &mut Value,
                 off: &mut i64,
                 ty: Type,
                 bigmap: &mut FxHashMap<(Value, i64), Value>,
                 cnt: &mut FxHashMap<Value, u32>|
     -> usize {
        if !bigoff || func.dfg.value_type(*a) != types::I64 {
            return 0;
        }
        // Two shapes: the offset itself is unencodable, or the base is
        // `iadd b, k` whose constant `memoff` refused to fold because
        // the sum would be (the constant is then a hoisted register per
        // distinct `k`, three for miniz's fields; one `b + hi` serves
        // them all).
        let (base, total) = if amode_off_fits(ty, *off) {
            let Some((b, k)) = bin_k(func, func.dfg.resolve_aliases(*a), Opcode::Iadd) else {
                return 0;
            };
            let Some(t) = off.checked_add(k).filter(|t| i32::try_from(*t).is_ok()) else {
                return 0;
            };
            if amode_off_fits(ty, t) {
                return 0;
            }
            // Already the split shape (`k` is the hi part).
            if k == bigoff_split(t).0 {
                return 0;
            }
            (b, t)
        } else {
            (func.dfg.resolve_aliases(*a), *off)
        };
        let (hi, lo) = bigoff_split(total);
        let q = match bigmap.get(&(base, hi)) {
            Some(&q) => q,
            None => {
                let mut pos = FuncCursor::new(func).at_inst(at);
                let k = pos.ins().iconst(types::I64, hi);
                let q = pos.ins().iadd(base, k);
                inc(func, cnt, base);
                inc(func, cnt, k);
                bigmap.insert((base, hi), q);
                q
            }
        };
        dec(func, cnt, *a);
        inc(func, cnt, q);
        *a = q;
        *off = lo;
        1
    };
    let mut compact_at = 1024;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        seen.clear();
        bigmap.clear();
        let mut dead = Vec::new();
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            let data = func.dfg.insts[i];
            match data {
                InstructionData::Load { arg, offset, .. } => {
                    let mut a = arg;
                    let mut off = i64::from(offset);
                    let ty = func.dfg.value_type(func.dfg.first_result(i));
                    let mut k = memoff(func, b, &mut la, &mut a, &mut off, ty, &mut seen, &mut usecnt);
                    k += split(func, i, &mut a, &mut off, ty, &mut bigmap, &mut usecnt);
                    if k > 0 {
                        if let InstructionData::Load { arg, offset, .. } = &mut func.dfg.insts[i] {
                            *arg = a;
                            *offset = (off as i32).into();
                        }
                        n += 1;
                        continue;
                    }
                }
                InstructionData::Store { args, offset, .. } => {
                    let mut a = args[1];
                    let mut off = i64::from(offset);
                    let ty = func.dfg.value_type(args[0]);
                    let mut k = memoff(func, b, &mut la, &mut a, &mut off, ty, &mut seen, &mut usecnt);
                    k += split(func, i, &mut a, &mut off, ty, &mut bigmap, &mut usecnt);
                    if k > 0 {
                        if let InstructionData::Store { args, offset, .. } = &mut func.dfg.insts[i]
                        {
                            args[1] = a;
                            *offset = (off as i32).into();
                        }
                        n += 1;
                        continue;
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } if negfold => {
                    let ra = func.dfg.resolve_aliases(args[0]);
                    let rb = func.dfg.resolve_aliases(args[1]);
                    // `iadd (ineg a), b` → `isub b, a` — isel turns the
                    // subtract into `sub b, a, lsl #s` when `a` is a shift.
                    // `isub 0, a` is the same negation (that's what
                    // `isub 0, x` lowers from). `(-a) * k` is `-(a * k)`, so
                    // a single-use `imul (isub 0, a), k` operand lets the
                    // neg ride through to `isub b, (a * k)` — an `msub`.
                    let negdef = |func: &Function, v: Value| {
                        let i = func.dfg.resolved_value_def(v).inst()?;
                        match func.dfg.insts[i] {
                            InstructionData::Unary {
                                opcode: Opcode::Ineg,
                                arg,
                            } => Some(func.dfg.resolve_aliases(arg)),
                            InstructionData::Binary {
                                opcode: Opcode::Isub,
                                args: [z, a],
                            } if iconst(func, func.dfg.resolve_aliases(z)) == Some(0) => {
                                Some(func.dfg.resolve_aliases(a))
                            }
                            _ => None,
                        }
                    };
                    let mut neg = |v: Value, seen: &mut Seen, cnt: &mut FxHashMap<Value, u32>| {
                        if let Some(x) = negdef(func, v) {
                            return Some(x);
                        }
                        // Peel a single-use `imul (neg a), y` — rewriting
                        // the mul to `a * y` changes its value, so no other
                        // use may observe it.
                        let mi = func.dfg.resolved_value_def(v).inst()?;
                        let InstructionData::Binary {
                            opcode: Opcode::Imul,
                            args: margs,
                        } = func.dfg.insts[mi]
                        else {
                            return None;
                        };
                        let (ix, inner) = margs
                            .iter()
                            .enumerate()
                            .find_map(|(ix, &m)| negdef(func, m).map(|x| (ix, x)))?;
                        if uses(func, cnt, func.dfg.first_result(mi)) != 1 {
                            return None;
                        }
                        untrack(func, seen, mi);
                        if let InstructionData::Binary { args, .. } = &mut func.dfg.insts[mi] {
                            args[ix] = inner;
                        }
                        dec(func, cnt, margs[ix]);
                        inc(func, cnt, inner);
                        Some(func.dfg.first_result(mi))
                    };
                    let sub = if let Some(x) = neg(ra, &mut seen, &mut usecnt) {
                        Some([rb, x])
                    } else {
                        neg(rb, &mut seen, &mut usecnt).map(|x| [ra, x])
                    };
                    if let Some(newargs) = sub {
                        func.dfg.insts[i] = InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: newargs,
                        };
                        dec(func, &mut usecnt, args[0]);
                        dec(func, &mut usecnt, args[1]);
                        inc(func, &mut usecnt, newargs[0]);
                        inc(func, &mut usecnt, newargs[1]);
                        n += 1;
                        continue;
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Isub,
                    args,
                } => {
                    // `isub (iadd ..(iadd b, c₁)..cₙ), b` → `iconst Σcᵢ`:
                    // cursor deltas like `(cur + len) - cur` collapse to
                    // the byte length once late passes substitute edge
                    // args and expose the iadd chain (`x - x` folds too,
                    // as the k=0 case).
                    let b = func.dfg.resolve_aliases(args[1]);
                    let mut v = func.dfg.resolve_aliases(args[0]);
                    let mut k: i64 = 0;
                    let mut folded = false;
                    let cty = func.dfg.value_type(func.dfg.first_result(i));
                    for _ in 0..8 {
                        if v == b {
                            if cty.is_int() && !cty.is_vector() {
                                if cty.bits() > 64 {
                                    // `iconst` tops out at i64 — an i128
                                    // const is `iconcat lo, hi`.
                                    let mut pos = FuncCursor::new(func).at_inst(i);
                                    let lo = pos.ins().iconst(types::I64, k);
                                    let hi = pos.ins().iconst(types::I64, k >> 63);
                                    pos.func.dfg.insts[i] = InstructionData::Binary {
                                        opcode: Opcode::Iconcat,
                                        args: [lo, hi],
                                    };
                                    inc(func, &mut usecnt, lo);
                                    inc(func, &mut usecnt, hi);
                                } else {
                                    func.dfg.insts[i] = InstructionData::UnaryImm {
                                        opcode: Opcode::Iconst,
                                        imm: k.into(),
                                    };
                                }
                                dec(func, &mut usecnt, args[0]);
                                dec(func, &mut usecnt, args[1]);
                                folded = true;
                            }
                            break;
                        }
                        let Some(d) = func.dfg.value_def(v).inst() else {
                            break;
                        };
                        let InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: ia,
                        } = func.dfg.insts[d]
                        else {
                            break;
                        };
                        let (x, y) = (
                            func.dfg.resolve_aliases(ia[0]),
                            func.dfg.resolve_aliases(ia[1]),
                        );
                        if let Some(c) = iconst(func, y) {
                            k = k.wrapping_add(c);
                            v = x;
                        } else if let Some(c) = iconst(func, x) {
                            k = k.wrapping_add(c);
                            v = y;
                        } else {
                            break;
                        }
                    }
                    if folded {
                        n += 1;
                        continue;
                    }
                    // `isub (isub e, a), (isub e, b)` → `isub b, a`: the
                    // shared minuend telescopes —
                    // `(e - a) - (e - b) = b - a` in wrapping arithmetic —
                    // so `end`-relative lengths recomputed per iteration
                    // collapse to a pure cursor delta (`pre_len - len`
                    // becomes `ptr' - ptr`), deading the inner subs when
                    // single-use and shortening the dep chain off `e`.
                    // Each rewrite drops the result a def-level deeper in
                    // the DAG, so repeat applications terminate.
                    if !subsub {
                        continue;
                    }
                    let sub_of = |func: &Function, v: Value| -> Option<(Value, Value)> {
                        let d = func.dfg.resolved_value_def(v).inst()?;
                        if let InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: [e, x],
                        } = func.dfg.insts[d]
                        {
                            Some((func.dfg.resolve_aliases(e), func.dfg.resolve_aliases(x)))
                        } else {
                            None
                        }
                    };
                    if let (Some((e0, a)), Some((e1, bb))) =
                        (sub_of(func, args[0]), sub_of(func, args[1]))
                        && e0 == e1
                    {
                        func.dfg.insts[i] = InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: [bb, a],
                        };
                        dec(func, &mut usecnt, args[0]);
                        dec(func, &mut usecnt, args[1]);
                        inc(func, &mut usecnt, bb);
                        inc(func, &mut usecnt, a);
                        n += 1;
                        continue;
                    }
                }
                _ => {}
            }
            // Single-result insts whose result isn't already an alias.
            if func.dfg.inst_results(i).len() != 1 {
                continue;
            }
            let res = func.dfg.first_result(i);
            if func.dfg.resolve_aliases(res) != res {
                continue;
            }
            if let Some(x) = ident(func, data, func.dfg.value_type(res))
                // `x` must be `res`-typed for the alias — resolved args
                // can drift across types on malformed or stale chains.
                && func.dfg.value_type(x) == func.dfg.value_type(res)
                // An identity alias deletes `i` and moves `res`'s uses
                // onto `x`, stretching `x`'s live range from `i` to
                // `res`'s last use. Inside a loop that merge drops the
                // copy ra2 could have rematerialized at the use —
                // forcing `x` live-through where an in-loop recompute
                // would do (`tokenize`'s scan loop). Same-block copies
                // still fold; `Union` defs (no single block) fold too.
                && (lcse_la(func, &mut la).loop_level(b).level() == 0
                    || matches!(def_block(func, x), Some(xb) if xb == b)
                    || def_block(func, x).is_none()
                    // `res → x` stretches `x`'s live range only if `x`
                    // isn't already live into the loop: an out-of-loop
                    // def used per-iteration (montgomery's loop bound)
                    // stays live either way, so the fold is free — and
                    // the in-loop chain it feeds (`*8>>3` len decodes,
                    // `min`) then hoists.
                    || (xlive && live_into_loop(func, &mut la, &mut use_loops, x, i, b)))
            {
                // `res`'s uses now resolve to `x` — move its tally over.
                let nu = uses(func, &usecnt, res);
                usecnt.insert(res, 0);
                func.dfg.clear_results(i);
                func.dfg.change_to_alias(res, x);
                *usecnt.entry(func.dfg.resolve_aliases(x)).or_default() += nu;
                dead.push(i);
                n += 1;
                continue;
            }
            let Some(k) = cse_key(func, i) else { continue };
            match seen.entry(k) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    // Alias eagerly so later insts in this block key on the
                    // resolved args (an iconst dedup must unblock the imul
                    // dedup that feeds it); only the layout removal defers.
                    let nu = uses(func, &usecnt, res);
                    usecnt.insert(res, 0);
                    func.dfg.clear_results(i);
                    func.dfg.change_to_alias(res, *e.get());
                    *usecnt
                        .entry(func.dfg.resolve_aliases(*e.get()))
                        .or_default() += nu;
                    dead.push(i);
                    n += 1;
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(res);
                }
            }
        }
        for i in dead {
            for a in func.dfg.inst_args(i).to_vec() {
                dec(func, &mut usecnt, a);
            }
            func.layout.remove_inst(i);
        }
        // Folds alias each dropped result to its survivor; when a survivor
        // is itself folded later the chain grows a hop, and every later
        // `resolve_aliases` in this pass re-walks it. Flatten once the
        // backlog is worth an O(values) sweep (stage2 `rustc_query_impl`
        // cgu.15 spent ~3.5min resolving pass-grown chains).
        if n >= compact_at {
            func.dfg.compact_aliases();
            compact_at = n + 1024;
        }
    }
    n
}

/// Lazy `LoopAnalysis` for `lcse`'s ident-alias guard — built on first
/// use: most calls find no `ident` candidate at all, and CFG/DT/LA
/// construction dominates the pass's fixed cost. `lcse` only removes
/// insts, never edges, so a lazily-built `la` sees the same CFG an eager
/// one would.
fn lcse_la<'a>(
    func: &Function,
    la: &'a mut Option<cranelift_codegen::loop_analysis::LoopAnalysis>,
) -> &'a mut cranelift_codegen::loop_analysis::LoopAnalysis {
    la.get_or_insert_with(|| {
        use cranelift_codegen::loop_analysis::LoopAnalysis;
        let cfg = ControlFlowGraph::with_function(func);
        let dt = DominatorTree::with_function(func, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(func, &cfg, &dt);
        la
    })
}

/// `lcse`'s ident-alias guard, relaxed (`PLIRON_LCSLIVE`): is `x` already live
/// into `b`'s innermost loop through a use *other than* `i`'s own args?
/// When it is, folding a loop-carried `res` onto `x` (`isub (iadd i, n),
/// i → n` and friends) adds no live-range stretch — `x` crosses the
/// backedge either way — while the loop loses the whole chain `res` fed
/// (montgomery's `z[i..n+i]` len/min decode, ~13 insts per outer
/// iteration).
///
/// `use_loops` counts, per value and per ancestor loop, every arg use
/// (a use in `ub` tags `ub`'s innermost loop and all ancestors). Built
/// once, on the first in-loop candidate — folding only *moves* uses onto
/// their survivors afterwards, so the tally can under-count, never
/// over-count: a stale miss just keeps the old guard's answer. `i`'s own
/// occurrences are subtracted so the candidate can't justify itself.
fn live_into_loop(
    func: &Function,
    la: &mut Option<cranelift_codegen::loop_analysis::LoopAnalysis>,
    use_loops: &mut Option<FxHashMap<Value, FxHashMap<cranelift_codegen::loop_analysis::Loop, u32>>>,
    x: Value,
    i: Inst,
    b: Block,
) -> bool {
    let la = lcse_la(func, la);
    let Some(lp) = la.innermost_loop(b) else {
        return false;
    };
    let ul = use_loops.get_or_insert_with(|| {
        // Ancestor chain per block, once — then each arg use is one
        // increment per loop on the chain.
        let mut chains: FxHashMap<Block, Vec<cranelift_codegen::loop_analysis::Loop>> =
            FxHashMap::default();
        let mut m: FxHashMap<Value, FxHashMap<cranelift_codegen::loop_analysis::Loop, u32>> =
            FxHashMap::default();
        let mut tag = |v: Value, b: Block| {
            let chain = chains.entry(b).or_insert_with(|| {
                let mut c = Vec::with_capacity(4);
                let mut cur = la.innermost_loop(b);
                while let Some(l) = cur {
                    c.push(l);
                    cur = la.loop_parent(l);
                }
                c
            });
            if chain.is_empty() {
                return;
            }
            let e = m.entry(func.dfg.resolve_aliases(v)).or_default();
            for &l in chain.iter() {
                *e.entry(l).or_default() += 1;
            }
        };
        for bb in func.layout.blocks() {
            for j in func.layout.block_insts(bb) {
                for &a in func.dfg.inst_args(j) {
                    tag(a, bb);
                }
                for bc in func
                    .dfg
                    .insts[j]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            tag(v, bb);
                        }
                    }
                }
            }
        }
        m
    });
    let total = ul.get(&x).and_then(|s| s.get(&lp)).copied().unwrap_or(0);
    // `i` reads `x` itself; don't let the candidate count as its own
    // justification. `i` is in `b` (⊂ `lp`), so every one of its `x`
    // args is already inside the tally for `lp`.
    let own = func
        .dfg
        .inst_args(i)
        .iter()
        .filter(|&&a| func.dfg.resolve_aliases(a) == x)
        .count() as u32;
    total > own
}

/// Dominator-scoped value numbering. `lcse` clears its table per block,
/// so an identical pure inst in a *dominated* block never merges — a
/// diamond that recomputes `i+1`/`p+4` on each edge keeps every copy and
/// the merge block passes them through as params. Walk the domtree with
/// a scoped table: every visible entry dominates the current block, so a
/// repeat can alias the in-scope def directly. `sameargs` then sees
/// uniform edge args, drops the param, and the shared computation lives
/// once above the branch instead of once per arm.
pub fn dgvn(func: &mut Function, dt: &DominatorTree) -> usize {
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let mut seen: FxHashMap<CseKey, Value> = FxHashMap::default();
    // DFS over the domtree; `undo` restores `seen` when a block's subtree
    // completes so entries never leak to sibling subtrees.
    let mut undo: Vec<CseKey> = Vec::new();
    let mut marks: Vec<usize> = Vec::new();
    let mut stack = vec![(entry, false)];
    let mut n = 0;
    // Same pass-grown alias-chain hazard as `lcse` above.
    let mut compact_at = 1024;
    while let Some((b, exit)) = stack.pop() {
        if exit {
            let mark = marks.pop().unwrap();
            while undo.len() > mark {
                seen.remove(&undo.pop().unwrap());
            }
            continue;
        }
        marks.push(undo.len());
        stack.push((b, true));
        for c in dt.children(b).collect::<Vec<_>>() {
            stack.push((c, false));
        }
        let mut dead = Vec::new();
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            if func.dfg.inst_results(i).len() != 1 {
                continue;
            }
            let res = func.dfg.first_result(i);
            if func.dfg.resolve_aliases(res) != res {
                continue;
            }
            // `select c, x, x` → `x`: an earlier CSE round can unify two
            // formerly-distinct arm defs into aliases of one value.
            if let InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } = func.dfg.insts[i]
                && func.dfg.resolve_aliases(args[1]) == func.dfg.resolve_aliases(args[2])
            {
                let a = func.dfg.resolve_aliases(args[1]);
                func.dfg.clear_results(i);
                func.dfg.change_to_alias(res, a);
                dead.push(i);
                n += 1;
                continue;
            }
            let Some(k) = cse_key(func, i) else { continue };
            if *CSE_SYM_BLOCK && matches!(k, CseKey::G(_)) {
                continue;
            }
            match seen.entry(k) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    let v = func.dfg.resolve_aliases(*e.get());
                    func.dfg.clear_results(i);
                    func.dfg.change_to_alias(res, v);
                    dead.push(i);
                    n += 1;
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    undo.push(e.key().clone());
                    e.insert(res);
                }
            }
        }
        for i in dead {
            func.layout.remove_inst(i);
        }
        if n >= compact_at {
            func.dfg.compact_aliases();
            compact_at = n + 1024;
        }
    }
    n
}

/// Equality as an invariant (default; `PLIRON_REKEY=0` disables): a pass that merged values
/// (`sameargs`, `paramsink`, `webmerge` hand over their param maps) also
/// re-keys the merged values' users, so two instructions that *became*
/// identical are aliased at the moment the equality is created instead
/// of waiting for a whole-function `dgvn` that may already have run.
/// brotli's inlined `set_from_literal_costs`: looprot cloned the
/// header's `cost[i+1]` address into the latch; one step after the last
/// `dgvn`, `sameargs` merged the two params feeding them, and the loop
/// kept both the address and a reload of the value it had just stored
/// (141 samples on the reload). Transitive: an aliased result's users are
/// queued too. One scan of the function when there is anything to seed,
/// nothing otherwise; pure single-result insts only (`cse_key`), so
/// loads and side effects are untouched. Dominance is checked per
/// candidate with a fresh tree (the merging pass may have reshaped edges).
pub fn rekey(func: &mut Function, seeds: impl IntoIterator<Item = Value>) -> usize {
    let mut work: Vec<Value> = seeds
        .into_iter()
        .map(|v| func.dfg.resolve_aliases(v))
        .collect();
    work.sort_unstable();
    work.dedup();
    if work.is_empty() {
        return 0;
    }
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    // One scan: users by (resolved) operand, and every keyable inst by key.
    let mut users: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
    let mut index: FxHashMap<CseKey, Vec<Inst>> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                users.entry(func.dfg.resolve_aliases(a)).or_default().push(i);
            }
            if func.dfg.inst_results(i).len() == 1 {
                if let Some(k) = cse_key(func, i) {
                    index.entry(k).or_default().push(i);
                }
            }
        }
    }
    let mut n = 0;
    let mut seen_user: FxHashSet<Inst> = FxHashSet::default();
    while let Some(v) = work.pop() {
        let Some(us) = users.get(&v).cloned() else { continue };
        for u in us {
            if !func.layout.inst_block(u).is_some() || !seen_user.insert(u) {
                continue;
            }
            if func.dfg.inst_results(u).len() != 1 {
                continue;
            }
            let res = func.dfg.first_result(u);
            if func.dfg.resolve_aliases(res) != res {
                continue;
            }
            let Some(k) = cse_key(func, u) else { continue };
            // Candidates under the (current) key: entries were indexed under
            // their key at scan time, which for an inst whose operand was
            // merged is stale — re-verify before trusting one.
            let cands = index.entry(k.clone()).or_default();
            let mut found = None;
            for &c in cands.iter() {
                if c == u || func.layout.inst_block(c).is_none() {
                    continue;
                }
                if cse_key(func, c).as_ref() != Some(&k) {
                    continue;
                }
                if dt.dominates(c, u, &func.layout) {
                    found = Some(func.dfg.first_result(c));
                    break;
                }
            }
            match found {
                Some(cv) => {
                    let cv = func.dfg.resolve_aliases(cv);
                    func.dfg.clear_results(u);
                    func.dfg.change_to_alias(res, cv);
                    func.layout.remove_inst(u);
                    // `res`'s users now use `cv`: queue them under `cv`.
                    if let Some(ru) = users.remove(&res) {
                        users.entry(cv).or_default().extend(ru);
                    }
                    work.push(cv);
                    n += 1;
                }
                None => {
                    if !cands.contains(&u) {
                        cands.push(u);
                    }
                }
            }
        }
    }
    n
}

/// A block param whose only uses feed its own edge args is a dead
/// recurrence — e.g. `j += i` left running when a countdown compare moves
/// the bound test to a `rem` param. Remove the param, its edge args on
/// every predecessor, and the now-dead feed insts.
pub fn selfarg(func: &mut Function) -> usize {
    // use map: v -> (inst operand uses, branch-arg uses as (inst, slot, arg
    // index) so `p` passed to `h` at its own index is recognizable).
    let mut uses: FxHashMap<Value, (Vec<Inst>, Vec<(Inst, usize, usize)>)> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                uses.entry(func.dfg.resolve_aliases(a))
                    .or_default()
                    .0
                    .push(i);
            }
            for (d, bc) in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .enumerate()
            {
                let blk = bc.block(&func.dfg.value_lists);
                for (ai, a) in bc.args(&func.dfg.value_lists).enumerate() {
                    if let BlockArg::Value(v) = a {
                        uses.entry(func.dfg.resolve_aliases(v))
                            .or_default()
                            .1
                            .push((i, d, ai));
                    }
                    let _ = blk;
                }
            }
        }
    }
    let mut n = 0;
    // `h` -> (param idx, param value, feed closure) to drop; edge-arg
    // rewrites for all drops happen in ONE trailing function scan
    // instead of one scan per dropped param.
    let mut alldrops: FxHashMap<Block, Vec<(usize, Value, FxHashSet<Inst>)>> =
        FxHashMap::default();
    for h in func.layout.blocks().collect::<Vec<_>>() {
        // Entry params are signature args, not edge-fed — never drop.
        if Some(h) == func.layout.entry_block() {
            continue;
        }
        let mut drops: Vec<(usize, Value, FxHashSet<Inst>)> = Vec::new();
        for (idx, p) in func.dfg.block_params(h).to_vec().into_iter().enumerate() {
            // Feed closure: insts consuming `p`, and insts consuming feed
            // insts' results. Every use must stay inside the closure or be
            // an edge arg to `h` at `idx`. `p` must not appear as an edge
            // arg anywhere but (h, idx).
            let mut feed: Vec<Inst> = Vec::new();
            let mut inset: FxHashSet<Inst> = FxHashSet::default();
            let mut ok = true;
            // Feed insts get deleted — they must be pure and non-trapping.
            let pure = |i: Inst| {
                let op = func.dfg.insts[i].opcode();
                !(op.can_load()
                    || op.can_store()
                    || op.can_trap()
                    || op.is_call()
                    || op.is_branch()
                    || op.is_terminator()
                    || op.other_side_effects())
            };
            if let Some((ops, edges)) = uses.get(&p) {
                for &i in ops {
                    if !pure(i) {
                        ok = false;
                    } else if inset.insert(i) {
                        feed.push(i);
                    }
                }
                for &(i, d, ai) in edges {
                    let bc = func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[d];
                    if bc.block(&func.dfg.value_lists) != h || ai != idx {
                        ok = false;
                    }
                }
            }
            if !ok {
                continue;
            }
            while ok && let Some(i) = feed.pop() {
                if func.dfg.insts[i].opcode().is_terminator() {
                    break;
                }
                for &r in func.dfg.inst_results(i) {
                    let r = func.dfg.resolve_aliases(r);
                    let Some((ops, edges)) = uses.get(&r) else {
                        continue;
                    };
                    for &u in ops {
                        if !pure(u) {
                            ok = false;
                        } else if inset.insert(u) {
                            feed.push(u);
                        }
                    }
                    for &(u, d, ai) in edges {
                        let bc = func.dfg.insts[u]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                            [d];
                        if bc.block(&func.dfg.value_lists) != h || ai != idx {
                            ok = false;
                        }
                    }
                }
            }
            if ok {
                drops.push((idx, p, inset));
            }
        }
        if !drops.is_empty() {
            // Descending param order so earlier removals don't shift
            // later indices.
            drops.sort_by_key(|(idx, _, _)| usize::MAX - idx);
            alldrops.insert(h, drops);
        }
    }
    if alldrops.is_empty() {
        return 0;
    }
    // One scan for every block's drops: `bc.remove` per dropped index,
    // highest first so indices stay valid mid-dest.
    for b2 in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b2).collect::<Vec<_>>() {
            let ndest = func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .len();
            for d in 0..ndest {
                let dfg = &mut func.dfg;
                let bc = &mut dfg.insts[i].branch_destination_mut(
                    &mut dfg.jump_tables,
                    &mut dfg.exception_tables,
                )[d];
                let h = bc.block(&dfg.value_lists);
                let Some(drops) = alldrops.get(&h) else {
                    continue;
                };
                for &(idx, _, _) in drops {
                    bc.remove(idx, &mut dfg.value_lists);
                }
            }
        }
    }
    for drops in alldrops.into_values() {
        for (_, p, inset) in drops {
            func.dfg.remove_block_param(p);
            for i in inset {
                // A feed inst can appear in another param's closure too
                // (e.g. `p += q` where both drop); the first removal wins.
                if func.layout.inst_block(i).is_some() {
                    func.layout.remove_inst(i);
                    func.dfg.clear_results(i);
                }
            }
            n += 1;
        }
    }
    n
}

/// MIR materializes `Simd` constants lane-by-lane — `stack_addr`, a row of
/// `store.i8 k` at consecutive offsets, then a whole-vector `load` back.
/// That's ten instructions per loop iteration to build a constant
/// (hashbrown's `u8x8` special-byte checks in `reserve_rehash`). When every
/// byte a slot load reads is covered by constant stores that dominate it —
/// and the slot's address never escapes those accesses — the load becomes
/// `iconst` (`+bitcast` for vectors/floats); when all of the slot's loads
/// fold, the lane stores go dead and are dropped.
pub fn vecslot(func: &mut Function) -> usize {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use cranelift_codegen::ir::StackSlot;

    if func.sized_stack_slots.is_empty() {
        return 0;
    }
    let (mut has_sa, mut has_st, mut has_ld) = (false, false, false);
    'pre: for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::StackAddr { .. } => has_sa = true,
                InstructionData::Store { .. } => has_st = true,
                InstructionData::Load { .. } => has_ld = true,
                _ => continue,
            }
            if has_sa && has_st && has_ld {
                break 'pre;
            }
        }
    }
    if !(has_sa && has_st && has_ld) {
        return 0;
    }

    #[derive(Default)]
    struct Slot {
        // byte offset -> (byte value, covering store inst)
        bytes: FxHashMap<i64, (u8, Inst)>,
        stores: Vec<Inst>,
        loads: Vec<(Inst, i64, usize)>,
        bad: bool,
    }

    // value -> insts using it as an operand; values on an edge disqualify
    // their slot (address escapes into a param).
    let mut uses: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
    let mut edgevals: Vec<Value> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &a in func.dfg.inst_args(i) {
                uses.entry(func.dfg.resolve_aliases(a)).or_default().push(i);
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        edgevals.push(v);
                    }
                }
            }
        }
    }

    // value -> (slot, byte offset) for `stack_addr` and `iadd` chains off
    // it. Results may be defined in a later-laid-out block, so propagate to
    // a fixpoint.
    let mut slotval: FxHashMap<Value, (StackSlot, i64)> = FxHashMap::default();
    for _ in 0..8 {
        let mut grew = false;
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                match func.dfg.insts[i] {
                    InstructionData::StackAddr {
                        stack_slot, offset, ..
                    } => {
                        for &r in func.dfg.inst_results(i) {
                            grew |= slotval.insert(r, (stack_slot, offset.into())).is_none();
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    } => {
                        let r = func.dfg.first_result(i);
                        for (a, b) in [(args[0], args[1]), (args[1], args[0])] {
                            if let Some(&(ss, o)) = slotval.get(&func.dfg.resolve_aliases(a))
                                && let Some(k) = iconst(func, b)
                                && slotval
                                    .insert(r, (ss, o.wrapping_add(k)))
                                    .is_none()
                            {
                                grew = true;
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !grew {
            break;
        }
    }

    let mut slots: FxHashMap<StackSlot, Slot> = FxHashMap::default();
    for v in edgevals {
        if let Some(&(ss, _)) = slotval.get(&func.dfg.resolve_aliases(v)) {
            slots.entry(ss).or_default().bad = true;
        }
    }
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::Store {
                    opcode,
                    args,
                    offset,
                    ..
                } => {
                    let p = func.dfg.resolve_aliases(args[1]);
                    let Some(&(ss, o)) = slotval.get(&p) else {
                        continue;
                    };
                    let off = o + i64::from(offset);
                    let (n, k) = match opcode {
                        Opcode::Store => {
                            let t = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
                            let k = iconst(func, args[0]);
                            (t.bytes() as usize, k.map(|x| x as u64 as u128))
                        }
                        Opcode::Istore8 => (1, iconst(func, args[0]).map(|x| x as u64 as u128)),
                        _ => (0, None),
                    };
                    let s = slots.entry(ss).or_default();
                    match (n, k) {
                        (1..=16, Some(k)) if s.bytes.len() < 65536 => {
                            s.stores.push(i);
                            for j in 0..n as i64 {
                                let byte = (k >> (j * 8)) as u8;
                                if s.bytes.insert(off + j, (byte, i)).is_some() {
                                    s.bad = true;
                                }
                            }
                        }
                        _ => s.bad = true,
                    }
                }
                InstructionData::Load {
                    opcode, arg, offset, ..
                } => {
                    let p = func.dfg.resolve_aliases(arg);
                    let Some(&(ss, o)) = slotval.get(&p) else {
                        continue;
                    };
                    // Narrow extending loads read fewer bytes than their
                    // result type (rustlantis seeds 485/868: `uload8.i32`
                    // folded a 4-byte window of neighboring slot bytes).
                    let n = match opcode {
                        Opcode::Uload8 | Opcode::Sload8 => 1,
                        Opcode::Uload16 | Opcode::Sload16 => 2,
                        Opcode::Uload32 | Opcode::Sload32 => 4,
                        Opcode::Load => {
                            func.dfg.value_type(func.dfg.first_result(i)).bytes() as usize
                        }
                        _ => continue,
                    };
                    slots
                        .entry(ss)
                        .or_default()
                        .loads
                        .push((i, o + i64::from(offset), n));
                }
                // No `LoadNoOffset` arm: that format is `bitcast` +
                // `atomic_load`, not loads — a `bitcast` reads its
                // operand as a *value* (the slot's address escaping
                // into an int/float, not a read of its bytes) and an
                // `atomic_load` can't fold to a constant without
                // dropping atomicity. Both fall to `_` and mark the
                // slot `bad`.
                _ => {
                    // A non-load/store inst consuming a slot-rooted value:
                    // the address escapes (unless it's an addr-chain iadd).
                    for &a in func.dfg.inst_args(i) {
                        let a = func.dfg.resolve_aliases(a);
                        if let Some(&(ss, _)) = slotval.get(&a) {
                            let chain = func
                                .dfg
                                .inst_results(i)
                                .iter()
                                .any(|&r| slotval.contains_key(&func.dfg.resolve_aliases(r)));
                            if !chain {
                                slots.entry(ss).or_default().bad = true;
                            }
                        }
                    }
                }
            }
        }
    }
    // A `load`/`store` that uses a slot-rooted value as anything but its
    // address operand also escapes it (e.g. `store ss_addr, p`).
    for (v, &(ss, _)) in &slotval {
        for &u in uses.get(v).into_iter().flatten() {
            let escaped = match func.dfg.insts[u] {
                InstructionData::Load { arg, .. } => func.dfg.resolve_aliases(arg) != *v,
                // `LoadNoOffset` is `bitcast`/`atomic_load`: only the
                // atomic's `arg` is an address operand — a `bitcast`
                // consumes the slot-derived pointer as data (it can be
                // bitcast back to an address downstream), so any use
                // escapes.
                InstructionData::LoadNoOffset { opcode, arg, .. } => {
                    opcode != Opcode::AtomicLoad || func.dfg.resolve_aliases(arg) != *v
                }
                InstructionData::Store { args, .. }
                | InstructionData::StoreNoOffset { args, .. } => {
                    func.dfg.resolve_aliases(args[1]) != *v
                }
                _ => false,
            };
            if escaped {
                slots.entry(ss).or_default().bad = true;
            }
        }
    }

    if slots.values().all(|s| s.bad || s.loads.is_empty()) {
        return 0;
    }
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);

    let mut n = 0;
    for (ss, s) in slots {
        if s.bad || s.loads.is_empty() {
            continue;
        }
        let mut all_folded = true;
        for &(l, off, ln) in s.loads.iter() {
            let Some(lbytes) = (0..ln as i64)
                .map(|j| s.bytes.get(&(off + j)).copied())
                .collect::<Option<Vec<_>>>()
            else {
                all_folded = false;
                continue;
            };
            if !lbytes
                .iter()
                .all(|&(_, st)| domtree.try_dominates(st, l, &func.layout))
            {
                all_folded = false;
                continue;
            }
            let lty = func.dfg.value_type(func.dfg.first_result(l));
            let le: u128 = lbytes
                .iter()
                .enumerate()
                .fold(0u128, |acc, (j, (b, _))| acc | (*b as u128) << (j * 8));
            // `sload*` sign-extends from the *access* width, not the
            // result width — replicate that on the folded constant.
            let signed = matches!(
                func.dfg.insts[l].opcode(),
                Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32
            );
            let mut pos = FuncCursor::new(func).at_inst(l);
            let nv = if lty.is_int() && !lty.is_vector() {
                if ln <= 8 {
                    let m = if lty.bits() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << lty.bits()) - 1
                    };
                    let le = if signed {
                        ((le as u64) << (64 - ln as u32 * 8)) as i64 >> (64 - ln as u32 * 8)
                    } else {
                        le as i64
                    };
                    pos.ins().iconst(lty, (le as u64 & m) as i64)
                } else if ln == 16 {
                    let lo = pos.ins().iconst(types::I64, le as u64 as i64);
                    let hi = pos.ins().iconst(types::I64, (le >> 64) as u64 as i64);
                    pos.ins().iconcat(lo, hi)
                } else {
                    all_folded = false;
                    continue;
                }
            } else if matches!(ln, 4 | 8 | 16) && (lty.is_vector() || lty.is_float()) {
                // Uniform lanes lower to `movi`/`dup` (`iconst.i64`+`bitcast`
                // goes through `fmov` on a GPR and can't rematerialize).
                let lb = lty.lane_bits();
                let lmask: u128 = if lb == 128 {
                    u128::MAX
                } else {
                    (1u128 << lb) - 1
                };
                let lanes = ln * 8 / lb as usize;
                let uniform = lty.is_vector()
                    && lanes > 1
                    && (1..lanes).all(|j| (le >> (j as u32 * lb)) & lmask == le & lmask);
                if uniform {
                    let et = lty.lane_type();
                    let mask = if et.bits() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << et.bits()) - 1
                    };
                    let k = pos.ins().iconst(et, (le as u64 & mask) as i64);
                    pos.ins().splat(lty, k)
                } else {
                    let wide = match ln {
                        4 => pos.ins().iconst(types::I32, le as u32 as i64),
                        8 => pos.ins().iconst(types::I64, le as u64 as i64),
                        _ => {
                            let lo = pos.ins().iconst(types::I64, le as u64 as i64);
                            let hi = pos.ins().iconst(types::I64, (le >> 64) as u64 as i64);
                            pos.ins().iconcat(lo, hi)
                        }
                    };
                    pos.ins().bitcast(
                        lty,
                        cranelift_codegen::ir::MemFlagsData::new()
                            .with_endianness(cranelift_codegen::ir::Endianness::Little),
                        wide,
                    )
                }
            } else {
                all_folded = false;
                continue;
            };
            let lres = func.dfg.first_result(l);
            func.dfg.clear_results(l);
            if func.dfg.value_is_attached(lres) {
                // Still attached somewhere else — leave the load alone
                // rather than corrupt the DFG aliasing a live result.
                all_folded = false;
                continue;
            }
            func.dfg.change_to_alias(lres, nv);
            func.layout.remove_inst(l);
            n += 1;
        }
        if all_folded {
            // Every load folded: the lane stores are unobservable, and the
            // `stack_addr`/`iadd` addr chain goes dead with them — the
            // escape check proved chain values feed only this slot's
            // accesses or other chain insts.
            for i in &s.stores {
                if func.layout.inst_block(*i).is_some() {
                    func.layout.remove_inst(*i);
                    func.dfg.clear_results(*i);
                    n += 1;
                }
            }
            for (v, &(ss2, _)) in &slotval {
                if ss2 != ss {
                    continue;
                }
                if let Some(d) = func.dfg.value_def(*v).inst()
                    && func.layout.inst_block(d).is_some()
                {
                    func.layout.remove_inst(d);
                    func.dfg.clear_results(d);
                    n += 1;
                }
            }
        }
    }
    n
}

/// `PLIRON_MEMCALL_PARAM=1` (opt-in): `memcall` also takes a length that is
/// a block param every incoming edge passes the same constant.
fn memcall_param() -> bool {
    static M: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_MEMCALL_PARAM", "1"));
    *M
}

/// Per block param, the integer constant every incoming edge passes it
/// (`None`: some edge passes something else). Entry params and params of
/// blocks reached only through exception tables or `br_table`s with
/// non-value arguments get no entry.
fn param_consts(func: &Function) -> FxHashMap<(Block, usize), Option<i64>> {
    let mut m: FxHashMap<(Block, usize), Option<i64>> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else { continue };
        for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
            let dst = bc.block(&func.dfg.value_lists);
            for (j, a) in bc.args(&func.dfg.value_lists).enumerate() {
                let k = match a {
                    cranelift_codegen::ir::BlockArg::Value(v) => iconst(func, func.dfg.resolve_aliases(v)),
                    _ => None,
                };
                let e = m.entry((dst, j)).or_insert(k);
                if *e != k {
                    *e = None;
                }
            }
        }
    }
    if let Some(entry) = func.layout.entry_block() {
        m.retain(|&(b, _), _| b != entry);
    }
    m
}

/// `call %Mem{cpy,move,set}(dst, src, iconst n)` for small `n` expands into
/// unaligned load/store chunks — a few `movq`-scale ops instead of a libc
/// call inside a hot loop (rustc emits `ptr::copy_nonoverlapping(_, _, 1)`
/// as a runtime-size `llvm.memcpy`; the len folds to `iconst` only at CLIF
/// level, so lower.rs's const-size inlining can't see it).
///
/// Every load precedes every store, so the same expansion is also correct
/// for overlapping `memmove` (all source bytes are buffered in registers
/// first); the `memset` fill must be an `iconst` so it splats into wider
/// chunk constants. The result value (the dst pointer) aliases the dst arg.
pub fn memcall(func: &mut Function) -> usize {
    /// Largest byte count expanded inline — caps the expansion at eight
    /// 8-byte chunks plus remainders.
    const MAX: u64 = 64;
    let mut done = 0;
    let mut pconst: Option<FxHashMap<(Block, usize), Option<i64>>> = None;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            if func.dfg.insts[i].opcode() != Opcode::Call {
                continue;
            }
            let InstructionData::Call { func_ref: fref, .. } = func.dfg.insts[i] else {
                continue;
            };
            let ExternalName::LibCall(lc) = func.dfg.ext_funcs[fref].name else {
                continue;
            };
            if !matches!(lc, LibCall::Memcpy | LibCall::Memmove | LibCall::Memset) {
                continue;
            }
            let args = func.dfg.inst_args(i).to_vec();
            if args.len() != 3 {
                continue;
            }
            let len = iconst(func, args[2]).or_else(|| {
                if !memcall_param() {
                    return None;
                }
                // A block param every incoming edge passes the same
                // constant (a threaded join left `memcpy(d, s, p)` with
                // `p` = 1 on its only edge). One map, built on first need.
                let ValueDef::Param(pb, j) = func.dfg.value_def(args[2]) else { return None };
                let m = pconst.get_or_insert_with(|| param_consts(func));
                m.get(&(pb, j)).copied().flatten()
            });
            let Some(n) = len.and_then(|k| u64::try_from(k).ok()) else {
                continue;
            };
            if n > MAX {
                continue;
            }
            let (dst, src) = (args[0], args[1]);
            let fill = if lc == LibCall::Memset {
                // Only the low byte is the fill value.
                let Some(f) = iconst(func, src) else { continue };
                (f as u8) as u64
            } else {
                0
            };
            let mut pos = FuncCursor::new(func).at_inst(i);
            let flags = MemFlagsData::new();
            let mut rem = n;
            let mut off = 0i32;
            let mut vals = Vec::new();
            // Decompose into 8/4/2/1-byte chunks.
            let chunks = [
                (8u64, types::I64),
                (4u64, types::I32),
                (2u64, types::I16),
                (1u64, types::I8),
            ];
            while rem > 0 {
                let (sz, ty) = chunks.iter().copied().find(|&(sz, _)| sz <= rem).unwrap();
                let v = if lc == LibCall::Memset {
                    let splat = match sz {
                        8 => 0x0101_0101_0101_0101u64,
                        4 => 0x0101_0101u64,
                        2 => 0x0101u64,
                        _ => 0x01u64,
                    };
                    // Replicate the byte, then sign-extend to the iconst's
                    // expected imm form.
                    let bits = fill * splat;
                    let bits = ((bits << (64 - sz * 8)) as i64) >> (64 - sz * 8);
                    pos.ins().iconst(ty, bits)
                } else {
                    pos.ins().load(ty, flags, src, off)
                };
                vals.push((v, sz));
                rem -= sz;
                off += sz as i32;
            }
            let mut off = 0i32;
            for (v, sz) in vals {
                pos.ins().store(flags, v, dst, off);
                off += sz as i32;
            }
            let res = pos.func.dfg.inst_results(i).to_vec();
            pos.func.dfg.clear_results(i);
            if let Some(r) = res.first() {
                pos.func.dfg.change_to_alias(*r, dst);
            }
            pos.func.layout.remove_inst(i);
            done += 1;
        }
    }
    done
}

/// Distribute `ishl(iadd(x, C), K)` (including nested `ishl(iadd(ishl(a + C, J), b), K)`
/// factored by Cranelift's `shifts.isle:321`) out of load/store address
/// expressions so accesses sharing `(base, terms)` share one pointer and fold
/// the constant byte delta into the memory displacement (`PLIRON_ADDRDIST=1`,
/// opt-in).
///
/// Exact in modular 2's-complement arithmetic:
/// `(((a + C) << J) + (b << L)) << K + off ≡ (a << (J + K)) + (b << (L + K)) + ((C << (J + K)) + off)`.
/// Also canonicalizes `iadd(y, y) << K` to `(y, K + 1)` so an already-computed
/// `ishl(y, K + 1)` in the same block is reused.
/// Only rewrites groups of >= 2 memory ops in the same block where every
/// resulting displacement fits `i32` (and `amode_off_fits` off x64).
pub fn addrdist(func: &mut Function, target: &pliron_cfg::target::Target) -> usize {
    use smallvec::SmallVec;
    let pt = crate::target::ptr_type(target);
    let ptr_bits = pt.bits();
    if ptr_bits != 64 && ptr_bits != 32 {
        return 0;
    }
    let is_x64 = target.is_x64();
    let wrap_add = |a: i64, b: i64| -> i64 {
        if ptr_bits == 64 {
            a.wrapping_add(b)
        } else {
            ((a as i32).wrapping_add(b as i32)) as i64
        }
    };
    let wrap_shl = |c: i64, sh: u32| -> i64 {
        if ptr_bits == 64 {
            c.wrapping_shl(sh)
        } else {
            ((c as i32).wrapping_shl(sh)) as i64
        }
    };
    // Collect up to 2 linear terms `(val, total_shift)` + byte `delta` from `v << sh`.
    fn collect_linear(
        func: &Function,
        pt: Type,
        ptr_bits: u32,
        v: Value,
        sh: u32,
        depth: u8,
        terms: &mut SmallVec<[(Value, u32); 2]>,
        delta: &mut i64,
        wrap_add: &dyn Fn(i64, i64) -> i64,
        wrap_shl: &dyn Fn(i64, u32) -> i64,
    ) -> bool {
        let v = func.dfg.resolve_aliases(v);
        if depth > 0 && func.dfg.value_type(v) == pt {
            if let ValueDef::Result(inst, _) = func.dfg.value_def(v) {
                match func.dfg.insts[inst] {
                    InstructionData::Binary {
                        opcode: Opcode::Ishl,
                        args,
                    } => {
                        if let Some(k) = iconst(func, args[1])
                            && k > 0
                            && sh + (k as u32) < ptr_bits
                        {
                            return collect_linear(
                                func,
                                pt,
                                ptr_bits,
                                args[0],
                                sh + k as u32,
                                depth - 1,
                                terms,
                                delta,
                                wrap_add,
                                wrap_shl,
                            );
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    } => {
                        if let Some(c) = iconst(func, args[1]) {
                            *delta = wrap_add(*delta, wrap_shl(c, sh));
                            return collect_linear(
                                func, pt, ptr_bits, args[0], sh, depth - 1, terms, delta,
                                wrap_add, wrap_shl,
                            );
                        }
                        if let Some(c) = iconst(func, args[0]) {
                            *delta = wrap_add(*delta, wrap_shl(c, sh));
                            return collect_linear(
                                func, pt, ptr_bits, args[1], sh, depth - 1, terms, delta,
                                wrap_add, wrap_shl,
                            );
                        }
                        let a0 = func.dfg.resolve_aliases(args[0]);
                        let a1 = func.dfg.resolve_aliases(args[1]);
                        if a0 == a1 && sh + 1 < ptr_bits {
                            return collect_linear(
                                func, pt, ptr_bits, a0, sh + 1, depth - 1, terms, delta,
                                wrap_add, wrap_shl,
                            );
                        }
                        // Distribute shift across a 2-term sum only if we have room
                        // and at least one branch simplifies further (shift or const).
                        if sh > 0 && terms.is_empty() {
                            let mut t_try = SmallVec::<[(Value, u32); 2]>::new();
                            let mut d_try = *delta;
                            if collect_linear(
                                func, pt, ptr_bits, a0, sh, depth - 1, &mut t_try, &mut d_try,
                                wrap_add, wrap_shl,
                            ) && collect_linear(
                                func, pt, ptr_bits, a1, sh, depth - 1, &mut t_try, &mut d_try,
                                wrap_add, wrap_shl,
                            ) && t_try.len() == 2
                                && (d_try != *delta || t_try.iter().any(|&(_, tk)| tk > sh))
                            {
                                *terms = t_try;
                                *delta = d_try;
                                return true;
                            }
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args,
                    } => {
                        if let Some(c) = iconst(func, args[1]) {
                            *delta = wrap_add(*delta, wrap_shl(c.wrapping_neg(), sh));
                            return collect_linear(
                                func, pt, ptr_bits, args[0], sh, depth - 1, terms, delta,
                                wrap_add, wrap_shl,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        if sh == 0 || terms.len() >= 2 {
            return false;
        }
        terms.push((v, sh));
        true
    }

    let match_shift = |func: &Function, v: Value| -> Option<(SmallVec<[(Value, u32); 2]>, i64)> {
        let v = func.dfg.resolve_aliases(v);
        let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
            return None;
        };
        let (idx_v, k) = match func.dfg.insts[inst] {
            InstructionData::Binary {
                opcode: Opcode::Ishl,
                args,
            } => (
                func.dfg.resolve_aliases(args[0]),
                iconst(func, args[1])?,
            ),
            _ => return None,
        };
        if k <= 0 || k as u32 >= ptr_bits || func.dfg.value_type(idx_v) != pt {
            return None;
        }
        let mut terms = SmallVec::<[(Value, u32); 2]>::new();
        let mut delta = 0i64;
        if !collect_linear(
            func,
            pt,
            ptr_bits,
            idx_v,
            k as u32,
            4,
            &mut terms,
            &mut delta,
            &wrap_add,
            &wrap_shl,
        ) || terms.is_empty()
        {
            return None;
        }
        // Canonical order so `(a<<8) + (b<<5)` and `(b<<5) + (a<<8)` group together.
        if terms.len() == 2 && terms[1] < terms[0] {
            terms.swap(0, 1);
        }
        Some((terms, delta))
    };

    type Key = (Value, SmallVec<[(Value, u32); 2]>);
    let mut total_rw = 0usize;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b in blocks {
        let mut shls: FxHashMap<(Value, u32), (usize, Value)> = FxHashMap::default();
        let mut groups: FxHashMap<Key, Vec<(usize, Inst, i32)>> = FxHashMap::default();
        let mut idx = 0usize;
        for inst in func.layout.block_insts(b) {
            match func.dfg.insts[inst] {
                InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    args,
                } => {
                    if let Some(k) = iconst(func, args[1])
                        && k > 0
                        && (k as u32) < ptr_bits
                    {
                        let r = func.dfg.first_result(inst);
                        if func.dfg.value_type(r) == pt {
                            shls.entry((func.dfg.resolve_aliases(args[0]), k as u32))
                                .or_insert((idx, r));
                        }
                    }
                }
                InstructionData::Load { arg, offset, .. } => {
                    let mem_ty = func.dfg.value_type(func.dfg.first_result(inst));
                    let a = func.dfg.resolve_aliases(arg);
                    if let ValueDef::Result(ai, _) = func.dfg.value_def(a)
                        && let InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args,
                        } = func.dfg.insts[ai]
                    {
                        let off = i64::from(offset);
                        for (bi, si) in [(0, 1), (1, 0)] {
                            let base = func.dfg.resolve_aliases(args[bi]);
                            if func.dfg.value_type(base) != pt {
                                continue;
                            }
                            if let Some((terms, delta)) = match_shift(func, args[si]) {
                                let disp = wrap_add(off, delta);
                                if i32::try_from(disp).is_ok()
                                    && (is_x64 || amode_off_fits(mem_ty, disp))
                                {
                                    groups
                                        .entry((base, terms))
                                        .or_default()
                                        .push((idx, inst, disp as i32));
                                    break;
                                }
                            }
                        }
                    }
                }
                InstructionData::Store { args, offset, .. } => {
                    let mem_ty = func.dfg.value_type(args[0]);
                    let a = func.dfg.resolve_aliases(args[1]);
                    if let ValueDef::Result(ai, _) = func.dfg.value_def(a)
                        && let InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: add_args,
                        } = func.dfg.insts[ai]
                    {
                        let off = i64::from(offset);
                        for (bi, si) in [(0, 1), (1, 0)] {
                            let base = func.dfg.resolve_aliases(add_args[bi]);
                            if func.dfg.value_type(base) != pt {
                                continue;
                            }
                            if let Some((terms, delta)) = match_shift(func, add_args[si]) {
                                let disp = wrap_add(off, delta);
                                if i32::try_from(disp).is_ok()
                                    && (is_x64 || amode_off_fits(mem_ty, disp))
                                {
                                    groups
                                        .entry((base, terms))
                                        .or_default()
                                        .push((idx, inst, disp as i32));
                                    break;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        // Sort winning groups by first-use position for determinism.
        let mut winners: Vec<(Key, Vec<(usize, Inst, i32)>)> = groups
            .into_iter()
            .filter(|(_, uses)| uses.len() >= 2 && uses.iter().any(|&(.., d)| d != 0))
            .collect();
        winners.sort_by_key(|(_, uses)| uses[0].0);
        for ((base, terms), uses) in winners {
            let first_idx = uses[0].0;
            let first_inst = uses[0].1;
            let mut shared = base;
            for (x, k) in terms {
                let sx = match shls.get(&(x, k)) {
                    Some(&(si, sv)) if si < first_idx => sv,
                    _ => {
                        let mut pos = FuncCursor::new(func).at_inst(first_inst);
                        let kc = pos.ins().iconst(pt, k as i64);
                        pos.ins().ishl(x, kc)
                    }
                };
                let mut pos = FuncCursor::new(func).at_inst(first_inst);
                shared = pos.ins().iadd(shared, sx);
            }
            for &(_, inst, disp) in &uses {
                match &mut func.dfg.insts[inst] {
                    InstructionData::Load { arg, offset, .. } => {
                        *arg = shared;
                        *offset = disp.into();
                    }
                    InstructionData::Store { args, offset, .. } => {
                        args[1] = shared;
                        *offset = disp.into();
                    }
                    _ => unreachable!(),
                }
                total_rw += 1;
            }
        }
    }
    total_rw
}

/// Distribute loop-invariant terms out of shifted load/store addresses
/// (`PLIRON_ADDRDIST_INV=1`, opt-in):
///
/// ```text
/// pre:  jump H
/// H(i): t = iadd(inv, ishl(i, J))
///       s = ishl(t, K)
///       a = iadd(base, s)
///       load a
/// ```
///
/// becomes (exact in modular 2's-complement arithmetic):
///
/// ```text
/// pre:  base2 = iadd(base, ishl(inv, K))
///       jump H
/// H(i): x_sh = ishl(i, J + K)    // shared across all rows in the block
///       a2   = iadd(base2, x_sh)
///       load a2
/// ```
///
/// Only hoists into a unique unconditional-`Jump` preheader, and only
/// when `base` and every `inv` term dominate that preheader.
pub fn addrdist_inv(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    target: &pliron_cfg::target::Target,
) -> usize {
    use smallvec::SmallVec;
    let pt = crate::target::ptr_type(target);
    let ptr_bits = pt.bits();
    if ptr_bits != 64 && ptr_bits != 32 {
        return 0;
    }

    struct Cand {
        inst: Inst,
        is_store: bool,
        lp_header: Block,
        pre: Block,
        pre_term: Inst,
        split_brif: bool,
        block: Block,
        base: Value,
        inv_terms: SmallVec<[(Value, u32); 2]>,
        var: Value,
        var_sh: u32,
    }

    fn def_block(func: &Function, v: Value) -> Option<Block> {
        match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
            ValueDef::Result(i, _) => func.layout.inst_block(i),
            ValueDef::Param(b, _) => Some(b),
            _ => None,
        }
    }

    fn collect_shift_inv(
        func: &Function,
        dt: &DominatorTree,
        la: &cranelift_codegen::loop_analysis::LoopAnalysis,
        lp: cranelift_codegen::loop_analysis::Loop,
        pre: Block,
        pt: Type,
        ptr_bits: u32,
        v: Value,
        sh: u32,
        depth: u8,
        inv_terms: &mut SmallVec<[(Value, u32); 2]>,
        var_terms: &mut SmallVec<[(Value, u32); 1]>,
    ) -> bool {
        let v = func.dfg.resolve_aliases(v);
        if func.dfg.value_type(v) != pt {
            return false;
        }
        let Some(db) = def_block(func, v) else {
            return false;
        };
        if !la.is_in_loop(db, lp) {
            if sh == 0 || !dt.block_dominates(db, pre) || inv_terms.len() >= 2 {
                return false;
            }
            inv_terms.push((v, sh));
            return true;
        }
        if depth > 0 {
            if let ValueDef::Result(inst, _) = func.dfg.value_def(v) {
                match func.dfg.insts[inst] {
                    InstructionData::Binary {
                        opcode: Opcode::Ishl,
                        args,
                    } => {
                        if let Some(k) = iconst(func, args[1])
                            && k > 0
                            && sh + (k as u32) < ptr_bits
                        {
                            return collect_shift_inv(
                                func,
                                dt,
                                la,
                                lp,
                                pre,
                                pt,
                                ptr_bits,
                                args[0],
                                sh + (k as u32),
                                depth - 1,
                                inv_terms,
                                var_terms,
                            );
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    } => {
                        let a0 = func.dfg.resolve_aliases(args[0]);
                        let a1 = func.dfg.resolve_aliases(args[1]);
                        if a0 == a1 && sh + 1 < ptr_bits {
                            return collect_shift_inv(
                                func,
                                dt,
                                la,
                                lp,
                                pre,
                                pt,
                                ptr_bits,
                                a0,
                                sh + 1,
                                depth - 1,
                                inv_terms,
                                var_terms,
                            );
                        }
                        if sh > 0 && var_terms.is_empty() && inv_terms.len() < 2 {
                            let mut inv_try = inv_terms.clone();
                            let mut var_try = var_terms.clone();
                            if collect_shift_inv(
                                func,
                                dt,
                                la,
                                lp,
                                pre,
                                pt,
                                ptr_bits,
                                a0,
                                sh,
                                depth - 1,
                                &mut inv_try,
                                &mut var_try,
                            ) && collect_shift_inv(
                                func,
                                dt,
                                la,
                                lp,
                                pre,
                                pt,
                                ptr_bits,
                                a1,
                                sh,
                                depth - 1,
                                &mut inv_try,
                                &mut var_try,
                            ) {
                                *inv_terms = inv_try;
                                *var_terms = var_try;
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if sh == 0 || var_terms.len() >= 1 {
            return false;
        }
        var_terms.push((v, sh));
        true
    }

    let mut cands: Vec<Cand> = Vec::new();
    {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        for lp in la.loops() {
            let h = la.loop_header(lp);
            let mut pre: Option<(Block, Inst, bool)> = None;
            let mut bad_pre = false;
            for pred in cfg.pred_iter(h) {
                if la.is_in_loop(pred.block, lp) {
                    continue;
                }
                let op = func.dfg.insts[pred.inst].opcode();
                let split_brif = match op {
                    Opcode::Jump => false,
                    Opcode::Brif => {
                        let InstructionData::Brif {
                            blocks: [bt, be],
                            ..
                        } = func.dfg.insts[pred.inst]
                        else {
                            bad_pre = true;
                            break;
                        };
                        if bt.block(&func.dfg.value_lists) == be.block(&func.dfg.value_lists) {
                            bad_pre = true;
                            break;
                        }
                        true
                    }
                    _ => {
                        bad_pre = true;
                        break;
                    }
                };
                if pre.is_some() || !dt.block_dominates(pred.block, h) {
                    bad_pre = true;
                    break;
                }
                pre = Some((pred.block, pred.inst, split_brif));
            }
            if bad_pre {
                continue;
            }
            let Some((pre, pre_term, split_brif)) = pre else {
                continue;
            };
            let is_inv = |v: Value| -> bool {
                let v = func.dfg.resolve_aliases(v);
                def_block(func, v)
                    .is_some_and(|db| !la.is_in_loop(db, lp) && dt.block_dominates(db, pre))
            };
            for b in func.layout.blocks() {
                if la.innermost_loop(b) != Some(lp) {
                    continue;
                }
                for inst in func.layout.block_insts(b) {
                    let (addr, is_store) = match func.dfg.insts[inst] {
                        InstructionData::Load {
                            opcode: Opcode::Load,
                            arg,
                            ..
                        } => (arg, false),
                        InstructionData::Store {
                            opcode: Opcode::Store,
                            args,
                            ..
                        } => (args[1], true),
                        _ => continue,
                    };
                    let a = func.dfg.resolve_aliases(addr);
                    let ValueDef::Result(ai, _) = func.dfg.value_def(a) else {
                        continue;
                    };
                    let InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    } = func.dfg.insts[ai]
                    else {
                        continue;
                    };
                    let (a0, a1) = (
                        func.dfg.resolve_aliases(args[0]),
                        func.dfg.resolve_aliases(args[1]),
                    );
                    let pairs = [(a0, a1), (a1, a0)];
                    for (base, sh_cand) in pairs {
                        if !is_inv(base) || func.dfg.value_type(base) != pt {
                            continue;
                        }
                        let ValueDef::Result(si, _) = func.dfg.value_def(sh_cand) else {
                            continue;
                        };
                        let InstructionData::Binary {
                            opcode: Opcode::Ishl,
                            args: sargs,
                        } = func.dfg.insts[si]
                        else {
                            continue;
                        };
                        let Some(k) = iconst(func, sargs[1]) else {
                            continue;
                        };
                        if k <= 0 || (k as u32) >= ptr_bits {
                            continue;
                        }
                        let mut inv_terms = SmallVec::<[(Value, u32); 2]>::new();
                        let mut var_terms = SmallVec::<[(Value, u32); 1]>::new();
                        if collect_shift_inv(
                            func,
                            dt,
                            la,
                            lp,
                            pre,
                            pt,
                            ptr_bits,
                            sargs[0],
                            k as u32,
                            4,
                            &mut inv_terms,
                            &mut var_terms,
                        ) && !inv_terms.is_empty()
                            && var_terms.len() == 1
                        {
                            inv_terms.sort_unstable_by_key(|&(v, s)| (v.as_u32(), s));
                            let (var, var_sh) = var_terms[0];
                            cands.push(Cand {
                                inst,
                                is_store,
                                lp_header: h,
                                pre,
                                pre_term,
                                split_brif,
                                block: b,
                                base,
                                inv_terms,
                                var,
                                var_sh,
                            });
                            break;
                        }
                    }
                }
            }
        }
    }

    if cands.is_empty() {
        return 0;
    }

    let mut split_map: FxHashMap<(Block, Block), (Block, Inst)> = FxHashMap::default();
    let mut base_cache: FxHashMap<(Block, Value, SmallVec<[(Value, u32); 2]>), Value> =
        FxHashMap::default();
    let mut shl_cache: FxHashMap<(Block, Value, u32), Value> = FxHashMap::default();

    // Note: `x_sh` is inserted at the top of `b` (or right after `var`'s def
    // when `var` is defined in `b`), so it dominates every candidate in `b`
    // and any later `ishl(var, var_sh)` in the same block is CSE'd by `dgvn`.
    let mut n = 0usize;
    for c in cands {
        let (pre, pre_term) = if c.split_brif {
            *split_map
                .entry((c.pre, c.lp_header))
                .or_insert_with(|| {
                    let ph = func.dfg.make_block();
                    func.layout.insert_block(ph, c.lp_header);
                    let dest_idx = func.dfg.insts[c.pre_term]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .position(|bc| bc.block(&func.dfg.value_lists) == c.lp_header)
                        .expect("brif targets loop header");
                    let args: Vec<cranelift_codegen::ir::BlockArg> = func.dfg.insts[c.pre_term]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        [dest_idx]
                        .args(&func.dfg.value_lists)
                        .collect();
                    let dfg = &mut func.dfg;
                    let bcm = &mut dfg.insts[c.pre_term]
                        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                        [dest_idx];
                    bcm.set_block(ph, &mut dfg.value_lists);
                    bcm.clear(&mut dfg.value_lists);
                    let mut cur = FuncCursor::new(func).at_bottom(ph);
                    let j = cur.ins().jump(c.lp_header, &args);
                    (ph, j)
                })
        } else {
            (c.pre, c.pre_term)
        };
        let base_key = (pre, c.base, c.inv_terms.clone());
        let base2 = if let Some(&v) = base_cache.get(&base_key) {
            v
        } else {
            let mut cur = FuncCursor::new(func).at_inst(pre_term);
            let mut acc = c.base;
            for &(iv, sh) in &c.inv_terms {
                let s = cur.ins().ishl_imm_u(iv, sh as i64);
                acc = cur.ins().iadd(acc, s);
            }
            base_cache.insert(base_key, acc);
            acc
        };
        let shl_key = (c.block, c.var, c.var_sh);
        let x_sh = if let Some(&v) = shl_cache.get(&shl_key) {
            v
        } else {
            let v = match func.dfg.value_def(c.var) {
                ValueDef::Result(di, _) if func.layout.inst_block(di) == Some(c.block) => {
                    let mut cur = FuncCursor::new(func).after_inst(di);
                    cur.ins().ishl_imm_u(c.var, c.var_sh as i64)
                }
                _ => {
                    let mut cur = FuncCursor::new(func).at_first_inst(c.block);
                    cur.ins().ishl_imm_u(c.var, c.var_sh as i64)
                }
            };
            shl_cache.insert(shl_key, v);
            v
        };
        let mut cur = FuncCursor::new(func).at_inst(c.inst);
        let new_addr = cur.ins().iadd(base2, x_sh);
        match &mut func.dfg.insts[c.inst] {
            InstructionData::Load { arg, .. } if !c.is_store => *arg = new_addr,
            InstructionData::Store { args, .. } if c.is_store => args[1] = new_addr,
            _ => unreachable!(),
        }
        n += 1;
    }
    if n > 0 {
        an.invalidate(func);
    }
    n
}

#[cfg(test)]
mod tests {
    /// `emit_key` reduces a key's constant to the width of the `iconst` it
    /// emits: the sum is kept in an i64 and can exceed an i32's range.
    #[test]
    fn emit_key_constants_fit_their_type() {
        use crate::proots::Key;
        use cranelift_codegen::ir::{Signature, UserFuncName};
        use cranelift_codegen::isa::CallConv;
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(cranelift_codegen::ir::AbiParam::new(types::I32));
        sig.returns.push(cranelift_codegen::ir::AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        func.layout.append_block(b0);
        let v0 = func.dfg.append_block_param(b0, types::I32);
        let mut order = Vec::new();
        let key = Key::A(types::I32, std::rc::Rc::new(Key::V(v0)), 0x1_0000_0008);
        let r = emit_key(&mut func, &mut order, &key).unwrap();
        for i in order {
            func.layout.append_inst(i, b0);
        }
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        cur.ins().return_(&[r]);
        let mut b = cranelift_codegen::settings::builder();
        cranelift_codegen::settings::Configurable::enable(&mut b, "enable_verifier").unwrap();
        cranelift_codegen::verifier::verify_function(&func, &cranelift_codegen::settings::Flags::new(b))
            .unwrap_or_else(|e| panic!("{e}\n{}", func.display()));
    }

    use super::*;
    use cranelift_codegen::ir::{AbiParam, ExtFuncData, MemFlagsData, Signature, UserFuncName};
    use cranelift_codegen::isa::CallConv;

    /// Unreachable blocks may hold cyclic defs: `trivp`-style param
    /// removal on a dead loop aliased the header param to its own
    /// back-edge `iadd`. `lin_flat` (feeding `icmpk`) followed `v15 = v6 +
    /// 16 = v15 + 16 …` forever — rustc's `--test` harness for UI
    /// `test-case-on-use-item-129765.rs` hung. The visit budget bails.
    #[test]
    fn lin_flat_bails_on_alias_cycle_in_dead_code() {
        let src = "function %f() {
        block0:
            jump block5
        block3:
            v8 = iconst.i64 8
            v13 = icmp.i64 eq v6, v8
            brif v13, block5, block4
        block4:
            v14 = iconst.i64 16
            v15 = iadd.i64 v6, v14
            v6 -> v15
            v16 = iconst.i64 0
            v17 = icmp ne v15, v16
            jump block3
        block5:
            return
        }";
        let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let t = std::time::Instant::now();
        assert!(lin_flat(&func, Value::from_u32(15), 0).is_none());
        assert!(t.elapsed() < std::time::Duration::from_millis(100));
        // An ordinary chain still folds: `v0 + 1 + 1`.
        let short = "function %g(i64) -> i64 {
        block0(v0: i64):
            v1 = iconst.i64 1
            v2 = iadd v0, v1
            v3 = iadd v2, v1
            return v3
        }";
        let g = cranelift_reader::parse_functions(short).unwrap().remove(0);
        let (terms, k, consumed) = lin_flat(&g, Value::from_u32(3), 0).unwrap();
        assert_eq!((terms, k, consumed), (vec![(Value::from_u32(0), 1)], 2, 2));
    }

    /// `call %Memcpy(dst, src, iconst 8)` becomes `load.i64; store.i64`
    /// with the dst pointer aliased to the call's result.
    #[test]
    fn memcall_inlines_const_copy() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let dst = func.dfg.append_block_param(entry, types::I64);
        let src = func.dfg.append_block_param(entry, types::I64);

        let mut msig = Signature::new(CallConv::Fast);
        msig.params = vec![AbiParam::new(types::I64); 3];
        msig.returns.push(AbiParam::new(types::I64));
        let sref = func.import_signature(msig);
        let fref = func.import_function(ExtFuncData {
            name: ExternalName::LibCall(LibCall::Memcpy),
            signature: sref,
            colocated: false,
            patchable: false,
        });

        let ci = {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let n = cur.ins().iconst(types::I64, 8);
            cur.ins().call(fref, &[dst, src, n])
        };
        let r = func.dfg.first_result(ci);
        FuncCursor::new(&mut func)
            .at_bottom(entry)
            .ins()
            .return_(&[r]);

        assert_eq!(memcall(&mut func), 1);
        let insts: Vec<Inst> = func.layout.block_insts(entry).collect();
        assert_eq!(
            insts
                .iter()
                .map(|&i| func.dfg.insts[i].opcode())
                .collect::<Vec<_>>(),
            [Opcode::Iconst, Opcode::Load, Opcode::Store, Opcode::Return]
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("memcall produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `a`'s only edge feeds it `b`'s param and `b`'s only edge feeds it
    /// `a`'s: dropping both maps each param onto the other, a replacement
    /// cycle with no survivor — the old chase left `w` on a dropped param
    /// and `remove_block_param` detached it under the icmp uses (stage2
    /// ICE'd `argument v… is not attached` on rustc_middle et al). Phase A
    /// now refuses the second mapping (`resolves_to`, seed 30177), so one
    /// param merges into the other and exactly one survives.
    #[test]
    fn cyclic_param_drops_keep_a_survivor() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let a = func.dfg.make_block();
        let b = func.dfg.make_block();
        for blk in [entry, a, b] {
            func.layout.append_block(blk);
        }
        let pa = func.dfg.append_block_param(a, types::I64);
        let pb = func.dfg.append_block_param(b, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(a);
        let one = cur.ins().iconst(types::I64, 1);
        cur.ins().icmp(IntCC::NotEqual, pa, one);
        cur.ins().jump(b, &[pa.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b);
        let two = cur.ins().iconst(types::I64, 2);
        cur.ins().icmp(IntCC::NotEqual, pb, two);
        cur.ins().jump(a, &[pb.into()]);

        sameargs(&mut func);
        // The two blocks only reach each other, so they are unreachable,
        // and `webmerge` now leaves unreachable blocks alone
        // (`webmerge_skips_unreachable_self_loop`): both params stay.
        // What this test still pins is that nothing is detached under
        // its uses.
        assert!(
            (1..=2).contains(&(func.dfg.block_params(a).len() + func.dfg.block_params(b).len())),
            "{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("sameargs produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `x + uextend(icmp)` becomes `select icmp, x + 1, x` on x64 (the
    /// `offset += is_less` idiom — `setb`+`movzbq`+`add` vs `lea`+`cmov`),
    /// and stays an add elsewhere where `add x, w, uxtb` already fuses.
    #[test]
    fn bool_add_becomes_select_on_x64() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let a = func.dfg.append_block_param(entry, types::I64);
        let b = func.dfg.append_block_param(entry, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let c = cur.ins().icmp(IntCC::SignedLessThan, a, b);
        let z = cur.ins().uextend(types::I64, c);
        let s = cur.ins().iadd(a, z);
        let d = cur.ins().isub(s, z);
        // unsigned bools stay as `iadd x, uextend(icmp)` on x64 — isel
        // fuses them into `cmp`+`adc`/`sbb` off CF.
        let cu = cur.ins().icmp(IntCC::UnsignedLessThan, a, b);
        let zu = cur.ins().uextend(types::I64, cu);
        let e = cur.ins().iadd(d, zu);
        cur.ins().return_(&[e]);

        let sels = |f: &Function| {
            f.layout
                .blocks()
                .flat_map(|b| f.layout.block_insts(b))
                .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Select)
                .count()
        };
        let mut f2 = func.clone();
        assert_eq!(run(&mut func, true), 2);
        assert_eq!(sels(&func), 2);
        assert_eq!(run(&mut f2, false), 0);
        assert_eq!(sels(&f2), 0);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!(
                "bool_add select produced invalid IR: {e}\n{}",
                func.display()
            );
        }
    }

    /// `select (x-5 != k), (select (x+3 == k), 1, 0) + 2, sel(..)` — the
    /// `x-5 == k` fact on the false arm refutes `x+3 == k` there, so the
    /// nested select collapses to 0; then the dead `select(p1,1,0)`
    /// leaves `+2` merging into `select(p1,3,2)`.
    #[test]
    fn arm_fact_folds_correlated_selects() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I8));
        sig.params.push(AbiParam::new(types::I8));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let x = func.dfg.append_block_param(entry, types::I8);
        let k = func.dfg.append_block_param(entry, types::I8);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let three = cur.ins().iconst(types::I8, 3);
        let x3 = cur.ins().iadd(x, three);
        let p1 = cur.ins().icmp(IntCC::Equal, x3, k);
        let one = cur.ins().iconst(types::I64, 1);
        let zero = cur.ins().iconst(types::I64, 0);
        let a1 = cur.ins().select(p1, one, zero);
        let five = cur.ins().iconst(types::I8, 5);
        let xm5 = cur.ins().isub(x, five);
        let p2 = cur.ins().icmp(IntCC::NotEqual, xm5, k);
        let two = cur.ins().iconst(types::I64, 2);
        let a12 = cur.ins().iadd(a1, two);
        let r = cur.ins().select(p2, a12, a1);
        cur.ins().return_(&[r]);

        run(&mut func, false);
        // The outer select's false arm must be the constant 0, and its
        // true arm `select(p1, 3, 2)` — adjacent consts for `csinc`.
        let ret = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Return)
            .unwrap();
        let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: ra,
        } = func.dfg.insts[func
            .dfg
            .value_def(func.dfg.inst_args(ret)[0])
            .inst()
            .unwrap()]
        else {
            panic!("outer select missing\n{}", func.display())
        };
        assert_eq!(iconst(&func, ra[2]), Some(0), "{}", func.display());
        let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: ta,
        } = func.dfg.insts[func.dfg.value_def(ra[1]).inst().unwrap()]
        else {
            panic!("true arm not a select\n{}", func.display())
        };
        assert_eq!(iconst(&func, ta[1]), Some(3));
        assert_eq!(iconst(&func, ta[2]), Some(2));
        assert_eq!(
            func.dfg.resolve_aliases(ta[0]),
            func.dfg.resolve_aliases(p1)
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("arm_fact fold produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `((x & m1) | c1) & m2 | c2` collapses to `band x, m1&m2` +
    /// `bor ((c1&m2)|c2)` — the packed-enum field-merge shape. `ishl` of
    /// constants counts as a constant operand.
    #[test]
    fn bitmerge_collapses_field_chain() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let x = func.dfg.append_block_param(entry, types::I64);

        // (x & -65281) | (1<<8), then (& -256) | (1<<0) — the
        // ParseIntError tag/field inserts from parse_only.
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let m1 = cur.ins().iconst(types::I64, -65281);
        let b1 = cur.ins().band(x, m1);
        let one8 = cur.ins().iconst(types::I8, 1);
        let e1 = cur.ins().uextend(types::I64, one8);
        let sh8 = cur.ins().iconst(types::I64, 8);
        let c1 = cur.ins().ishl(e1, sh8);
        let o1 = cur.ins().bor(b1, c1);
        let m2 = cur.ins().iconst(types::I64, -256);
        let b2 = cur.ins().band(o1, m2);
        let sh0 = cur.ins().iconst(types::I64, 0);
        let c2 = cur.ins().ishl(e1, sh0);
        let o2 = cur.ins().bor(b2, c2);
        cur.ins().return_(&[o2]);

        run(&mut func, false);
        // Must collapse to `band x, -65536` then `bor , 257` — the ret's
        // arg is a `bor` over a `band`, no surviving intermediate links.
        let ret = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Return)
            .unwrap();
        let rv = func.dfg.inst_args(ret)[0];
        let InstructionData::Binary {
            opcode: Opcode::Bor,
            args: ba,
        } = func.dfg.insts[func.dfg.resolved_value_def(rv).inst().unwrap()]
        else {
            panic!("result not a bor\n{}", func.display())
        };
        assert_eq!(
            ceval(&func, ba[1], 6).or_else(|| ceval(&func, ba[0], 6)),
            Some(257),
            "{}",
            func.display()
        );
        let band_v = if ceval(&func, ba[1], 6).is_some() {
            ba[0]
        } else {
            ba[1]
        };
        let InstructionData::Binary {
            opcode: Opcode::Band,
            args: aa,
        } = func.dfg.insts[func.dfg.value_def(band_v).inst().unwrap()]
        else {
            panic!("inner op not a band\n{}", func.display())
        };
        let m = ceval(&func, aa[1], 6)
            .or_else(|| ceval(&func, aa[0], 6))
            .unwrap();
        assert_eq!(m, 0xffff_ffff_ffff_0000);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("bitmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `band (band x,-16),1` where the inner band has a *second* use —
    /// `bitmerge` can't merge the shared chain, but `bandk` still
    /// rewrites the outer to `band x,0` → `iconst 0` (rustc's aligned
    /// frame base feeding a niche `&1` decode). The inner band keeps
    /// its other use.
    #[test]
    fn bandk_multiuse_inner_folds_zero() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let x = func.dfg.append_block_param(entry, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let m = cur.ins().iconst(types::I64, -16);
        let inner = cur.ins().band(x, m);
        let one = cur.ins().iconst(types::I64, 1);
        let outer = cur.ins().band(inner, one); // -> band x,0 -> iconst 0
        let sum = cur.ins().iadd(inner, outer); // inner's second use
        cur.ins().return_(&[sum]);

        run(&mut func, false);
        // The shared inner band survives; the `&1` became `iconst 0`,
        // so the ret's arg is `iadd (band x,-16), 0`.
        let ret = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Return)
            .unwrap();
        let rv = func.dfg.inst_args(ret)[0];
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = func.dfg.insts[func.dfg.resolved_value_def(rv).inst().unwrap()]
        else {
            panic!("sum not an iadd\n{}", func.display())
        };
        assert!(
            ceval(&func, args[0], 6) == Some(0) || ceval(&func, args[1], 6) == Some(0),
            "{}",
            func.display()
        );
    }

    /// `band (stack_addr ss),1` on an 8-aligned slot is `iconst 0` —
    /// rustc's `(&place as usize) & tag` niche decode. The same mask
    /// on an `iadd stack_addr, +8` (offset keeps alignment) folds too.
    #[test]
    fn bandk_stack_addr_align_folds_zero() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let ss = func.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            48,
            3, // align_shift → 8-byte aligned
        ));

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        let one = cur.ins().iconst(types::I64, 1);
        let tag = cur.ins().band(addr, one); // -> iconst 0
        cur.ins().return_(&[tag]);

        run(&mut func, false);
        let ret = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Return)
            .unwrap();
        let rv = func.dfg.inst_args(ret)[0];
        assert_eq!(ceval(&func, rv, 6), Some(0), "{}", func.display());
    }

    /// `imul (imul x, c1), c2` reassociates to `imul x, c1·c2`, and a
    /// product of 1 (the `div_u128_const` `(x-r)·d⁻¹` quotient rescaled by
    /// `d`) aliases the inner operand away entirely — for i128 too, where
    /// constants are `iconcat` pairs.
    #[test]
    fn imul_const_chain_reassociates() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I128));
        sig.returns.push(AbiParam::new(types::I128));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let x = func.dfg.append_block_param(entry, types::I128);

        // `x · d⁻¹ · d` — the divconst quotient shape. d=7,
        // d⁻¹ = 0x6db6db6db6db6db6db6db6db6db6db7 mod 2^128.
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let il = cur.ins().iconst(types::I64, 0x6db6db6db6db6db7u64 as i64);
        let ih = cur.ins().iconst(types::I64, 0xb6db6db6db6db6dbu64 as i64);
        let inv = cur.ins().iconcat(il, ih);
        let q = cur.ins().imul(x, inv);
        let sl = cur.ins().iconst(types::I64, 7);
        let sh = cur.ins().iconst(types::I64, 0);
        let seven = cur.ins().iconcat(sl, sh);
        let r = cur.ins().imul(q, seven);
        cur.ins().return_(&[r]);

        run(&mut func, false);
        let ret = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Return)
            .unwrap();
        let rv = func.dfg.resolve_aliases(func.dfg.inst_args(ret)[0]);
        // The whole `(x-0)·inv·7` chain must collapse to `x` itself.
        assert_eq!(rv, func.dfg.resolve_aliases(x), "{}", func.display());
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("imul reassoc produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A dominated diamond arm recomputing an inst its dominator already
    /// emitted aliases the dominating def (`i+1` on each looprot/punroll
    /// edge); a sibling-arm copy with no dominator must be left alone.
    #[test]
    fn dgvn_aliases_dominated_dup_only() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let head = func.dfg.make_block();
        let taken = func.dfg.make_block();
        let merge = func.dfg.make_block();
        for b in [head, taken, merge] {
            func.layout.append_block(b);
        }
        let i = func.dfg.append_block_param(head, types::I64);
        let p = func.dfg.append_block_param(head, types::I64);
        let acc = func.dfg.append_block_param(merge, types::I64);

        let (cond, i1) = {
            let mut cur = FuncCursor::new(&mut func).at_bottom(head);
            let one = cur.ins().iconst(types::I64, 1);
            let i1 = cur.ins().iadd(i, one);
            let p1 = cur.ins().iadd(p, one);
            let cond = cur.ins().icmp(IntCC::UnsignedLessThan, i1, p1);
            cur.ins().brif(cond, taken, &[], merge, &[i1.into()]);
            (cond, i1)
        };
        let _ = cond;
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(taken);
            let one = cur.ins().iconst(types::I64, 1);
            let i1dup = cur.ins().iadd(i, one);
            cur.ins().jump(merge, &[i1dup.into()]);
        }
        FuncCursor::new(&mut func)
            .at_bottom(merge)
            .ins()
            .return_(&[acc]);

        // Both the `iconst 1` copy and the `iadd` copy alias away.
        let cfg = ControlFlowGraph::with_function(&func);
        let dt = DominatorTree::with_function(&func, &cfg);
        assert_eq!(dgvn(&mut func, &dt), 2);
        // The dominated copy's result now resolves to `i1`.
        let arg = func.dfg.insts[func.layout.last_inst(taken).unwrap()]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[0]
            .args(&func.dfg.value_lists)
            .next()
            .and_then(|a| match a {
                BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                _ => None,
            });
        assert_eq!(arg, Some(i1));
    }

    /// Complementary `load.notrap (select c, pa, pb)` /
    /// `load.notrap (select c, pb, pa)` — the pair dereferences both
    /// addresses unconditionally, so each folds to a select of two
    /// shared speculative loads.
    #[test]
    fn loadsel_speculates_complementary_pair() {
        let mut func = loadsel_func(MemFlagsData::new().with_notrap(), true, 0, false);
        let entry = func.layout.entry_block().unwrap();
        assert!(run(&mut func, true) > 0);
        let ops: Vec<Opcode> = func
            .layout
            .block_insts(entry)
            .map(|i| func.dfg.insts[i].opcode())
            .collect();
        assert_eq!(
            ops,
            [
                Opcode::Select,
                Opcode::Load,
                Opcode::Load,
                Opcode::Select,
                Opcode::Select,
                Opcode::Select,
                Opcode::Iadd,
                Opcode::Return,
            ],
            "{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("loadsel produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A lone `load (select …)` may only speculatively dereference the
    /// selected arm — without the complementary sibling the non-taken
    /// arm could fault, so nothing is rewritten. Same for a
    /// trap-checked pair.
    #[test]
    fn loadsel_needs_sibling_and_notrap() {
        for (flags, sibling) in [
            (MemFlagsData::new().with_notrap(), false),
            (MemFlagsData::new(), true),
        ] {
            let mut func = loadsel_func(flags, sibling, 0, false);
            let entry = func.layout.entry_block().unwrap();
            run(&mut func, true);
            let ops: Vec<Opcode> = func
                .layout
                .block_insts(entry)
                .map(|i| func.dfg.insts[i].opcode())
                .collect();
            assert_eq!(
                ops.iter().filter(|&&o| o == Opcode::Load).count(),
                if sibling { 2 } else { 1 },
                "{}",
                func.display()
            );
            // Every surviving load still addresses a select — no
            // speculative value-selects were introduced.
            assert!(
                func.layout.block_insts(entry).all(|i| {
                    match func.dfg.insts[i] {
                        InstructionData::Load { arg, .. } => {
                            func.dfg.insts[func.dfg.resolved_value_def(arg).inst().unwrap()]
                                .opcode()
                                == Opcode::Select
                        }
                        _ => true,
                    }
                }),
                "{}",
                func.display()
            );
        }
    }

    /// A sibling at another offset (`*sel` vs `sel->field`) or an
    /// extending load names different bytes than the rewritten pair
    /// would read — the pair must stay as is (miscompiled
    /// `core::slice::sort::shared::smallsort::swap_if_less`, found by
    /// `clif-check report --check` over the std corpus).
    #[test]
    fn loadsel_needs_matching_offset_and_plain_load() {
        for (sib_off, narrow) in [(16, false), (0, true)] {
            let mut func = loadsel_func(MemFlagsData::new().with_notrap(), true, sib_off, narrow);
            let entry = func.layout.entry_block().unwrap();
            run(&mut func, true);
            let selects_feeding_loads = func
                .layout
                .block_insts(entry)
                .filter(|&i| match func.dfg.insts[i] {
                    InstructionData::Load { arg, .. } => {
                        func.dfg.insts[func.dfg.resolved_value_def(arg).inst().unwrap()].opcode()
                            == Opcode::Select
                    }
                    _ => false,
                })
                .count();
            assert_eq!(selects_feeding_loads, 2, "off={sib_off} narrow={narrow}\n{}", func.display());
        }
    }

    /// `select c, pa, pb; *sel` ×2 (the second with swapped arms, at
    /// `sib_off`, a `uload8` if `narrow`), sum.
    fn loadsel_func(flags: MemFlagsData, sibling: bool, sib_off: i32, narrow: bool) -> Function {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params = vec![
            AbiParam::new(types::I64),
            AbiParam::new(types::I64),
            AbiParam::new(types::I8),
        ];
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let pa = func.dfg.append_block_param(entry, types::I64);
        let pb = func.dfg.append_block_param(entry, types::I64);
        let c = func.dfg.append_block_param(entry, types::I8);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let s1 = cur.ins().select(c, pa, pb);
        let l1 = cur.ins().load(types::I64, flags.clone(), s1, 0);
        let l2 = if sibling {
            let s2 = cur.ins().select(c, pb, pa);
            if narrow {
                cur.ins().uload8(types::I64, flags, s2, sib_off)
            } else {
                cur.ins().load(types::I64, flags, s2, sib_off)
            }
        } else {
            cur.ins().iconst(types::I64, 0)
        };
        let r = cur.ins().iadd(l1, l2);
        cur.ins().return_(&[r]);
        func
    }

    /// `brif (icmp ult (ireduce.i8 (uload8.i64 p)), -128)` — the UTF-8
    /// ASCII test — becomes `brif (band load, 0x80)` on the wide load
    /// value with the arms swapped (bit set == multibyte), so isel emits
    /// one `tbnz`. The compare, reduce, and constant all die.
    #[test]
    fn sgntest_lead_byte() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let ascii = func.dfg.make_block();
        let multi = func.dfg.make_block();
        for blk in [entry, ascii, multi] {
            func.layout.append_block(blk);
        }
        let p = func.dfg.append_block_param(entry, types::I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let w = cur
            .ins()
            .uload8(types::I64, MemFlagsData::new().with_notrap(), p, 0);
        let b8 = cur.ins().ireduce(types::I8, w);
        let k = cur.ins().iconst(types::I8, -128);
        let c = cur.ins().icmp(IntCC::UnsignedLessThan, b8, k);
        cur.ins().brif(c, ascii, &[], multi, &[]);
        for (i, blk) in [ascii, multi].iter().enumerate() {
            let mut cur = FuncCursor::new(&mut func).at_bottom(*blk);
            let r = cur.ins().iconst(types::I64, i as i64);
            cur.ins().return_(&[r]);
        }

        assert_eq!(sgntest(&mut func), 1);
        let ops: Vec<Opcode> = func
            .layout
            .block_insts(entry)
            .map(|i| func.dfg.insts[i].opcode())
            .collect();
        assert_eq!(
            ops,
            [Opcode::Uload8, Opcode::Iconst, Opcode::Band, Opcode::Brif],
            "{}",
            func.display()
        );
        let br = func.layout.block_insts(entry).last().unwrap();
        let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[br] else {
            panic!()
        };
        // Band operand is the load itself; then/else swapped.
        let InstructionData::Binary { args, .. } =
            func.dfg.insts[func.dfg.value_def(arg).inst().unwrap()]
        else {
            panic!()
        };
        assert_eq!(func.dfg.resolve_aliases(args[0]), w);
        assert_eq!(
            blocks[0].block(&func.dfg.value_lists),
            multi,
            "{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("sgntest produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `brif (icmp slt x, 0)` keeps the same arm order — bit set is the
    /// then-edge — and the mask lands on a positive `1 << 63`… no: on
    /// i32 the sign bit is still one stored bit only via i64, so the
    /// fold emits `band.i32 x, MIN` — not fused, but never worse.
    #[test]
    fn sgntest_sign_bit_i32() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let neg = func.dfg.make_block();
        let pos = func.dfg.make_block();
        for blk in [entry, neg, pos] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let z = cur.ins().iconst(types::I32, 0);
        let c = cur.ins().icmp(IntCC::SignedLessThan, x, z);
        cur.ins().brif(c, neg, &[], pos, &[]);
        for (i, blk) in [neg, pos].iter().enumerate() {
            let mut cur = FuncCursor::new(&mut func).at_bottom(*blk);
            let r = cur.ins().iconst(types::I64, i as i64);
            cur.ins().return_(&[r]);
        }

        assert_eq!(sgntest(&mut func), 1);
        let ops: Vec<Opcode> = func
            .layout
            .block_insts(entry)
            .map(|i| func.dfg.insts[i].opcode())
            .collect();
        assert_eq!(
            ops,
            [Opcode::Iconst, Opcode::Band, Opcode::Brif],
            "{}",
            func.display()
        );
        // Same arm order: the sign bit *is* the predicate.
        let br = func.layout.block_insts(entry).last().unwrap();
        let InstructionData::Brif { blocks, .. } = func.dfg.insts[br] else {
            panic!()
        };
        assert_eq!(blocks[0].block(&func.dfg.value_lists), neg);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("sgntest produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A range test that is *not* one bit (`x <u 96` on an i8) is left
    /// alone — it needs real compare semantics, not a mask.
    #[test]
    fn sgntest_skips_range() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I8));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let a = func.dfg.make_block();
        let b = func.dfg.make_block();
        for blk in [entry, a, b] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I8);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k = cur.ins().iconst(types::I8, 96);
        let c = cur.ins().icmp(IntCC::UnsignedLessThan, x, k);
        cur.ins().brif(c, a, &[], b, &[]);
        for blk in [a, b] {
            let mut cur = FuncCursor::new(&mut func).at_bottom(blk);
            let r = cur.ins().iconst(types::I64, 0);
            cur.ins().return_(&[r]);
        }
        assert_eq!(sgntest(&mut func), 0);
    }

    /// Two preds pass `x + 8` to a merge param, but through different
    /// def chains (`iadd x,8` vs `iadd(isub x,4),12`). The congruence is
    /// transitive, so neither literal-equality `sameargs` nor one-level
    /// `arg_shape` `arghoist` can see it. The param drops and `x + 8` is
    /// materialized once at the merge head.
    #[test]
    fn webmerge_congruent_deltas() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let p2 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, p2, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let ps = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], p2, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        let k1 = cur.ins().iconst(types::I64, 8);
        let j1 = cur.ins().iadd(x, k1);
        cur.ins().jump(s, &[j1.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p2);
        // A different def chain — `iadd(isub x, 4), 12` — same class
        // (x, 8). `arghoist`'s shape key can't see through it.
        let four = cur.ins().iconst(types::I64, 4);
        let m1 = cur.ins().isub(x, four);
        let twelve = cur.ins().iconst(types::I64, 12);
        let j2 = cur.ins().iadd(m1, twelve);
        cur.ins().jump(s, &[j2.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().iadd(ps, one);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 1);
        assert!(func.dfg.block_params(s).is_empty());
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A dead self-loop `dead(p): v = band p, K; jump dead(v)`: the only
    /// edge into `dead` passes a value computed from `p`, so the slot is
    /// "uniform" and its key mentions `p`. Materializing it at the head
    /// made `p' = band p', K` (cranelift-codegen `Vec::extend_trusted`
    /// under self-hosting; `mask01` then removed the definition and left
    /// its uses). Unreachable blocks are left alone.
    #[test]
    fn webmerge_skips_unreachable_self_loop() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let dead = func.dfg.make_block();
        for blk in [entry, dead] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let p = func.dfg.append_block_param(dead, types::I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        cur.ins().return_(&[x]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(dead);
        let k = cur.ins().iconst(types::I64, -4294967296);
        let v = cur.ins().band(p, k);
        cur.ins().jump(dead, &[v.into()]);

        sameargs(&mut func);
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                let res = func.dfg.inst_results(i);
                for a in func.dfg.inst_values(i) {
                    let a = func.dfg.resolve_aliases(a);
                    assert!(
                        !res.contains(&a),
                        "{} uses its own result\n{}",
                        func.dfg.display_inst(i),
                        func.display()
                    );
                }
            }
        }
        assert_eq!(mask01(&mut func), 0);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("invalid IR: {e}\n{}", func.display());
        }
    }

    /// `k = 0` collapse: one edge passes `x`, the other `iadd x, 0` —
    /// same class, param rebinds to `x` directly (no materialization).
    #[test]
    fn webmerge_zero_delta() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let ps = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], s, &[x.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        let k0 = cur.ins().iconst(types::I64, 0);
        let j = cur.ins().iadd(x, k0);
        cur.ins().jump(s, &[j.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().iadd(ps, one);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 1);
        assert!(func.dfg.block_params(s).is_empty());
        // No `x + 0` rematerialization — `ps`'s use bound straight to
        // `x`, so `s` still holds exactly the three original insts.
        assert_eq!(func.layout.block_insts(s).count(), 3);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Mismatched deltas — `x + 8` vs `x + 4` — are a real phi; the
    /// param must survive.
    #[test]
    fn webmerge_rejects_mismatched_delta() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let p2 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, p2, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let ps = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], p2, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        let e8 = cur.ins().iconst(types::I64, 8);
        let j1 = cur.ins().iadd(x, e8);
        cur.ins().jump(s, &[j1.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p2);
        let e4 = cur.ins().iconst(types::I64, 4);
        let j2 = cur.ins().iadd(x, e4);
        cur.ins().jump(s, &[j2.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().iadd(ps, one);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 0);
        assert_eq!(func.dfg.block_params(s).len(), 1);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Congruent `icmp`s: each edge passes `x + 8 < 5` but the `iadd` and
    /// the `icmp` are cloned per edge — `arghoist` can't fire (operand
    /// values differ) and `affmerge` can't see a compare. The uniform
    /// `N` key re-materializes both insts at `s`'s head.
    #[test]
    fn webmerge_congruent_op() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I8));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let p2 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, p2, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let ps = func.dfg.append_block_param(s, types::I8);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], p2, &[]);

        for p in [p1, p2] {
            let mut cur = FuncCursor::new(&mut func).at_bottom(p);
            let e8 = cur.ins().iconst(types::I64, 8);
            let j = cur.ins().iadd(x, e8);
            let e5 = cur.ins().iconst(types::I64, 5);
            let cmp = cur.ins().icmp(IntCC::UnsignedLessThan, j, e5);
            cur.ins().jump(s, &[cmp.into()]);
        }

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        cur.ins().return_(&[ps]);

        assert_eq!(webmerge(&mut func).0, 1);
        assert!(func.dfg.block_params(s).is_empty());
        // Head of `s` = iconst 8, iadd, iconst 5, icmp, then the return.
        assert_eq!(func.layout.block_insts(s).count(), 5);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// When a class member already dominates the merge — `j` computed in
    /// `entry`, one edge passing it directly, the other passing a clone —
    /// the param rebinds to it with no new insts.
    #[test]
    fn webmerge_member_reuse() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let ps = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let e8 = cur.ins().iconst(types::I64, 8);
        let j = cur.ins().iadd(x, e8);
        let c = cur.ins().icmp(IntCC::Equal, x, e8);
        cur.ins().brif(c, p1, &[], s, &[j.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        let e8b = cur.ins().iconst(types::I64, 8);
        let jb = cur.ins().iadd(x, e8b);
        cur.ins().jump(s, &[jb.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().iadd(ps, one);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 1);
        assert!(func.dfg.block_params(s).is_empty());
        // `ps` rebound to entry's `j` — `s` keeps only iconst+iadd+ret.
        assert_eq!(func.layout.block_insts(s).count(), 3);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Sibling-slot congruence: both edges pass `(a, a + 8)` but `a`
    /// differs per edge — no uniform key for slot 1, yet `p1 = p0 + 8`
    /// holds slot-relatively. `paramize` turns each arg-1 key into
    /// `A(P(0), 8)`; `p1` drops and `p0 + 8` materializes at the head.
    #[test]
    fn webmerge_sibling_slot_affine() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let p2 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, p2, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let s0 = func.dfg.append_block_param(s, types::I64);
        let s1 = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], p2, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        let e8 = cur.ins().iconst(types::I64, 8);
        let j1 = cur.ins().iadd(x, e8);
        cur.ins().jump(s, &[x.into(), j1.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p2);
        let three = cur.ins().iconst(types::I64, 3);
        let z = cur.ins().imul(x, three);
        let e8b = cur.ins().iconst(types::I64, 8);
        let j2 = cur.ins().iadd(z, e8b);
        cur.ins().jump(s, &[z.into(), j2.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let r = cur.ins().iadd(s0, s1);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 1);
        // `s1` dropped: one param survives, and the head carries the
        // reconstructed `s0 + 8` (iconst + iadd) feeding `iadd s0, s1'`.
        assert_eq!(func.dfg.block_params(s).len(), 1);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Param dedup as the degenerate sibling relation: both slots carry
    /// the same value on every edge — each slot paramizes to `P(other)`,
    /// the seeded `pend` resolves one to a real `V` leaf and the merge
    /// picks a survivor.
    #[test]
    fn webmerge_sibling_slot_dedup() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let p2 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, p2, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let s0 = func.dfg.append_block_param(s, types::I64);
        let s1 = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], p2, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        cur.ins().jump(s, &[x.into(), x.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p2);
        let three = cur.ins().iconst(types::I64, 3);
        let z = cur.ins().imul(x, three);
        cur.ins().jump(s, &[z.into(), z.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let r = cur.ins().iadd(s0, s1);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 1);
        assert_eq!(func.dfg.block_params(s).len(), 1);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Negative: sibling relation differs across edges — edge `p1` has
    /// `arg1 = arg0 + 8` but edge `p2` has `arg1 = arg0 + 4`. The
    /// parameterized keys disagree, nothing merges.
    #[test]
    fn webmerge_sibling_slot_mismatch() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let p1 = func.dfg.make_block();
        let p2 = func.dfg.make_block();
        let s = func.dfg.make_block();
        for blk in [entry, p1, p2, s] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let s0 = func.dfg.append_block_param(s, types::I64);
        let s1 = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, x, zero);
        cur.ins().brif(c, p1, &[], p2, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p1);
        let e8 = cur.ins().iconst(types::I64, 8);
        let j1 = cur.ins().iadd(x, e8);
        cur.ins().jump(s, &[x.into(), j1.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(p2);
        let three = cur.ins().iconst(types::I64, 3);
        let z = cur.ins().imul(x, three);
        let e4 = cur.ins().iconst(types::I64, 4);
        let j2 = cur.ins().iadd(z, e4);
        cur.ins().jump(s, &[z.into(), j2.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let r = cur.ins().iadd(s0, s1);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 0);
        assert_eq!(func.dfg.block_params(s).len(), 2);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Coinductive merge: a 3-param rotation `(p0,p1,p2) <- (p1,p2,p0)`
    /// on the back-edge. No slot has a uniform key (phase A misses —
    /// `x` vs `p_j` disagree), and no slot's arg keys to a sibling's
    /// arg (phase B misses — the back-edge args are *params*, not
    /// structural functions of them). Under the all-equal hypothesis
    /// every slot's signature is `[V(x), V(rep)]` — a bisimulation —
    /// so `p1`/`p2` drop to `p0`.
    #[test]
    fn webmerge_bisim_rotation() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let s = func.dfg.make_block();
        let latch = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for blk in [entry, s, latch, exit] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let p0 = func.dfg.append_block_param(s, types::I64);
        let p1 = func.dfg.append_block_param(s, types::I64);
        let p2 = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        cur.ins().jump(s, &[x.into(), x.into(), x.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, p0, zero);
        cur.ins().brif(c, exit, &[], latch, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(latch);
        cur.ins().jump(s, &[p1.into(), p2.into(), p0.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(exit);
        let r = cur.ins().iadd(p1, p2);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 2);
        assert_eq!(func.dfg.block_params(s).len(), 1);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Bisimulation rejects a false hypothesis: same rotation but the
    /// entry edge passes `(x, x, y)` — `p2` starts distinct. Round two
    /// sees `p1`'s back-arg resolve to the `p2` class, splits
    /// `{p0,p1}`, nothing merges.
    #[test]
    fn webmerge_bisim_rejects_divergent() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let s = func.dfg.make_block();
        let latch = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for blk in [entry, s, latch, exit] {
            func.layout.append_block(blk);
        }
        let x = func.dfg.append_block_param(entry, types::I64);
        let y = func.dfg.append_block_param(entry, types::I64);
        let p0 = func.dfg.append_block_param(s, types::I64);
        let p1 = func.dfg.append_block_param(s, types::I64);
        let p2 = func.dfg.append_block_param(s, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        cur.ins().jump(s, &[x.into(), x.into(), y.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(s);
        let zero = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, p0, zero);
        cur.ins().brif(c, exit, &[], latch, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(latch);
        cur.ins().jump(s, &[p1.into(), p2.into(), p0.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(exit);
        let r = cur.ins().iadd(p1, p2);
        cur.ins().return_(&[r]);

        assert_eq!(webmerge(&mut func).0, 0);
        assert_eq!(func.dfg.block_params(s).len(), 3);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("webmerge produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Deep alias chains make per-inst `resolve_aliases` calls quadratic:
    /// a K-hop chain walked per arg turns an M-inst block into O(M*K).
    /// `lcse`'s keying resolves every arg, so it must compact first.
    #[test]
    fn lcse_alias_chains_stay_linear() {
        const K: usize = 2000;
        const M: usize = 2000;
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);

        // v_chain[0] -> v_chain[1] -> ... -> root (iconst), then M
        // `iadd chain_head, chain_head` insts that each resolve the full
        // chain through `cse_key`.
        let root = {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            cur.ins().iconst(types::I64, 1)
        };
        let mut chain = vec![Value::reserved_value(); K];
        for slot in chain.iter_mut().rev() {
            func.dfg.make_invalid_value_for_parser();
            *slot = Value::from_u32(func.dfg.len_values() as u32 - 1);
        }
        for i in (0..K).rev() {
            let src = if i + 1 == K { root } else { chain[i + 1] };
            func.dfg.make_value_alias_for_serialization(src, chain[i]);
            func.dfg.set_alias_type_for_parser(chain[i]);
        }
        for i in 0..K {
            assert_ne!(
                func.dfg.resolve_aliases(chain[i]),
                chain[i],
                "chain[{i}] resolves to itself"
            );
        }
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::clifpeep", "root={root} head={} last={}", chain[0], chain[K - 1])
        };
        let head = chain[0];
        let mut last = root;
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            for _ in 0..M {
                last = cur.ins().iadd(head, head);
            }
            cur.ins().return_(&[last]);
        }

        let t = std::time::Instant::now();
        lcse(&mut func);
        assert!(
            t.elapsed().as_secs() < 5,
            "lcse took {:?} on {K}-deep alias chain",
            t.elapsed()
        );
    }

    fn dem64_func(params: &[Type]) -> Function {
        let mut sig = Signature::new(CallConv::Fast);
        for &p in params {
            sig.params.push(AbiParam::new(p));
        }
        sig.returns.push(AbiParam::new(types::I64));
        Function::with_name_signature(UserFuncName::user(0, 0), sig)
    }

    fn dem64_verify(func: &Function, what: &str) {
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(func, &flags) {
            panic!("{what} produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// The `Chars::next` wasm residue: `uload8.i64` read by a `band.i64`
    /// tag test on `brif`, an `ireduce.i32` ASCII path, and an
    /// `ireduce.i8` decode path. Demotion makes the whole web i32 —
    /// `i32.load8_u`/`i32.and`/`br_if` with no `i32.wrap_i64`.
    #[test]
    fn dem64_narrows_uload_tag_test() {
        let mut func = dem64_func(&[types::I64]);
        let entry = func.dfg.make_block();
        let hit = func.dfg.make_block();
        let miss = func.dfg.make_block();
        for b in [entry, hit, miss] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(entry, types::I64);

        let arg = func.dfg.append_block_param(miss, types::I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let w = cur.ins().uload8(types::I64, MemFlagsData::trusted(), p, 0);
        let k = cur.ins().iconst(types::I64, 128);
        let tag = cur.ins().band(w, k);
        let _lo = cur.ins().ireduce(types::I32, w);
        let narrow = cur.ins().ireduce(types::I8, w);
        let narrow_ext = cur.ins().uextend(types::I32, narrow);
        let cp = cur.ins().uextend(types::I64, narrow_ext);
        cur.ins().brif(tag, hit, &[], miss, &[cp.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(hit);
        cur.ins().return_(&[p]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(miss);
        cur.ins().return_(&[arg]);

        // 4 twins (w, k, tag, cp — cp is demoted even though its
        // *edge* arg stays i64? no — the edge use is `Hard`, so cp
        // stays i64) + the i32 twin load/mask/brif + reduce folds.
        let n = dem64(&mut func);
        assert!(n >= 4, "dem64 fired only {n}:\n{}", func.display());
        let ops: Vec<Opcode> = func
            .layout
            .block_insts(entry)
            .map(|i| func.dfg.insts[i].opcode())
            .collect();
        // uload8.i64 → uload8.i32, band.i64 → band.i32, brif on the
        // i32 mask, `ireduce.i8` survives against the i32 load, the
        // cp `uextend` feeds the i64 edge arg — `lo`'s ireduce.i32
        // and the narrow `uextend` chain collapse.
        assert_eq!(
            ops,
            [
                Opcode::Uload8,
                Opcode::Iconst,
                Opcode::Band,
                Opcode::Ireduce,
                Opcode::Uextend,
                Opcode::Uextend,
                Opcode::Brif
            ]
        );
        for i in func.layout.block_insts(entry) {
            let op = func.dfg.insts[i].opcode();
            for v in func.dfg.inst_values(i) {
                // Load/branch-address operands legitimately stay i64.
                if matches!(op, Opcode::Uload8 | Opcode::Brif) {
                    continue;
                }
                assert_ne!(
                    func.dfg.value_type(func.dfg.resolve_aliases(v)),
                    types::I64,
                    "i64 operand left in demoted web: {}",
                    func.dfg.display_inst(i)
                );
            }
        }
        // The demoted load reads i32; `brif` takes the i32 mask.
        let l = func.layout.block_insts(entry).next().unwrap();
        assert_eq!(
            func.dfg.value_type(func.dfg.first_result(l)),
            types::I32
        );
        dem64_verify(&func, "dem64 uload tag test");
    }

    /// `bitcast` and `atomic_load` are the only opcodes in the
    /// `LoadNoOffset` format — dem64 must not mistake either for a
    /// load and synthesize `load.i32` from the operand (rustlantis
    /// seed 88: `load.i32` with an f64 bitcast operand as address).
    #[test]
    fn dem64_loadnoffset_is_not_a_load() {
        let mut func = dem64_func(&[types::F64, types::I64]);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let f = func.dfg.append_block_param(entry, types::F64);
        let p = func.dfg.append_block_param(entry, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let w = cur.ins().bitcast(types::I64, MemFlagsData::new(), f);
        let lo = cur.ins().ireduce(types::I32, w);
        let a = cur.ins().atomic_load(types::I64, MemFlagsData::new(), p);
        let alo = cur.ins().ireduce(types::I32, a);
        let s = cur.ins().iadd(lo, alo);
        let out = cur.ins().uextend(types::I64, s);
        cur.ins().return_(&[out]);

        dem64(&mut func);
        let ops: Vec<Opcode> = func
            .layout
            .block_insts(entry)
            .map(|i| func.dfg.insts[i].opcode())
            .collect();
        // No plain load was synthesized; the atomic stays atomic.
        assert!(!ops.contains(&Opcode::Load), "{}", func.display());
        assert!(ops.contains(&Opcode::AtomicLoad), "{}", func.display());
        dem64_verify(&func, "dem64 LoadNoOffset");
    }

    /// `bitcast`/`atomic_load` share `LoadNoOffset` — `vecslot` must
    /// not record either as a foldable slot load: a `bitcast` of a
    /// slot's address reads the *pointer* (folding it to the slot's
    /// contents constant yields the wrong value) and folding an
    /// `atomic_load` to `iconst` drops atomicity. Both mark the slot
    /// `bad`; a sibling slot's plain load still folds.
    #[test]
    fn vecslot_loadnoffset_is_not_a_load() {
        use cranelift_codegen::ir::{StackSlotData, StackSlotKind};
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let ss1 = func.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        let ss2 = func.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            3,
        ));

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let a1 = cur.ins().stack_addr(types::I64, ss1, 0);
        for j in 0..8i32 {
            let k = cur.ins().iconst(types::I64, i64::from(j));
            cur.ins().istore8(MemFlagsData::new(), k, a1, j);
        }
        let l1 = cur.ins().load(types::I64, MemFlagsData::new(), a1, 0);

        let a2 = cur.ins().stack_addr(types::I64, ss2, 0);
        for j in 0..8i32 {
            let k = cur.ins().iconst(types::I64, i64::from(j));
            cur.ins().istore8(MemFlagsData::new(), k, a2, j);
        }
        let b = cur.ins().bitcast(types::F64, MemFlagsData::new(), a2);
        let al = cur.ins().atomic_load(types::I64, MemFlagsData::new(), a2);
        cur.ins().return_(&[l1]);

        let bi = func.dfg.value_def(b).inst().unwrap();
        let ali = func.dfg.value_def(al).inst().unwrap();
        vecslot(&mut func);
        // Control: the plain load folded to an `iconst`.
        assert_eq!(
            func.dfg.insts[func
                .dfg
                .value_def(func.dfg.resolve_aliases(l1))
                .inst()
                .unwrap()]
            .opcode(),
            Opcode::Iconst,
            "{}",
            func.display()
        );
        // `bitcast` and `atomic_load` survive — neither folds away.
        assert!(func.layout.inst_block(bi).is_some(), "{}", func.display());
        assert!(func.layout.inst_block(ali).is_some(), "{}", func.display());
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("vecslot produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Extending loads read the *access* width, not the result width:
    /// `uload8.i32` two bytes past a `store.i64` of a constant must fold
    /// to that byte, not a 4-byte window of neighbouring slot bytes
    /// (rustlantis seeds 485/868). `sload8` must sign-extend from 8 bits.
    #[test]
    fn vecslot_narrow_load_width() {
        use cranelift_codegen::ir::{StackSlotData, StackSlotKind};
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let ss = func.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            3,
        ));

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let a = cur.ins().stack_addr(types::I64, ss, 0);
        let k = cur.ins().iconst(types::I64, 0x6d82_e29b_023a_a378u64 as i64);
        cur.ins().store(MemFlagsData::new(), k, a, 0);
        let u = cur.ins().uload8(types::I32, MemFlagsData::new(), a, 2);
        let s = cur.ins().sload8(types::I32, MemFlagsData::new(), a, 4);
        let ue = cur.ins().uextend(types::I64, u);
        let se = cur.ins().uextend(types::I64, s);
        let r = cur.ins().iadd(ue, se);
        cur.ins().return_(&[r]);

        vecslot(&mut func);
        let imm_of = |f: &Function, v: Value| -> i64 {
            let v = f.dfg.resolve_aliases(v);
            let d = f.dfg.value_def(v).inst().expect("not folded");
            match f.dfg.insts[d] {
                InstructionData::UnaryImm { imm, .. } => imm.bits(),
                _ => panic!("expected iconst, got {}", f.dfg.display_inst(d)),
            }
        };
        // uload8 of byte 2 (0x3a) and sload8 of byte 4 (0x9b -> -101).
        assert_eq!(imm_of(&func, u), 0x3a, "{}", func.display());
        assert_eq!(imm_of(&func, s), -101i64 as u32 as i64 & 0xffff_ffff, "{}", func.display());
        let flags =
            cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("vecslot produced invalid IR: {e}
{}", func.display());
        }
    }

    /// `ireduce.i32 (uextend.i64 x)` narrows to `x` even when the
    /// `uextend` keeps real i64 uses — the store is a `Hard` sink, so
    /// the extension stays but the reduce's user still reads `x`.
    #[test]
    fn dem64_reduce_of_uextend_keeps_wide_use() {
        let mut func = dem64_func(&[types::I64, types::I64]);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let p = func.dfg.append_block_param(entry, types::I64);
        let q = func.dfg.append_block_param(entry, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let x = cur.ins().ireduce(types::I32, q);
        let w = cur.ins().uextend(types::I64, x);
        cur.ins().store(MemFlagsData::trusted(), w, p, 0);
        let r = cur.ins().ireduce(types::I32, w);
        cur.ins().uextend(types::I64, r);
        cur.ins().return_(&[w]);

        assert_eq!(dem64(&mut func), 1);
        // The `uextend.i64` lives on for store/return; the reduce was
        // replaced by an i32 twin chain ending at `x` (the dead
        // trailing `uextend` is left for DCE, not demoted).
        let uses_of_w: Vec<Inst> = func
            .layout
            .block_insts(entry)
            .filter(|&i| func.dfg.inst_values(i).any(|v| func.dfg.resolve_aliases(v) == w))
            .collect();
        assert_eq!(uses_of_w.len(), 2); // store + return
        dem64_verify(&func, "dem64 reduce-of-uextend");
    }

    /// `icmp.i64 eq (uextend x), 0` narrows standalone: the compare
    // becomes i32 while the `uextend` stays for a hard consumer.
    #[test]
    fn dem64_standalone_icmp_narrows() {
        let mut func = dem64_func(&[types::I64, types::I32]);
        let entry = func.dfg.make_block();
        let yes = func.dfg.make_block();
        for b in [entry, yes] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(entry, types::I64);
        let x32 = func.dfg.append_block_param(entry, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let w = cur.ins().uextend(types::I64, x32);
        cur.ins().store(MemFlagsData::trusted(), w, p, 0);
        let z = cur.ins().iconst(types::I64, 0);
        let c = cur.ins().icmp(IntCC::Equal, w, z);
        cur.ins().brif(c, yes, &[], yes, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(yes);
        cur.ins().return_(&[w]);

        assert_eq!(dem64(&mut func), 2);
        // The icmp now compares `x32` against an i32 zero.
        let cmp = func
            .layout
            .block_insts(entry)
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::Icmp)
            .unwrap();
        let InstructionData::IntCompare { args, .. } = func.dfg.insts[cmp] else {
            panic!()
        };
        assert_eq!(func.dfg.value_type(args[0]), types::I32);
        assert_eq!(func.dfg.resolve_aliases(args[0]), x32);
        dem64_verify(&func, "dem64 standalone icmp");
    }

    /// `iadd.i64 (uextend a), (uextend b)` feeding only `ireduce.i32`:
    /// the sum can carry into bit 32 but nobody reads it — i32 add.
    #[test]
    fn dem64_web_iadd_through_extends() {
        let mut func = dem64_func(&[types::I32, types::I32]);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let a = func.dfg.append_block_param(entry, types::I32);
        let b = func.dfg.append_block_param(entry, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let wa = cur.ins().uextend(types::I64, a);
        let wb = cur.ins().uextend(types::I64, b);
        let s = cur.ins().iadd(wa, wb);
        let r = cur.ins().ireduce(types::I32, s);
        let out = cur.ins().uextend(types::I64, r);
        cur.ins().return_(&[out]);

        assert_eq!(dem64(&mut func), 4);
        let ops: Vec<Opcode> = func
            .layout
            .block_insts(entry)
            .map(|i| func.dfg.insts[i].opcode())
            .collect();
        // uextends+add demoted; the reduce aliases to the i32 add,
        // leaving `uextend.i64 (iadd.i32 a, b)` for the return.
        assert_eq!(
            ops,
            [Opcode::Iadd, Opcode::Uextend, Opcode::Return]
        );
        dem64_verify(&func, "dem64 web iadd");
    }

    /// A genuine `Option<u32>` pack — `bor lo, ishl hi, 32` with a
    /// `ushr 32` tag extract — reads both halves, so it must NOT
    /// demote. The `ushr`'s `ireduce` sink still peels the tag to i32.
    #[test]
    fn dem64_keeps_real_pack() {
        let mut func = dem64_func(&[types::I32, types::I32]);
        let entry = func.dfg.make_block();
        let next = func.dfg.make_block();
        for b in [entry, next] {
            func.layout.append_block(b);
        }
        let lo = func.dfg.append_block_param(entry, types::I32);
        let hi = func.dfg.append_block_param(entry, types::I32);
        let arg = func.dfg.append_block_param(next, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let wl = cur.ins().uextend(types::I64, lo);
        let wh = cur.ins().uextend(types::I64, hi);
        let sh = cur.ins().iconst(types::I64, 32);
        let hi64 = cur.ins().ishl(wh, sh);
        let packed = cur.ins().bor(wl, hi64);
        let tag = cur.ins().ushr(packed, sh);
        let tag32 = cur.ins().ireduce(types::I32, tag);
        cur.ins().jump(next, &[tag32.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(next);
        let out = cur.ins().uextend(types::I64, arg);
        cur.ins().return_(&[out]);

        // `ushr packed, 32` reads the high word: not demotable, so the
        // pack's `bor`/`ishl` web stays i64. Only `uextend.i64 w`'s
        // ireduce-side narrowing fires — nothing here should rewrite.
        let n = dem64(&mut func);
        assert!(
            func.layout
                .block_insts(entry)
                .any(|i| func.dfg.insts[i].opcode() == Opcode::Bor
                    && func.dfg.value_type(func.dfg.first_result(i)) == types::I64),
            "the real i64 pack must survive:\n{}",
            func.display()
        );
        dem64_verify(&func, "dem64 real pack");
        let _ = n;
    }

    /// `brif` on a value that isn't provably < 2^32 stays i64 — a
    /// widened `select`'s high bit could be the whole condition.
    #[test]
    fn dem64_brif_needs_hi0() {
        let mut func = dem64_func(&[types::I64, types::I8]);
        let entry = func.dfg.make_block();
        let yes = func.dfg.make_block();
        for b in [entry, yes] {
            func.layout.append_block(b);
        }
        let _p = func.dfg.append_block_param(entry, types::I64);
        let c8 = func.dfg.append_block_param(entry, types::I8);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let a = cur.ins().iconst(types::I64, 0x1_0000_0000);
        let b = cur.ins().iconst(types::I64, 0);
        let s = cur.ins().select(c8, a, b);
        cur.ins().brif(s, yes, &[], yes, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(yes);
        cur.ins().return_(&[s]);

        dem64(&mut func);
        // The select is hi0-unproven (arm 2^32): no demotion anywhere.
        let InstructionData::Brif { arg, .. } = func.dfg.insts
            [func.layout.block_insts(entry).last().unwrap()]
        else {
            panic!()
        };
        assert_eq!(func.dfg.value_type(arg), types::I64);
        dem64_verify(&func, "dem64 brif hi0");
    }



    /// `post_sweep` runs after `iconst128`'s legalization sweep, so a
    /// fold that re-materializes a widened constant can mint a bare
    /// `iconst.i128` that escapes — `const_panic`'s
    /// `panic_inner::<u128>` hit `iconst_bounds` this way when
    /// `icmpred` widened `icmp.u8 (ireduce x128), 10` to the i128
    /// source (`uextend`'s cover proves the operand fits).
    #[test]
    fn iconst128_sweeps_icmpred_widened_const() {
        let mut func = dem64_func(&[types::I8]);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let p = func.dfg.append_block_param(entry, types::I8);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let w = cur.ins().uextend(types::I128, p);
        let n = cur.ins().ireduce(types::I8, w);
        let k = cur.ins().iconst(types::I8, 10);
        let c = cur.ins().icmp(IntCC::UnsignedLessThan, n, k);
        let out = cur.ins().uextend(types::I64, c);
        cur.ins().return_(&[out]);

        iconst128(&mut func, true, false, true);
        assert!(
            !func.display().to_string().contains("iconst.i128"),
            "post_sweep minted an unlegalized iconst.i128:\n{}",
            func.display()
        );
        dem64_verify(&func, "iconst128 post_sweep icmpred");
    }

    /// `bandk`'s zero-fold is the second post_sweep emitter that can
    /// reach i128: `band.i128 (band.i128 x, 15), 240` folds to a
    /// constant 0 that must come out as an `iconcat` pair.
    #[test]
    fn iconst128_sweeps_bandk_zero() {
        let mut func = dem64_func(&[types::I128]);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let p = func.dfg.append_block_param(entry, types::I128);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k1 = cur.ins().iconst(types::I64, 15);
        let k2 = cur.ins().iconst(types::I64, 0);
        let m1 = cur.ins().iconcat(k1, k2);
        let inner = cur.ins().band(p, m1);
        let k3 = cur.ins().iconst(types::I64, 240);
        let k4 = cur.ins().iconst(types::I64, 0);
        let m2 = cur.ins().iconcat(k3, k4);
        let z = cur.ins().band(inner, m2);
        let lo = cur.ins().ireduce(types::I64, z);
        cur.ins().return_(&[lo]);

        iconst128(&mut func, true, false, true);
        assert!(
            !func.display().to_string().contains("iconst.i128"),
            "post_sweep minted an unlegalized iconst.i128:\n{}",
            func.display()
        );
        dem64_verify(&func, "iconst128 post_sweep bandk");
    }

    /// `select c, 1, 0` folds to `c` via `alias_to` — but `c` (the
    /// condition) may be wider than the i8 result (`band.i64 x, 1`
    /// proves 0/1 through `is01`). Aliasing an i8 result to the i64
    /// condition is a cross-type alias; `alias_to` removes the select
    /// first, so the skipped write strands `res`
    /// (concurrent_queue::pop: `return v970` of a detached def).
    /// Truthy on a wide cond is `icmp ne c, 0` at `c`'s width.
    #[test]
    fn post_sweep_wide_cond_select_no_cross_alias() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I8));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let p = func.dfg.append_block_param(entry, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let m = cur.ins().iconst(types::I64, 1);
        let c = cur.ins().band(p, m);
        let one = cur.ins().iconst(types::I8, 1);
        let zero = cur.ins().iconst(types::I8, 0);
        let s = cur.ins().select(c, one, zero);
        cur.ins().return_(&[s]);

        let n = iconst128(&mut func, true, false, true);
        assert!(n > 0, "expected the select fold to fire:\n{}", func.display());
        // The i8 result must not alias to the i64 condition.
        dem64_verify(&func, "post_sweep wide-cond select");
        assert!(
            func.layout.block_insts(entry).any(|i| {
                func.dfg.insts[i].opcode() == Opcode::Icmp
                    || func.dfg.insts[i].opcode() == Opcode::Select
            }),
            "expected icmp ne or the select to survive:\n{}",
            func.display()
        );
    }

    /// `(b & 0xC0) == 0x80` where `b = uload8` used only by byte masks:
    /// the load flips to `sload8` and the test becomes `x <=s -65`.
    #[test]
    fn sextload_continuation_test() {
        let src = "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = uload8.i32 notrap aligned v0
            v10 = iconst.i32 0xc0
            v2 = band v1, v10
            v11 = iconst.i32 0x80
            v3 = icmp eq v2, v11
            v12 = iconst.i32 0x3f
            v4 = band v1, v12
            v5 = ireduce.i8 v4
            return v5
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(sextload(&mut func), 2);
        let mut saw_sload8 = false;
        let mut saw_sle = false;
        for i in func.layout.block_insts(func.layout.entry_block().unwrap()) {
            match func.dfg.insts[i] {
                InstructionData::Load { opcode, .. } => {
                    saw_sload8 |= opcode == Opcode::Sload8;
                }
                InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond,
                    args,
                } => {
                    assert_eq!(cond, IntCC::SignedLessThanOrEqual);
                    assert_eq!(iconst(&func, args[1]).map(|k| k as i32), Some(-65));
                    saw_sle = true;
                }
                _ => {}
            }
        }
        assert!(saw_sload8 && saw_sle, "\n{}", func.display());
    }

    /// A `uload8` with a non-byte use (an `icmp` on the loaded value)
    /// keeps its opcode and its masked compare.
    #[test]
    fn sextload_keeps_zext_when_full_word_used() {
        let src = "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = uload8.i32 notrap aligned v0
            v10 = iconst.i32 0xc0
            v2 = band v1, v10
            v11 = iconst.i32 0x80
            v3 = icmp eq v2, v11
            v12 = iconst.i32 5
            v4 = icmp ult v1, v12
            v5 = ireduce.i8 v4
            return v5
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(sextload(&mut func), 0, "\n{}", func.display());
    }

    /// `sload8` bytes already sign-extend: `(x & 0x80) == 0` is
    /// `x <=u 0x7f` without touching the load.
    #[test]
    fn sextload_sign_bit_test_on_sload() {
        let src = "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = sload8.i32 notrap aligned v0
            v10 = iconst.i32 0x80
            v2 = band v1, v10
            v11 = iconst.i32 0
            v3 = icmp ne v2, v11
            v4 = ireduce.i8 v3
            return v4
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(sextload(&mut func), 1);
        for i in func.layout.block_insts(func.layout.entry_block().unwrap()) {
            if let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] {
                assert_eq!(cond, IntCC::UnsignedGreaterThan);
                assert_eq!(iconst(&func, args[1]), Some(0x7f));
            }
        }
    }

    /// `(x & m) == 0x40` on a sext byte is a positive-side interval —
    /// two compares, so the band+cmp stays.
    #[test]
    fn sextload_skips_mid_interval() {
        let src = "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = sload8.i32 notrap aligned v0
            v10 = iconst.i32 0xc0
            v2 = band v1, v10
            v11 = iconst.i32 0x40
            v3 = icmp eq v2, v11
            v4 = ireduce.i8 v3
            return v4
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(sextload(&mut func), 0, "\n{}", func.display());
    }

    /// i8-typed bytes need no load at all: `(x.i8 & 0xC0) == 0x80` ->
    /// `x <=s -65` directly.
    #[test]
    fn sextload_i8_compare() {
        let src = "function %f(i8) -> i8 {
        block0(v0: i8):
            v10 = iconst.i8 0xc0
            v2 = band v0, v10
            v11 = iconst.i8 0x80
            v3 = icmp eq v2, v11
            return v3
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(sextload(&mut func), 1, "\n{}", func.display());
    }

    /// The rewrite is exact: interpret before and after over all 256
    /// byte values for each collapsed form.
    #[test]
    fn sextload_interpreter_round_trip() {
        use cranelift_codegen::data_value::DataValue;
        use cranelift_interpreter::environment::FunctionStore;
        use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
        use cranelift_interpreter::step::ControlFlow;

        fn run(f: &Function, byte: u8) -> Vec<DataValue> {
            let mut fs = FunctionStore::default();
            fs.add(f.name.to_string(), f);
            let mut it =
                Interpreter::new(InterpreterState::default().with_function_store(fs));
            match it
                .call_by_name(&f.name.to_string(), &[DataValue::I8(byte as i8)])
                .unwrap()
            {
                ControlFlow::Return(r) => r.to_vec(),
                _ => panic!("no return"),
            }
        }
        // `(b & m) cc v` selects 1/0 — covers eq/ne at 0x80, 0, and
        // byte-equality (m == 0xff).
        for (m, v, cc) in [
            ("0xc0", "0x80", "eq"),
            ("0xc0", "0x80", "ne"),
            ("0xe0", "0", "eq"),
            ("0xe0", "0", "ne"),
            ("0x80", "0", "eq"),
            ("0x80", "0x80", "ne"),
            ("0xff", "0xa5", "eq"),
            ("0xff", "0x42", "ne"),
        ] {
            let src = format!(
                "function %f(i8) -> i8 {{
            block0(v0: i8):
                v10 = iconst.i8 {m}
                v2 = band v0, v10
                v11 = iconst.i8 {v}
                v3 = icmp {cc} v2, v11
                v12 = iconst.i8 1
                v13 = iconst.i8 0
                v4 = select v3, v12, v13
                return v4
            }}"
            );
            let f = cranelift_reader::parse_functions(&src).unwrap().remove(0);
            let mut g = f.clone();
            let n = sextload(&mut g);
            for b in 0..=255u8 {
                assert_eq!(
                    run(&f, b),
                    run(&g, b),
                    "m={m} v={v} {cc} byte={b:#04x} n={n}\n{}",
                    g.display()
                );
            }
        }
    }

    /// `h + (a + b <u a ? 1 : 0)` — montgomery's `c = c_ + z1` — becomes
    /// one i128 pair add (`adds; adc` on aarch64): the icmp and select
    /// are gone, the sum's other use (the store stand-in `ret`) moves
    /// to the pair's `lo` half and the chain tail to `hi`.
    #[test]
    fn carrychain_pair_add() {
        let src = "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v3 = iadd v0, v1
            v4 = icmp ult v3, v0
            v5 = iconst.i64 1
            v6 = iconst.i64 0
            v7 = select v4, v5, v6
            v8 = iadd v2, v7
            v9 = iadd v3, v8
            return v9
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(carrychain(&mut func), 1, "\n{}", func.display());
        let mut pair_adds = 0;
        let mut splits = 0;
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                match func.dfg.insts[i].opcode() {
                    Opcode::Iadd => {
                        pair_adds += (func.dfg.ctrl_typevar(i) == types::I128) as usize;
                    }
                    Opcode::Isplit => splits += 1,
                    Opcode::Icmp | Opcode::Select => {
                        panic!("carry chain left over\n{}", func.display())
                    }
                    _ => {}
                }
            }
        }
        assert_eq!((pair_adds, splits), (1, 1), "\n{}", func.display());
        // The surviving i64 `iadd` reads the two halves back.
        let flags =
            cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("carrychain produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Same shape through `uextend` + `icmp ugt` instead of `select` +
    /// `icmp ult`.
    #[test]
    fn carrychain_uextend_ugt() {
        let src = "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v3 = iadd v0, v1
            v4 = icmp ugt v0, v3
            v7 = uextend.i64 v4
            v8 = iadd v7, v2
            v9 = iadd v3, v8
            return v9
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(carrychain(&mut func), 1, "\n{}", func.display());
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                match func.dfg.insts[i].opcode() {
                    // the pair add's own `uextend.i128` stays.
                    Opcode::Uextend => assert_eq!(
                        func.dfg.ctrl_typevar(i),
                        types::I128,
                        "\n{}",
                        func.display()
                    ),
                    Opcode::Icmp => panic!("carry chain left over\n{}", func.display()),
                    _ => {}
                }
            }
        }
    }

    /// A second use of the 0/1 carry keeps the materialization; the
    /// pair add would be a wash.
    #[test]
    fn carrychain_multiuse_carry_kept() {
        let src = "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v3 = iadd v0, v1
            v4 = icmp ult v3, v0
            v5 = iconst.i64 1
            v6 = iconst.i64 0
            v7 = select v4, v5, v6
            v8 = iadd v2, v7
            v9 = iadd v3, v8
            v10 = iadd v9, v7
            return v10
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        assert_eq!(carrychain(&mut func), 0, "\n{}", func.display());
    }

    /// Signed comparisons (`slt`/`sgt`) test signed overflow/ordering, not
    /// unsigned carry-out; `carrychain` must leave them untouched.
    #[test]
    fn carrychain_signed_cmp_kept() {
        for (cc, a, b) in [("slt", "v3", "v0"), ("sgt", "v0", "v3")] {
            let src = format!(
                "function %f(i64, i64, i64) -> i64 {{
                block0(v0: i64, v1: i64, v2: i64):
                    v3 = iadd v0, v1
                    v4 = icmp {cc} {a}, {b}
                    v5 = iconst.i64 1
                    v6 = iconst.i64 0
                    v7 = select v4, v5, v6
                    v8 = iadd v2, v7
                    v9 = iadd v3, v8
                    return v9
                }}"
            );
            let mut func = cranelift_reader::parse_functions(&src).unwrap().remove(0);
            assert_eq!(carrychain(&mut func), 0, "{cc}:\n{}", func.display());
        }
    }

    /// Edge-case equivalence across `diffcheck` trials (including `0`, `1`,
    /// `u64::MAX`, carry propagation across loop iterations) for `carrychain`.
    #[test]
    fn carrychain_edge_cases_and_loop_equiv() {
        let loop_src = "function %f(i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64):
            v10 = iconst.i64 0
            v11 = iconst.i64 4
            jump block1(v0, v2, v10)
        block1(v20: i64, v21: i64, v22: i64):
            v30 = iadd v20, v1
            v31 = icmp ult v30, v20
            v32 = iconst.i64 1
            v33 = iconst.i64 0
            v34 = select v31, v32, v33
            v35 = iadd v21, v34
            v36 = iadd v22, v32
            v37 = icmp ult v36, v11
            brif v37, block1(v30, v35, v36), block2(v30, v35)
        block2(v40: i64, v41: i64):
            v42 = bxor v40, v41
            return v42
        }";
        let before = cranelift_reader::parse_functions(loop_src).unwrap().remove(0);
        let mut after = before.clone();
        assert_eq!(carrychain(&mut after), 1, "\n{}", after.display());
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&after, &flags) {
            panic!("invalid IR:\n{e}\n{}", after.display());
        }
        let cfg = crate::diffcheck::Config {
            trials: 2048,
            ..crate::diffcheck::Config::default()
        };
        let sum = crate::diffcheck::check(&before, &after, &crate::diffcheck::Facts::default(), &cfg)
            .expect("diffcheck mismatch");
        assert_eq!(sum.compared, 2048, "unexpected diffcheck summary: {sum:?}");
    }

    /// Regression for wasm fuzz seed 4181 (`k15`): in `minmax`, `ks` cast the
    /// shift count instead of the shifted value, so `ks(-1)` evaluated as
    /// `u64::MAX` and `ks(K1) <= ks(-1)` falsely held for positive `K1`,
    /// collapsing `x <= K1 ? smin(x, -1) : K1` into `smin(x, K1)` and
    /// dropping `.min(-1)`.
    #[test]
    fn minmax_nested_signed_negative_k2() {
        let src = "function %f(i64) -> i64 {
        block0(v0: i64):
            v1 = iconst.i64 -1
            v2 = smin v0, v1
            v3 = iconst.i64 100
            v4 = icmp sle v0, v3
            v5 = select v4, v2, v3
            return v5
        }";
        let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut after = before.clone();
        run(&mut after, false);
        let cfg = crate::diffcheck::Config {
            trials: 128,
            ..crate::diffcheck::Config::default()
        };
        if let Err(m) = crate::diffcheck::check(&before, &after, &crate::diffcheck::Facts::default(), &cfg) {
            panic!("minmax miscompiled signed nested clamp: {m}\n{}", after.display());
        }
    }

    /// Regression for makepad-zune-jpeg (`BitStream::decode_mcu_ac_first`):
    /// `dem64` demoting `ishl.i64`/`ushr.i64` whose shift count is already a
    /// narrow integer (`i32` or `i8`) must not emit `ireduce.i32` on it.
    #[test]
    fn dem64_narrow_shift_amount() {
        let src = "function %f(i32, i32, i8) -> i32 {
        block0(v0: i32, v1: i32, v2: i8):
            v3 = uextend.i64 v0
            v4 = iconst.i32 15
            v5 = band v1, v4
            v6 = ishl v3, v5
            v7 = iconst.i8 7
            v8 = band v2, v7
            v9 = ushr v6, v8
            v10 = ireduce.i32 v9
            return v10
        }";
        let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut after = before.clone();
        run(&mut after, false);
        let flags = cranelift_codegen::settings::Flags::new(
            cranelift_codegen::settings::builder(),
        );
        cranelift_codegen::verify_function(&after, &flags)
            .unwrap_or_else(|e| panic!("verifier failed:\n{e}\n{}", after.display()));
        let cfg = crate::diffcheck::Config {
            trials: 128,
            ..crate::diffcheck::Config::default()
        };
        if let Err(m) =
            crate::diffcheck::check(&before, &after, &crate::diffcheck::Facts::default(), &cfg)
        {
            panic!("dem64 narrow shift miscompiled: {m}\n{}", after.display());
        }
    }

    /// Regression for `simd_adler32::reduce_add_blocks` under `PLIRON_VSPLAT=1`:
    /// when lowering already folded `vget_high_u8`'s intermediate `insertlane`
    /// chain into direct `extractlane(src_i8x16, l + 8)`, `vwiden_id` must
    /// still recognize the chain and fold it to `uwiden_high(src)`.
    #[test]
    fn vwiden_id_direct_high_half_extract() {
        let src = "function %f(i8x16) -> i16x8 {
            const0 = 0x00000000000000000000000000000000
        block0(v0: i8x16):
            v1 = vconst.i16x8 const0
            v2 = extractlane v0, 8
            v3 = uextend.i16 v2
            v4 = insertlane v1, v3, 0
            v5 = extractlane v0, 9
            v6 = uextend.i16 v5
            v7 = insertlane v4, v6, 1
            v8 = extractlane v0, 10
            v9 = uextend.i16 v8
            v10 = insertlane v7, v9, 2
            v11 = extractlane v0, 11
            v12 = uextend.i16 v11
            v13 = insertlane v10, v12, 3
            v14 = extractlane v0, 12
            v15 = uextend.i16 v14
            v16 = insertlane v13, v15, 4
            v17 = extractlane v0, 13
            v18 = uextend.i16 v17
            v19 = insertlane v16, v18, 5
            v20 = extractlane v0, 14
            v21 = uextend.i16 v20
            v22 = insertlane v19, v21, 6
            v23 = extractlane v0, 15
            v24 = uextend.i16 v23
            v25 = insertlane v22, v24, 7
            return v25
        }";
        let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let n = vwiden_id(&mut f);
        assert_eq!(n, 1, "expected direct high-half extractlane chain to fold:\n{}", f.display());
        let txt = format!("{}", f.display());
        assert!(txt.contains("uwiden_high v0"), "expected uwiden_high v0:\n{txt}");
    }

    #[test]
    fn vconst_insert_f16x8_bitcast_and_negative() {
        let src = "function %f() -> i16x8 {
            const0 = 0x00000000000000000000000000000000
        block0:
            v0 = vconst.i16x8 const0
            v1 = iconst.i16 0x3c00
            v2 = bitcast.f16 v1
            v3 = bitcast.i16 v2
            v4 = insertlane v0, v3, 0
            v5 = iconst.i16 0x4000
            v6 = insertlane v4, v5, 1
            v7 = iconst.i16 0x4200
            v8 = insertlane v6, v7, 2
            v9 = iconst.i16 0x4400
            v10 = insertlane v8, v9, 3
            v11 = iconst.i16 0x4500
            v12 = insertlane v10, v11, 4
            v13 = iconst.i16 0x4600
            v14 = insertlane v12, v13, 5
            v15 = iconst.i16 0x4700
            v16 = insertlane v14, v15, 6
            v17 = iconst.i16 0x4800
            v18 = insertlane v16, v17, 7
            return v18
        }";
        let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut after = before.clone();
        assert!(vconst_insert(&mut after) >= 1, "expected fold:\n{}", after.display());
        let txt = format!("{}", after.display());
        assert!(
            txt.contains("0x48004700460045004400420040003c00"),
            "unexpected constant bytes:\n{txt}"
        );
        assert!(
            !txt.contains("insertlane"),
            "expected all insertlanes folded:\n{txt}"
        );
        // Verify the replacement passes Cranelift verifier and matches lane bits.
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&after, &flags).unwrap();

        // Negative: a dynamic lane must remain an insertlane.
        let dyn_src = "function %g(i32) -> i32x4 {
            const0 = 0x00000000000000000000000000000000
        block0(v0: i32):
            v1 = vconst.i32x4 const0
            v2 = iconst.i32 1
            v3 = insertlane v1, v2, 0
            v4 = insertlane v3, v0, 1
            v5 = iconst.i32 3
            v6 = insertlane v4, v5, 2
            v7 = iconst.i32 4
            v8 = insertlane v6, v7, 3
            return v8
        }";
        let mut dg = cranelift_reader::parse_functions(dyn_src).unwrap().remove(0);
        vconst_insert(&mut dg);
        let dtxt = format!("{}", dg.display());
        assert!(dtxt.contains("v4 = insertlane") && dtxt.contains("v8 = insertlane"), "{dtxt}");
    }

    #[test]
    fn voverwrite_dead_severs_base_and_guards_multiuse() {
        let src = "function %f(f32x4, f32, f32, f32, f32) -> f32x4 {
        block0(v0: f32x4, v1: f32, v2: f32, v3: f32, v4: f32):
            v5 = insertlane v0, v1, 0
            v6 = insertlane v5, v2, 1
            v7 = insertlane v6, v3, 2
            v8 = insertlane v7, v4, 3
            return v8
        }";
        let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut after = before.clone();
        assert_eq!(voverwrite_dead(&mut after), 1, "expected sever:\n{}", after.display());
        let txt = format!("{}", after.display());
        assert!(txt.contains("vconst.f32x4"), "expected vconst 0 base:\n{txt}");
        assert!(
            !txt.contains("insertlane v0"),
            "dead base v0 must not remain in insertlane:\n{txt}"
        );
        let cfg = crate::diffcheck::Config {
            trials: 64,
            ..crate::diffcheck::Config::default()
        };
        if let Err(m) =
            crate::diffcheck::check(&before, &after, &crate::diffcheck::Facts::default(), &cfg)
        {
            panic!("voverwrite_dead miscompiled: {m}\n{}", after.display());
        }

        // Negative: intermediate v5 has two uses -> must NOT sever v0.
        let neg = "function %g(f32x4, f32, f32, f32, f32) -> f32x4 {
        block0(v0: f32x4, v1: f32, v2: f32, v3: f32, v4: f32):
            v5 = insertlane v0, v1, 0
            v6 = insertlane v5, v2, 1
            v7 = insertlane v6, v3, 2
            v8 = insertlane v7, v4, 3
            v9 = fadd v8, v5
            return v9
        }";
        let mut nf = cranelift_reader::parse_functions(neg).unwrap().remove(0);
        assert_eq!(voverwrite_dead(&mut nf), 0);
    }
}

