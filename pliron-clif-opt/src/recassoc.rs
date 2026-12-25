//! Regroup integer add/sub trees along a vector loop recurrence
//! (`PLIRON_RECASSOC`, step `recassoc` after `slprec`).
//!
//! In a loop of one block, or of a header and a latch only the header enters,
//! that carries a vector around its back edge (a block
//! parameter whose back-edge argument depends on the parameter), an add/sub
//! tree mixing the carried value with this trip's other values is regrouped
//! so the carried value enters last: `(a - c) + t` is `a + (t - c)`,
//! `(a + q) + t` is `a + (q + t)`, `t - (a - q)` is `(t + q) - a`, and so on.
//! The trip's own operands are then combined off the recurrence, and each
//! level is one op fewer on the carried chain. Wrapping arithmetic, so exact.
//!
//! png's Paeth unfilter as `slprec` emits it computes `pc = |(a - c) + (b -
//! c)|` with `a` the pixel just written. As `a + ((b - c) - c)` the add is
//! one aarch64 `uaddw` from the byte vector, and with `|uwiden x - uwiden y|`
//! lowered to one `uabdl` (`PLIRON_A64_UABDL`) the carried chain goes from 8
//! dependent vector ops to 6 (LLVM's 2-lane form: 7). When the inner op has
//! another use it stays, and the regrouping costs one op: taken anyway, a
//! loop whose carried value is a vector is latency-bound by construction.
//!
//! Vector integer types only: a scalar add is one cycle and its chain rarely
//! binds. Linear: one closure per carried parameter (at most
//! `MAX_PARAMS`), one pass over the loop's blocks.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Block, BlockArg, Function, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_PARAMS: usize = 8;
const MAX_INSTS: usize = 4096;

/// `v`'s defining `iadd`/`isub` in the loop's blocks `lb`, as `(opcode, lhs, rhs)`.
fn addsub(func: &Function, lb: [Block; 2], v: Value) -> Option<(Opcode, Value, Value)> {
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    if !func.layout.inst_block(i).is_some_and(|x| lb.contains(&x)) {
        return None;
    }
    match func.dfg.insts[i] {
        InstructionData::Binary { opcode: op @ (Opcode::Iadd | Opcode::Isub), args } => {
            Some((op, func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1])))
        }
        _ => None,
    }
}

fn dests(func: &Function, b: Block) -> Vec<Block> {
    let Some(t) = func.layout.last_inst(b) else {
        return Vec::new();
    };
    func.dfg.insts[t]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .map(|bc| bc.block(&func.dfg.value_lists))
        .collect()
}

/// Uses of `v` among the loop's instructions (for the trace).
fn uses(func: &Function, insts: &[cranelift_codegen::ir::Inst], v: Value) -> usize {
    insts.iter().map(|&i| func.dfg.inst_values(i).filter(|&x| func.dfg.resolve_aliases(x) == v).count()).sum()
}

pub fn run(func: &mut Function) -> usize {
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut preds: FxHashMap<Block, Vec<Block>> = FxHashMap::default();
    for &b in &blocks {
        for d in dests(func, b) {
            preds.entry(d).or_default().push(b);
        }
    }
    // A loop is a block that branches to itself, or a header `h` and a
    // latch `l` whose only predecessor is `h` and that branches back to it.
    let mut loops: Vec<(Block, Block)> = Vec::new();
    for &l in &blocks {
        for h in dests(func, l) {
            if h == l {
                loops.push((l, l));
            } else if preds.get(&l).is_some_and(|p| p.len() == 1 && p[0] == h) && dests(func, h).contains(&l) {
                loops.push((h, l));
            }
        }
    }
    let mut n = 0;
    for (h, l) in loops {
        n += run_loop(func, h, l);
    }
    n
}

