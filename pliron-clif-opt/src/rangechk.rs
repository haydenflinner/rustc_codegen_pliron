//! `PLIRON_RANGECHK`: the two bounds checks of `&v[s..s + K]` as one.
//!
//! A range index checks `s > s + K` (the end wrapped) and then
//! `s + K > len`, each a branch to the same panic. When `K` is a power of
//! two and `s` a multiple of `K`, the two together are exactly
//! `(s | (K - 1)) >= len`: without wrap `s | (K - 1)` is `s + K - 1`, and
//! the only `s` whose `s + K` wraps is `2^64 - K`, where `s | (K - 1)` is
//! all ones, never below `len`. image's `get_pixel`/`put_pixel` index a
//! pixel's four bytes this way on every tap of the resampler (LLVM emits
//! the `orr`/`bfi` form). The first branch takes the combined test, the
//! second becomes a jump.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};

fn iconst(func: &Function, v: Value) -> Option<u64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.try_value_def(v)? {
        ValueDef::Result(i, 0) => match func.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits() as u64),
            _ => None,
        },
        _ => None,
    }
}

/// `v` as a constant: an `iconst`, or a block parameter every incoming
/// edge passes the same `iconst` (loop rotation leaves `s + 4` with its
/// `4` a header parameter).
fn const_of(func: &Function, cfg: &ControlFlowGraph, v: Value) -> Option<u64> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(c) = iconst(func, v) {
        return Some(c);
    }
    let ValueDef::Param(b, j) = func.dfg.try_value_def(v)? else { return None };
    if func.layout.entry_block() == Some(b) {
        return None;
    }
    let mut k = None;
    for p in cfg.pred_iter(b) {
        for bc in func.dfg.insts[p.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
            if bc.block(&func.dfg.value_lists) != b {
                continue;
            }
            let c = bc.args(&func.dfg.value_lists).nth(j)?.as_value().and_then(|a| iconst(func, a))?;
            if k.is_some_and(|k0| k0 != c) {
                return None;
            }
            k = Some(c);
        }
    }
    k
}

/// Two edges into the panic do the same: the same `(block, args)`, or two
/// argument-free blocks with the same straight-line code (edge sinking
/// copies the panic message's stores onto each failing edge) ending in a
/// jump to the same `(block, args)`.
fn same_fail(func: &Function, x: &(Block, Vec<BlockArg>), y: &(Block, Vec<BlockArg>)) -> bool {
    if x == y {
        return true;
    }
    if !x.1.is_empty() || !y.1.is_empty() || x.0 == y.0 {
        return false;
    }
    if !func.dfg.block_params(x.0).is_empty() || !func.dfg.block_params(y.0).is_empty() {
        return false;
    }
    let xi: Vec<Inst> = func.layout.block_insts(x.0).collect();
    let yi: Vec<Inst> = func.layout.block_insts(y.0).collect();
    if xi.len() != yi.len() || xi.len() > 16 {
        return false;
    }
    let mut map: Vec<(Value, Value)> = Vec::new();
    let m = |map: &Vec<(Value, Value)>, v: Value| {
        let v = func.dfg.resolve_aliases(v);
        map.iter().find(|&&(b, _)| b == v).map_or(v, |&(_, a)| a)
    };
    let mut pool = cranelift_codegen::ir::ValueListPool::new();
    for (&a, &b) in xi.iter().zip(&yi) {
        let (da, db) = (&func.dfg.insts[a], &func.dfg.insts[b]);
        if da.opcode() != db.opcode() {
            return false;
        }
        if da.opcode().is_branch() {
            let (Some((ta, aa)), Some((tb, ab))) = (jump_of(func, a), jump_of(func, b)) else { return false };
            let ab: Vec<BlockArg> = ab.into_iter().map(|v| v.map_value(|v| m(&map, v))).collect();
            return ta == tb && aa == ab && a == *xi.last().unwrap();
        }
        if da.opcode().is_call() || !matches!(da.opcode(), Opcode::Store | Opcode::StackAddr | Opcode::Iconst | Opcode::Iadd) {
            return false;
        }
        let ra: Vec<Value> = func.dfg.inst_results(a).to_vec();
        let rb: Vec<Value> = func.dfg.inst_results(b).to_vec();
        if ra.len() != rb.len() || ra.iter().zip(&rb).any(|(&p, &q)| func.dfg.value_type(p) != func.dfg.value_type(q)) {
            return false;
        }
        let mut dbm = db.clone();
        for arg in dbm.arguments_mut(&mut pool) {
            *arg = m(&map, *arg);
        }
        let mut dam = da.clone();
        for arg in dam.arguments_mut(&mut pool) {
            *arg = func.dfg.resolve_aliases(*arg);
        }
        if dam != dbm {
            return false;
        }
        map.extend(rb.into_iter().zip(ra));
    }
    false
}