fn run_loop(func: &mut Function, b: Block, latch: Block) -> usize {
    let Some(term) = func.layout.last_inst(latch) else {
        return 0;
    };
    // The back edge's arguments (one edge from the latch into the header).
    let mut back: Option<Vec<Option<Value>>> = None;
    for bc in func.dfg.insts[term].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
        if bc.block(&func.dfg.value_lists) != b {
            continue;
        }
        if back.is_some() {
            return 0;
        }
        back = Some(
            bc.args(&func.dfg.value_lists)
                .map(|a| match a {
                    BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                    _ => None,
                })
                .collect(),
        );
    }
    let Some(back) = back else {
        return 0;
    };
    let params: Vec<Value> = func.dfg.block_params(b).to_vec();
    let vparams: Vec<(usize, Value)> = params
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, p)| {
            let t = func.dfg.value_type(p);
            t.is_vector() && t.lane_type().is_int()
        })
        .collect();
    if vparams.is_empty() || vparams.len() > MAX_PARAMS {
        return 0;
    }
    let mut insts: Vec<_> = func.layout.block_insts(b).collect();
    if latch != b {
        insts.extend(func.layout.block_insts(latch));
    }
    if insts.len() > MAX_INSTS {
        return 0;
    }
    // Values of `b` that depend on a carried parameter: the union of the
    // closures of the parameters whose back-edge argument is in their own.
    let mut dep: FxHashSet<Value> = FxHashSet::default();
    for &(k, p) in &vparams {
        let Some(Some(arg)) = back.get(k).copied() else {
            continue;
        };
        let mut c: FxHashSet<Value> = FxHashSet::default();
        c.insert(p);
        for &i in &insts {
            if func.dfg.inst_values(i).any(|v| c.contains(&func.dfg.resolve_aliases(v))) {
                c.extend(func.dfg.inst_results(i).iter().copied());
            }
        }
        if c.contains(&arg) {
            dep.extend(c);
        }
    }
    if dep.is_empty() {
        return 0;
    }
    let mut n = 0;
    for &i in &insts {
        let (op, x, y) = match func.dfg.insts[i] {
            InstructionData::Binary { opcode: op @ (Opcode::Iadd | Opcode::Isub), args } => {
                (op, func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]))
            }
            _ => continue,
        };
        let r = func.dfg.first_result(i);
        let ty = func.dfg.value_type(r);
        if !(ty.is_vector() && ty.lane_type().is_int()) {
            continue;
        }
        let (dx, dy) = (dep.contains(&x), dep.contains(&y));
        if dx == dy {
            continue;
        }
        // The dependent operand's own add/sub, with exactly one dependent
        // side `p` and the other `q`.
        let d = if dx { x } else { y };
        let Some((iop, l, rr)) = addsub(func, [b, latch], d) else {
            continue;
        };
        if func.dfg.value_type(l) != ty || func.dfg.value_type(rr) != ty {
            continue;
        }
        let (dl, dr) = (dep.contains(&l), dep.contains(&rr));
        if dl == dr {
            continue;
        }
        // `d = p + q`, `d = p - q` or `d = q - p`.
        enum Inner {
            Add,
            PMinusQ,
            QMinusP,
        }
        let (p, q, inner) = match (iop, dl) {
            (Opcode::Iadd, true) => (l, rr, Inner::Add),
            (Opcode::Iadd, false) => (rr, l, Inner::Add),
            (Opcode::Isub, true) => (l, rr, Inner::PMinusQ),
            (_, _) => (rr, l, Inner::QMinusP),
        };
        // `e` is the outer op's other operand (independent of the carried
        // value). Each row is the regrouped form: `t` off the chain, then
        // the outer op on `p`.
        let e = if dx { y } else { x };
        // (t-op, t-lhs, t-rhs, outer-op, outer-has-p-first)
        let (top, ta, tb, oop, pfirst) = match (op, dx, inner) {
            // (p + q) + e = p + (q + e); (p - q) + e = p + (e - q);
            // (q - p) + e = (q + e) - p.
            (Opcode::Iadd, _, Inner::Add) => (Opcode::Iadd, q, e, Opcode::Iadd, true),
            (Opcode::Iadd, _, Inner::PMinusQ) => (Opcode::Isub, e, q, Opcode::Iadd, true),
            (Opcode::Iadd, _, Inner::QMinusP) => (Opcode::Iadd, q, e, Opcode::Isub, false),
            // (p + q) - e = p + (q - e); (p - q) - e = p - (q + e);
            // (q - p) - e = (q - e) - p.
            (_, true, Inner::Add) => (Opcode::Isub, q, e, Opcode::Iadd, true),
            (_, true, Inner::PMinusQ) => (Opcode::Iadd, q, e, Opcode::Isub, true),
            (_, true, Inner::QMinusP) => (Opcode::Isub, q, e, Opcode::Isub, false),
            // e - (p + q) = (e - q) - p; e - (p - q) = (e + q) - p;
            // e - (q - p) = p + (e - q).
            (_, false, Inner::Add) => (Opcode::Isub, e, q, Opcode::Isub, false),
            (_, false, Inner::PMinusQ) => (Opcode::Iadd, e, q, Opcode::Isub, false),
            (_, false, Inner::QMinusP) => (Opcode::Isub, e, q, Opcode::Iadd, true),
        };
        if !pliron_cfg::bisect("recassoc") {
            continue;
        }
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::recassoc", "{} block{}: {} ({} uses of {})",
                func.name, b.as_u32(), func.dfg.display_inst(i), uses(func, &insts, d), d);
        }
        let mut pos = FuncCursor::new(func).at_inst(i);
        let t = if top == Opcode::Iadd { pos.ins().iadd(ta, tb) } else { pos.ins().isub(ta, tb) };
        let (a0, a1) = if pfirst { (p, t) } else { (t, p) };
        let func = pos.func;
        if oop == Opcode::Iadd {
            func.replace(i).iadd(a0, a1);
        } else {
            func.replace(i).isub(a0, a1);
        }
        n += 1;
    }
    n
}