fn jump_of(func: &Function, i: Inst) -> Option<(Block, Vec<BlockArg>)> {
    let InstructionData::Jump { destination, .. } = func.dfg.insts[i] else { return None };
    let pool = &func.dfg.value_lists;
    Some((destination.block(pool), destination.args(pool).collect()))
}

/// `v` has at least `k` trailing zero bits.
fn low_zero(func: &Function, v: Value, k: u32, depth: u32) -> bool {
    if k == 0 {
        return true;
    }
    let v = func.dfg.resolve_aliases(v);
    if let Some(c) = iconst(func, v) {
        return c.trailing_zeros() >= k;
    }
    if depth > 6 {
        return false;
    }
    let Some(ValueDef::Result(i, 0)) = func.dfg.try_value_def(v) else { return false };
    match func.dfg.insts[i] {
        InstructionData::Binary { opcode: Opcode::Ishl, args: [x, s] } => match iconst(func, s) {
            Some(s) if s < 64 => s as u32 >= k || low_zero(func, x, k - s as u32, depth + 1),
            _ => false,
        },
        InstructionData::Binary { opcode: Opcode::Imul | Opcode::Band, args: [x, y] } => {
            low_zero(func, x, k, depth + 1) || low_zero(func, y, k, depth + 1)
        }
        InstructionData::Binary { opcode: Opcode::Iadd | Opcode::Isub | Opcode::Bor, args: [x, y] } => {
            low_zero(func, x, k, depth + 1) && low_zero(func, y, k, depth + 1)
        }
        _ => false,
    }
}

/// `c` as `a <u b` / `a >u b` facts: returns `(big, small)` such that `c`
/// is true exactly when `big >u small` (with `negated` when `c` is the
/// complement, `big <=u small`).
fn ugt(func: &Function, c: Value) -> Option<(Value, Value, bool)> {
    let c = func.dfg.resolve_aliases(c);
    let Some(ValueDef::Result(i, 0)) = func.dfg.try_value_def(c) else { return None };
    let InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: [a, b] } = func.dfg.insts[i] else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    match cond {
        IntCC::UnsignedGreaterThan => Some((a, b, false)),
        IntCC::UnsignedLessThan => Some((b, a, false)),
        IntCC::UnsignedLessThanOrEqual => Some((a, b, true)),
        IntCC::UnsignedGreaterThanOrEqual => Some((b, a, true)),
        _ => None,
    }
}

/// `brif`'s condition and its two edges as (fail, ok) given that the
/// condition being true means `fail_when_true`.
fn brif_edges(func: &Function, t: Inst) -> Option<(Value, (Block, Vec<BlockArg>), (Block, Vec<BlockArg>))> {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { return None };
    let pool = &func.dfg.value_lists;
    let e = |k: usize| (blocks[k].block(pool), blocks[k].args(pool).collect::<Vec<_>>());
    Some((arg, e(0), e(1)))
}

fn pure_body(func: &Function, b: Block, term: Inst) -> bool {
    func.layout.block_insts(b).filter(|&i| i != term).all(|i| {
        let op = func.dfg.insts[i].opcode();
        !(op.can_store() || op.is_call() || op.can_trap() || op.other_side_effects() || op.can_load())
    })
}

pub fn run(func: &mut Function, cfg: &ControlFlowGraph, dt: &DominatorTree) -> usize {
    struct Plan {
        a_term: Inst,
        b_term: Inst,
        s: Value,
        len: Value,
        k: u64,
        fail: (Block, Vec<BlockArg>),
        a_ok: (Block, Vec<BlockArg>),
        b_ok: (Block, Vec<BlockArg>),
    }
    let mut plans = Vec::new();
    for a in func.layout.blocks() {
        let Some(at) = func.layout.last_inst(a) else { continue };
        let Some((c1, e0, e1)) = brif_edges(func, at) else { continue };
        // `c1`: `s >u s + K` (the end wrapped).
        let Some((big, small, neg1)) = ugt(func, c1) else { continue };
        let Some(ValueDef::Result(ai, 0)) = func.dfg.try_value_def(small) else { continue };
        let InstructionData::Binary { opcode: Opcode::Iadd, args: [p, q] } = func.dfg.insts[ai] else {
            continue;
        };
        let (p, q) = (func.dfg.resolve_aliases(p), func.dfg.resolve_aliases(q));
        let s = big;
        let k = if p == s { const_of(func, cfg, q) } else if q == s { const_of(func, cfg, p) } else { None };
        let Some(k) = k else { continue };
        let ty = func.dfg.value_type(s);
        if ty.is_vector() || k == 0 || !k.is_power_of_two() || k >= (1u64 << 32) {
            continue;
        }
        let end = small;
        let (fail, ok) = if neg1 { (e1, e0) } else { (e0, e1) };
        // `ok` is the second check's block, reached from `a` only.
        let b = ok.0;
        if b == fail.0 || !ok.1.is_empty() {
            continue;
        }
        let mut preds = cfg.pred_iter(b);
        if !matches!((preds.next(), preds.next()), (Some(_), None)) {
            continue;
        }
        let Some(bt) = func.layout.last_inst(b) else { continue };
        let Some((c2, f0, f1)) = brif_edges(func, bt) else { continue };
        // `c2`: `s + K >u len`.
        let Some((big2, small2, neg2)) = ugt(func, c2) else { continue };
        if big2 != end {
            continue;
        }
        let len = small2;
        let (fail2, ok2) = if neg2 { (f1, f0) } else { (f0, f1) };
        if !same_fail(func, &fail, &fail2) || ok2.0 == b {
            continue;
        }
        // `len` and the fail edge's arguments are available in `a`.
        let avail = |v: Value| match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
            ValueDef::Result(i, _) => {
                func.layout.inst_block(i).is_some_and(|ib| ib != b) && dt.dominates(i, at, &func.layout)
            }
            ValueDef::Param(pb, _) => pb != b && dt.block_dominates(pb, a),
            ValueDef::Union(..) => false,
        };
        if !avail(len) || !fail.1.iter().all(|x| x.as_value().is_none_or(avail)) {
            continue;
        }
        if !pure_body(func, b, bt) || !low_zero(func, s, k.trailing_zeros(), 0) {
            continue;
        }
        plans.push(Plan { a_term: at, b_term: bt, s, len, k, fail, a_ok: ok, b_ok: ok2 });
    }
    let n = plans.len();
    for pl in plans {
        let ty = func.dfg.value_type(pl.s);
        let mut cur = FuncCursor::new(func).at_inst(pl.a_term);
        let m = cur.ins().iconst(ty, (pl.k - 1) as i64);
        let o = cur.ins().bor(pl.s, m);
        let c = cur.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, o, pl.len);
        let a_term = pl.a_term;
        cur.func.replace(a_term).brif(c, pl.fail.0, &pl.fail.1, pl.a_ok.0, &pl.a_ok.1);
        cur.func.replace(pl.b_term).jump(pl.b_ok.0, &pl.b_ok.1);
    }
    n
}
