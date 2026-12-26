//! Tests on a block parameter that every incoming edge already decided
//! (default on; `PLIRON_EDGEKNOWN=0` off). Two relatives live here:
//! `selects` (`PLIRON_SELKNOWN=0` off) folds selects whose condition is
//! decided where they stand (`PLIRON_SELKNOWN_COND=1`, opt-in: also on any
//! branch condition, not only equality tests), and `retests` (`PLIRON_RETEST=0` off)
//! folds a branch that repeats the test on its block's only way in.
//!
//! `b(p): brif (p == 0), X, Y` where each predecessor reaches `b` over an
//! edge of its own `brif` that settles whether the argument for `p` is
//! zero:
//!
//! ```text
//! block0:  brif (len == 0), exit, head(len)          ; len != 0 on the edge
//! latch:   rest = isub len, n
//!          brif (len != n), head(rest), exit          ; rest != 0 on the edge
//! head(l): brif (l == 0), empty, body                 ; never taken
//! ```
//!
//! regex's `InstPtrs::next` (`if data.is_empty() { return None }`, then
//! `for b in data.iter()`): the rotated loop keeps the guard on both
//! edges and the slice iterator's first `ptr == end` — `len == 0` after
//! folding — is retested in the header on every iteration. jumpthread's
//! facts are per dominating branch on one value; here the value differs
//! per edge (a block argument) and the latch's fact is about a
//! difference. An edge's argument is known when it is a constant, the
//! predecessor's own condition, the value that condition compares with
//! zero, or `isub`/`bxor` of the two values it compares for equality.
//! When all edges agree the `brif` becomes a `jump`.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef};

fn iconst(func: &Function, v: Value) -> Option<i64> {
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    }
}

/// `v` as an equality test: `(x, y, true)` for `x != y`, `false` for `==`.
fn eq_test(func: &Function, v: Value) -> Option<(Value, Value, bool)> {
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::IntCompare { cond, args, .. } if matches!(cond, IntCC::Equal | IntCC::NotEqual) => Some((
            func.dfg.resolve_aliases(args[0]),
            func.dfg.resolve_aliases(args[1]),
            cond == IntCC::NotEqual,
        )),
        _ => None,
    }
}

/// `q` where `sum` is `x + q` (either operand order).
fn added(func: &Function, x: Value, sum: Value) -> Option<Value> {
    match func.dfg.insts[func.dfg.value_def(sum).inst()?] {
        InstructionData::Binary { opcode: Opcode::Iadd, args } => {
            let (p, q) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
            if p == x {
                Some(q)
            } else if q == x {
                Some(p)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `a` is non-zero (`Some(true)`), zero (`Some(false)`) or
/// undecided when control leaves `term` over its `then` (or else) edge.
fn edge_fact(func: &Function, term: Inst, then: bool, a: Value) -> Option<bool> {
    let a = func.dfg.resolve_aliases(a);
    if let Some(k) = iconst(func, a) {
        // Narrow constants carry their bits sign-extended or not; zero is zero.
        let bits = func.dfg.value_type(a).bits();
        let k = if bits >= 64 { k as u64 } else { (k as u64) & ((1u64 << bits) - 1) };
        return Some(k != 0);
    }
    let InstructionData::Brif { arg, .. } = func.dfg.insts[term] else {
        return None;
    };
    let c = func.dfg.resolve_aliases(arg);
    if c == a {
        return Some(then);
    }
    let (x, y, ne) = eq_test(func, c)?;
    // `x != y` holds on this edge?
    let differ = ne == then;
    if (x == a && iconst(func, y) == Some(0)) || (y == a && iconst(func, x) == Some(0)) {
        return Some(differ);
    }
    if let Some(d) = func.dfg.value_def(a).inst()
        && let InstructionData::Binary { opcode: Opcode::Isub | Opcode::Bxor, args } = func.dfg.insts[d]
    {
        let (p, q) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        if (p == x && q == y) || (p == y && q == x) {
            return Some(differ);
        }
    }
    None
}

/// The fact for `b`'s parameter `pi` if every incoming edge agrees.
fn param_fact(func: &Function, cfg: &ControlFlowGraph, b: Block, pi: usize) -> Option<bool> {
    let mut known: Option<bool> = None;
    for pred in cfg.pred_iter(b) {
        let dests = func.dfg.insts[pred.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let hits: Vec<usize> = (0..dests.len()).filter(|&i| dests[i].block(&func.dfg.value_lists) == b).collect();
        let [i] = hits[..] else { return None };
        let Some(BlockArg::Value(a)) = dests[i].args(&func.dfg.value_lists).nth(pi) else {
            return None;
        };
        let mut fact = edge_fact(func, pred.inst, i == 0, a);
        // A plain `jump` out of a block with one predecessor: the edge
        // into that block decided it (a split edge, a landing block).
        if fact.is_none()
            && matches!(func.dfg.insts[pred.inst], InstructionData::Jump { .. })
            && Some(pred.block) != func.layout.entry_block()
        {
            let mut ps = cfg.pred_iter(pred.block);
            if let (Some(pp), None) = (ps.next(), ps.next()) {
                let d2 = func.dfg.insts[pp.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let h2: Vec<usize> =
                    (0..d2.len()).filter(|&i| d2[i].block(&func.dfg.value_lists) == pred.block).collect();
                if let [j] = h2[..] {
                    fact = edge_fact(func, pp.inst, j == 0, a);
                }
            }
        }
        match (fact, known) {
            (Some(f), None) => known = Some(f),
            (Some(f), Some(k)) if f == k => {}
            _ => return None,
        }
    }
    known
}

/// Returns the number of `brif`s that became `jump`s.
pub fn run(func: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let entry = func.layout.entry_block();
    let blocks: Vec<Block> = func.layout.blocks().collect();
    // Parameter -> (its block, its index).
    let mut home: rustc_hash::FxHashMap<Value, (Block, usize)> = rustc_hash::FxHashMap::default();
    for &b in &blocks {
        if Some(b) == entry {
            continue;
        }
        for (i, &p) in func.dfg.block_params(b).iter().enumerate() {
            home.insert(p, (b, i));
        }
    }
    let mut facts: rustc_hash::FxHashMap<Value, Option<bool>> = rustc_hash::FxHashMap::default();
    let mut n = 0;
    for b in blocks {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[t] else {
            continue;
        };
        // The tested parameter (of this block or one that dominates it:
        // a parameter's value is fixed once its block is entered), and
        // whether non-zero takes the `then` edge.
        let c = func.dfg.resolve_aliases(arg);
        let (p, nz_then) = if home.contains_key(&c) {
            (c, true)
        } else if let Some((x, y, ne)) = eq_test(func, c) {
            if home.contains_key(&x) && iconst(func, y) == Some(0) {
                (x, ne)
            } else if home.contains_key(&y) && iconst(func, x) == Some(0) {
                (y, ne)
            } else if let Some(q) = added(func, x, y).or_else(|| added(func, y, x))
                && home.contains_key(&q)
            {
                // `x == x + q` is `q == 0` (a slice iterator's
                // `ptr == ptr + len` before the egraph folds it).
                (q, ne)
            } else {
                continue;
            }
        } else {
            continue;
        };
        let (hb, pi) = home[&p];
        let Some(nz) = *facts.entry(p).or_insert_with(|| param_fact(func, &cfg, hb, pi)) else {
            continue;
        };
        if !pliron_cfg::bisect("edgeknown") {
            continue;
        }
        let keep = if nz == nz_then { bt } else { bf };
        let (kb, kargs): (Block, Vec<BlockArg>) =
            (keep.block(&func.dfg.value_lists), keep.args(&func.dfg.value_lists).collect());
        func.layout.remove_inst(t);
        FuncCursor::new(func).at_bottom(b).ins().jump(kb, &kargs);
        n += 1;
    }
    n
}

/// 3-bit trichotomy mask for `IntCompare`: bit 0 = `<`, bit 1 = `==`, bit 2 = `>`.
/// Returns `(is_signed_opt, mask)` where `is_signed_opt == None` for `==`/`!=`
/// (valid for both signed and unsigned comparisons).
fn rel_mask(cc: IntCC) -> (Option<bool>, u8) {
    match cc {
        IntCC::Equal => (None, 0b010),
        IntCC::NotEqual => (None, 0b101),
        IntCC::UnsignedLessThan => (Some(false), 0b001),
        IntCC::UnsignedLessThanOrEqual => (Some(false), 0b011),
        IntCC::UnsignedGreaterThan => (Some(false), 0b100),
        IntCC::UnsignedGreaterThanOrEqual => (Some(false), 0b110),
        IntCC::SignedLessThan => (Some(true), 0b001),
        IntCC::SignedLessThanOrEqual => (Some(true), 0b011),
        IntCC::SignedGreaterThan => (Some(true), 0b100),
        IntCC::SignedGreaterThanOrEqual => (Some(true), 0b110),
    }
}

fn swap_mask(m: u8) -> u8 {
    ((m & 1) << 2) | (m & 2) | ((m >> 2) & 1)
}

/// Canonical `(a, b, is_signed_opt, mask)` for an `IntCompare` (`a.as_u32() <= b.as_u32()`).
fn cmp_key(func: &Function, v: Value) -> Option<(Value, Value, Option<bool>, u8)> {
    let InstructionData::IntCompare { cond, args, .. } =
        func.dfg.insts[func.dfg.value_def(v).inst()?]
    else {
        return None;
    };
    let (a, b) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    let (sgn, m) = rel_mask(cond);
    if a.as_u32() <= b.as_u32() {
        Some((a, b, sgn, m))
    } else {
        Some((b, a, sgn, swap_mask(m)))
    }
}

/// Resolve a pure single-`jump` trampoline block with no block params.
fn follow_trampoline(
    func: &Function,
    bc: cranelift_codegen::ir::BlockCall,
) -> (Block, Vec<BlockArg>) {
    let mut b = bc.block(&func.dfg.value_lists);
    let mut args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
    for _ in 0..2 {
        if !args.is_empty() || !func.dfg.block_params(b).is_empty() {
            break;
        }
        let first = func.layout.first_inst(b);
        let last = func.layout.last_inst(b);
        if first.is_some()
            && first == last
            && let InstructionData::Jump { destination, .. } = func.dfg.insts[last.unwrap()]
        {
            b = destination.block(&func.dfg.value_lists);
            args = destination.args(&func.dfg.value_lists).collect();
            continue;
        }
        break;
    }
    let args = args
        .into_iter()
        .map(|a| match a {
            BlockArg::Value(v) => BlockArg::Value(func.dfg.resolve_aliases(v)),
            other => other,
        })
        .collect();
    (b, args)
}

/// Same relational compare: identical predicate and operands. Equality
/// tests stay on `eq_key`, which also folds a swapped `==`/`!=`.
fn rel_key(func: &Function, v: Value) -> Option<(IntCC, Value, Value)> {
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::IntCompare { cond, args, .. }
            if !matches!(cond, IntCC::Equal | IntCC::NotEqual) =>
        {
            Some((
                cond,
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
            ))
        }
        _ => None,
    }
}

/// `(a, b, true)` for `a != b`, `false` for `a == b`, operands in a fixed
/// order.
fn eq_key(func: &Function, v: Value) -> Option<(Value, Value, bool)> {
    let (a, b, ne) = eq_test(func, v)?;
    Some(if a.as_u32() <= b.as_u32() { (a, b, ne) } else { (b, a, ne) })
}

/// A `brif` that repeats the test its block's only way in already made.
///
/// ```text
/// block0: brif (len == 0), empty, block2
/// block2: brif (len == 0), exit, loop          ; one predecessor: never taken
/// ```
///
/// The second test is a rotated loop's guard: `p == p + len` until
/// `cmpcancel` rewrites it at the end of the pipeline, and the last
/// dominator GVN then finds it equal to the caller's `is_empty` check —
/// after every pass that folds decided branches has run
/// (`tests/parity/closing.rs`: `cbz x1` twice in a row). Climbs
/// single-predecessor edges (at most eight) looking for a `brif` on the
/// same value, or on an `icmp eq/ne` of the same operands. A repeated
/// relational compare (`ult`/`ule`/`slt`/`sle` and the rest) with the
/// same operands is the same fact: `assume(i < n)` lowered as a branch
/// to unreachable, then the slice bounds check on `i < n`.
pub fn retests(func: &mut Function) -> usize {
    retests_inner(func, pliron_cfg::env_is("PLIRON_RETEST_TRICHOTOMY", "1"))
}

/// What the single-predecessor chain above `b` (at most eight edges) says
/// of the compare `c`: the same value tested, an `eq`/`ne` of the same
/// operands, the same relational compare, or (`trich`) the trichotomy of
/// the operands narrowed edge by edge.
fn decided_on_entry(func: &Function, cfg: &ControlFlowGraph, b: Block, c: Value, trich: bool) -> Option<bool> {
    let ck = eq_key(func, c);
    let rk = rel_key(func, c);
    let tk = if trich { cmp_key(func, c) } else { None };
    let mut avail: u8 = 0b111;
    let mut avail_sgn: Option<bool> = tk.and_then(|(_, _, s, _)| s);
    let mut cur = b;
    for _ in 0..8 {
        let mut ps = cfg.pred_iter(cur);
        let (Some(p), None) = (ps.next(), ps.next()) else { break };
        if p.block == cur {
            break;
        }
        if let InstructionData::Brif { arg: pa, blocks: [pt, pf], .. } = func.dfg.insts[p.inst] {
            let (tb, fb) = (pt.block(&func.dfg.value_lists), pf.block(&func.dfg.value_lists));
            if tb != fb {
                let taken = tb == cur;
                let pc = func.dfg.resolve_aliases(pa);
                if pc == c {
                    return Some(taken);
                }
                if let (Some((x, y, ne)), Some((px, py, pne))) = (ck, eq_key(func, pc))
                    && (x, y) == (px, py)
                {
                    // The operands differ on this edge iff `pne == taken`.
                    return Some((pne == taken) == ne);
                }
                if let (Some(rc), Some(prc)) = (rk, rel_key(func, pc))
                    && rc == prc
                {
                    return Some(taken);
                }
                if let (Some((tx, ty, _, tmask)), Some((px, py, psgn, pmask))) =
                    (tk, if trich { cmp_key(func, pc) } else { None })
                    && (tx, ty) == (px, py)
                    && (avail_sgn.is_none() || psgn.is_none() || avail_sgn == psgn)
                {
                    if avail_sgn.is_none() {
                        avail_sgn = psgn;
                    }
                    let em = if taken { pmask } else { !pmask & 0b111 };
                    avail &= em;
                    if avail == 0 {
                        return None;
                    }
                    if (avail & tmask) == avail {
                        return Some(true);
                    }
                    if (avail & tmask) == 0 {
                        return Some(false);
                    }
                }
            }
        }
        cur = p.block;
    }
    None
}

/// `PLIRON_RETEST_SEL`: a `select` whose condition the chain above its block
/// decides becomes the chosen arm. An early if-conversion leaves the third
/// compare of an `Ord::cmp` cascade as `select (a >u b), x, y` where the
/// branch form was `brif`: petgraph's `BinaryHeap` sift-down under
/// `PLIRON_EGSAFE_I128` (foldhash's `u128` in the same function gave it the
/// egraph) kept `eq`, `ult` and the select, and the trichotomy pair fold
/// below never saw the decided third compare.
fn retest_selects(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    blocks: &[Block],
    trich: bool,
    folded_cmps: &mut Vec<(Inst, Value)>,
) -> usize {
    let mut n = 0;
    for &b in blocks {
        let mut i = func.layout.first_inst(b);
        while let Some(inst) = i {
            i = func.layout.next_inst(inst);
            let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[inst] else {
                continue;
            };
            let c = func.dfg.resolve_aliases(args[0]);
            if func.dfg.value_def(c).inst().is_none_or(|ci| {
                !matches!(func.dfg.insts[ci], InstructionData::IntCompare { .. })
            }) {
                continue;
            }
            let Some(k) = decided_on_entry(func, cfg, b, c, trich) else { continue };
            if !pliron_cfg::bisect("edgeknown") {
                continue;
            }
            let pick = func.dfg.resolve_aliases(if k { args[1] } else { args[2] });
            let r = func.dfg.first_result(inst);
            func.layout.remove_inst(inst);
            func.dfg.clear_results(inst);
            func.dfg.change_to_alias(r, pick);
            // The compare goes too when nothing else reads it (the sweep
            // below), so the block can become a trampoline for the pair fold.
            if let Some(ci) = func.dfg.value_def(c).inst()
                && func.layout.inst_block(ci) == Some(b)
            {
                folded_cmps.push((ci, c));
            }
            n += 1;
        }
    }
    n
}

fn retests_inner(func: &mut Function, trich: bool) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut n = 0;
    let mut folded_cmps: Vec<(Inst, Value)> = Vec::new();
    if pliron_cfg::env_is("PLIRON_RETEST_SEL", "1") {
        n += retest_selects(func, &cfg, &blocks, trich, &mut folded_cmps);
    }
    for b in blocks {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[t] else {
            continue;
        };
        let c = func.dfg.resolve_aliases(arg);
        let known = decided_on_entry(func, &cfg, b, c, trich);
        let Some(k) = known else { continue };
        if !pliron_cfg::bisect("edgeknown") {
            continue;
        }
        let keep = if k { bt } else { bf };
        let (kb, kargs): (Block, Vec<BlockArg>) =
            (keep.block(&func.dfg.value_lists), keep.args(&func.dfg.value_lists).collect());
        func.layout.remove_inst(t);
        FuncCursor::new(func).at_bottom(b).ins().jump(kb, &kargs);
        if trich
            && let Some(ci) = func.dfg.value_def(c).inst()
            && func.layout.inst_block(ci) == Some(b)
            && matches!(func.dfg.insts[ci], InstructionData::IntCompare { .. })
        {
            folded_cmps.push((ci, c));
        }
        n += 1;
    }
    if trich {
        if !folded_cmps.is_empty() {
            let mut used: rustc_hash::FxHashSet<Value> = folded_cmps.iter().map(|&(_, v)| v).collect();
            let mut live: rustc_hash::FxHashSet<Value> = rustc_hash::FxHashSet::default();
            for blk in func.layout.blocks() {
                for inst in func.layout.block_insts(blk) {
                    for v in func.dfg.inst_values(inst) {
                        let rv = func.dfg.resolve_aliases(v);
                        if used.contains(&rv) {
                            live.insert(rv);
                        }
                    }
                }
            }
            used.clear();
            // A compare both a select and the block's `brif` read is listed twice.
            folded_cmps.sort_unstable();
            folded_cmps.dedup();
            for (ci, v) in folded_cmps {
                if !live.contains(&v) {
                    func.layout.remove_inst(ci);
                }
            }
        }
        n += fold_trichotomy_pairs(func);
    }
    n
}

/// Collapse 2-block `Ord::cmp` cascades left after trichotomy folds the 3rd
/// compare to an unconditional jump:
///
/// ```text
/// b:   brif (icmp eq a, b), T(args), mid
/// mid: brif (icmp ult a, b), F(fargs), T(args)   ; single pred b, pure
/// ```
///
/// becomes `brif (icmp ult a, b), F(fargs), T(args)` directly (and looks
/// through a pure single-`jump` trampoline on either arm of `mid`).
///
/// Soundness: `mid` has `b` as its sole predecessor and contains only pure
/// `IntCompare` definitions whose operands are available in `b`. When `a == b`,
/// `a < b` is false so the merged branch goes to `T(args)` — identical to `b`.
/// When `a != b`, the merged branch tests the exact same `a < b` condition and
/// takes the exact same edge (`F(fargs)` or `T(args)`).
fn fold_trichotomy_pairs(func: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut touched = rustc_hash::FxHashSet::default();
    let mut n = 0;
    for b in blocks {
        if !func.layout.is_block_inserted(b) || touched.contains(&b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg: pa, blocks: [pt, pf], .. } = func.dfg.insts[t] else {
            continue;
        };
        if pt.block(&func.dfg.value_lists) == pf.block(&func.dfg.value_lists) {
            continue;
        }
        let pc = func.dfg.resolve_aliases(pa);
        let Some((px, py, psgn, pmask)) = cmp_key(func, pc) else { continue };
        // Only handle `eq` (0b010) or `ne` (0b101) outer tests.
        let (mid_bc, outer_bc) = if pmask == 0b010 && psgn.is_none() {
            (pf, pt)
        } else if pmask == 0b101 && psgn.is_none() {
            (pt, pf)
        } else {
            continue;
        };
        if mid_bc.args(&func.dfg.value_lists).next().is_some() {
            continue;
        }
        let mid = mid_bc.block(&func.dfg.value_lists);
        if mid == b
            || touched.contains(&mid)
            || !func.layout.is_block_inserted(mid)
            || Some(mid) == func.layout.entry_block()
        {
            continue;
        }
        let mut ps = cfg.pred_iter(mid);
        let (Some(p0), None) = (ps.next(), ps.next()) else { continue };
        if p0.block != b || !func.dfg.block_params(mid).is_empty() {
            continue;
        }
        let Some(mt) = func.layout.last_inst(mid) else { continue };
        let InstructionData::Brif { arg: ma, blocks: [mt_t, mt_f], .. } = func.dfg.insts[mt]
        else {
            continue;
        };
        let mc = func.dfg.resolve_aliases(ma);
        let Some(mc_inst) = func.dfg.value_def(mc).inst() else { continue };
        let InstructionData::IntCompare { args: margs, .. } = func.dfg.insts[mc_inst] else {
            continue;
        };
        // `mid` must contain only `mc_inst` (optional) and `mt`.
        let mut pure_mid = true;
        for inst in func.layout.block_insts(mid) {
            if inst != mt && inst != mc_inst {
                pure_mid = false;
                break;
            }
        }
        if !pure_mid {
            continue;
        }
        let Some((mx, my, _, mmask)) = cmp_key(func, mc) else { continue };
        if (mx, my) != (px, py) {
            continue;
        }
        // Only merge strict `<` / `>` (`0b001` or `0b100`): when `a == b`,
        // `mc` is guaranteed false, so `mt_f` must match `outer_bc`.
        if mmask != 0b001 && mmask != 0b100 {
            continue;
        }
        let (outer_b, outer_args) = follow_trampoline(func, outer_bc);
        let (mt_f_b, mt_f_args) = follow_trampoline(func, mt_f);
        let (mt_t_b, mt_t_args) = follow_trampoline(func, mt_t);
        if mt_f_b != outer_b || mt_f_args != outer_args {
            continue;
        }
        if mt_t_b == mid || outer_b == mid {
            continue;
        }
        // Ensure `margs` are available in `b` (i.e. not defined inside `mid`).
        if margs.iter().any(|&v| {
            func.dfg
                .value_def(func.dfg.resolve_aliases(v))
                .inst()
                .is_some_and(|i| func.layout.inst_block(i) == Some(mid))
        }) {
            continue;
        }
        if !pliron_cfg::bisect("edgeknown") {
            continue;
        }
        touched.insert(b);
        touched.insert(mid);
        touched.insert(outer_bc.block(&func.dfg.value_lists));
        touched.insert(mt_t.block(&func.dfg.value_lists));
        touched.insert(mt_f.block(&func.dfg.value_lists));
        touched.insert(outer_b);
        touched.insert(mt_t_b);
        if func.layout.inst_block(mc_inst) == Some(mid) {
            func.layout.remove_inst(mc_inst);
            func.layout.insert_inst(mc_inst, t);
        }
        func.layout.remove_inst(t);
        if mt_t_b == outer_b && mt_t_args.len() == outer_args.len() {
            let mut diffs = 0usize;
            let mut ok = true;
            for (ta, fa) in mt_t_args.iter().zip(outer_args.iter()) {
                if ta == fa {
                    continue;
                }
                diffs += 1;
                match (ta, fa) {
                    (BlockArg::Value(tv), BlockArg::Value(fv))
                        if func.dfg.value_type(*tv) == func.dfg.value_type(*fv)
                            && (func.dfg.value_type(*tv).is_int()
                                || func.dfg.value_type(*tv).is_float()) => {}
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if diffs == 0 {
                FuncCursor::new(func)
                    .at_bottom(b)
                    .ins()
                    .jump(outer_b, &outer_args);
            } else if ok && diffs <= 2 {
                let mut cur = FuncCursor::new(func).at_bottom(b);
                let mut merged = Vec::with_capacity(outer_args.len());
                for (ta, fa) in mt_t_args.iter().zip(outer_args.iter()) {
                    if ta == fa {
                        merged.push(*ta);
                    } else if let (BlockArg::Value(tv), BlockArg::Value(fv)) = (ta, fa) {
                        merged.push(BlockArg::Value(cur.ins().select(mc, *tv, *fv)));
                    }
                }
                cur.ins().jump(outer_b, &merged);
            } else {
                FuncCursor::new(func)
                    .at_bottom(b)
                    .ins()
                    .brif(mc, mt_t_b, &mt_t_args, outer_b, &outer_args);
            }
        } else {
            FuncCursor::new(func)
                .at_bottom(b)
                .ins()
                .brif(mc, mt_t_b, &mt_t_args, outer_b, &outer_args);
        }
        func.layout.remove_inst(mt);
        func.layout.remove_block(mid);
        n += 1;
    }
    n
}

/// Selects whose condition is already decided where they stand.
///
/// A slice iterator's `next` — "at the end? stay : step" — if-converts to
/// `p' = select (icmp eq p, end), p, p + 1`, inside a loop that only runs
/// while `p != end`: the test is dead, and the select and its second
/// compare cost two instructions a trip (pulldown-cmark's
/// `scan_ch_repeat` loops: nine instructions where seven do).
/// Two sources of the fact:
/// - a dominating `brif` on an equal compare (same operands) whose edge
///   to this region is the block's only way in;
/// - a block parameter `p` whose every incoming edge is the "differs"
///   (or "equals") side of a `brif` comparing that edge's argument with
///   one common value `e`: then `p != e` (`p == e`) wherever `p` is
///   visible.
/// The select becomes an alias of the arm it always takes.
pub fn selects(func: &mut Function) -> usize {
    use cranelift_codegen::dominator_tree::DominatorTree;
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    if blocks.len() > 2000 {
        return 0;
    }
    // (operands, "differs" holds, region root).
    let mut facts: Vec<((Value, Value), bool, Block)> = Vec::new();
    // Any other branch condition (`icmp ult i, n`): (condition, its value,
    // region root). Only selects on that same value use these.
    let mut cfacts: Vec<(Value, bool, Block)> = Vec::new();
    let mut selconds: rustc_hash::FxHashSet<Value> = rustc_hash::FxHashSet::default();
    let implied = pliron_cfg::env_is("PLIRON_SELKNOWN_IMPL", "1");
    let kparam = implied && selknown_param();
    let zero_truth = pliron_cfg::env_is("PLIRON_SELKNOWN2", "1");
    if pliron_cfg::env_is("PLIRON_SELKNOWN_COND", "1") {
        for &b in &blocks {
            for i in func.layout.block_insts(b) {
                if let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[i] {
                    selconds.insert(func.dfg.resolve_aliases(args[0]));
                }
            }
        }
    } else if selknown_vec() {
        vec_loop_conds(func, &cfg, &domtree, &mut selconds);
    }
    let is_zero_const = |v: Value| -> bool {
        let Some(k) = iconst(func, v) else { return false };
        let bits = func.dfg.value_type(v).bits();
        if bits == 0 || bits > 64 {
            return false;
        }
        let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        (k as u64 & mask) == 0
    };
    for &b in &blocks {
        // Dominating branch: its single-predecessor successors.
        if let Some(t) = func.layout.last_inst(b)
            && let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[t]
        {
            let c = func.dfg.resolve_aliases(arg);
            let key = eq_key(func, c);
            let (tb, fb) = (bt.block(&func.dfg.value_lists), bf.block(&func.dfg.value_lists));
            if tb != fb && (key.is_some() || selconds.contains(&c)) {
                for (s, taken) in [(tb, true), (fb, false)] {
                    let mut ps = cfg.pred_iter(s);
                    if let (Some(_), None) = (ps.next(), ps.next()) {
                        match key {
                            // `ne` true and taken: differs. `ne` false and not taken: differs.
                            Some((x, y, ne)) => {
                                facts.push(((x, y), ne == taken, s));
                                // `icmp ne/eq x, 0` also decides the truthiness of `x` itself
                                // for `select x, a, b` in `s`'s dominated region.
                                if zero_truth {
                                    if is_zero_const(y) {
                                        cfacts.push((x, ne == taken, s));
                                    } else if is_zero_const(x) {
                                        cfacts.push((y, ne == taken, s));
                                    }
                                }
                                if implied && ne == taken {
                                    sel_implied(func, &cfg, x, y, s, &mut cfacts, 8);
                                    sel_implied(func, &cfg, y, x, s, &mut cfacts, 8);
                                }
                            }
                            None => cfacts.push((c, taken, s)),
                        }
                    }
                }
            }
        }
        // Block parameters decided on every edge.
        if Some(b) == func.layout.entry_block() {
            continue;
        }
        for (pi, &p) in func.dfg.block_params(b).iter().enumerate() {
            let mut common: Option<(Value, bool)> = None;
            let mut ok = true;
            let mut any = false;
            for pred in cfg.pred_iter(b) {
                any = true;
                let dests =
                    func.dfg.insts[pred.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let hits: Vec<usize> = (0..dests.len()).filter(|&i| dests[i].block(&func.dfg.value_lists) == b).collect();
                let fact = (|| {
                    let [i] = hits[..] else { return None };
                    let BlockArg::Value(a) = dests[i].args(&func.dfg.value_lists).nth(pi)? else { return None };
                    let a = func.dfg.resolve_aliases(a);
                    let InstructionData::Brif { arg, .. } = func.dfg.insts[pred.inst] else { return None };
                    let (x, y, ne) = eq_test(func, func.dfg.resolve_aliases(arg))?;
                    let e = if x == a {
                        y
                    } else if y == a {
                        x
                    } else {
                        return None;
                    };
                    // The other operand must not be this block's own
                    // parameter (it would be a different value per edge).
                    if func.dfg.block_params(b).contains(&e) {
                        return None;
                    }
                    Some((e, ne == (i == 0)))
                })();
                match (fact, common) {
                    (Some(f), None) => common = Some(f),
                    (Some(f), Some(c)) if f == c => {}
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && any && let Some((e, differs)) = common {
                // `e` reaches `b`: it is an operand in a predecessor that
                // `b` does not dominate (the loop's entry edge), or a
                // constant; require one such predecessor.
                let outside = cfg.pred_iter(b).any(|pr| !domtree.block_dominates(b, pr.block));
                if outside {
                    let key = if p.as_u32() <= e.as_u32() { (p, e) } else { (e, p) };
                    facts.push((key, differs, b));
                }
            }
        }
    }
    if facts.is_empty() && cfacts.is_empty() {
        return 0;
    }
    let mut n = 0;
    if implied && !cfacts.is_empty() {
        n += param_arms(func, &cfg, &domtree, &blocks, &cfacts);
    }
    // If-conversion also leaves the select *above* the branch that tests
    // the same condition (`p' = select (p == end), p, p + 1; brif (p ==
    // end), exit, body`): the select itself is not in the decided region,
    // its uses are. Every use in a decided block takes the arm directly.
    let mut sel: rustc_hash::FxHashMap<Value, ((Value, Value), bool, Value, Value)> = rustc_hash::FxHashMap::default();
    // Selects on a `cfacts` condition: (condition, true arm, false arm).
    let mut csel: rustc_hash::FxHashMap<Value, (Value, Value, Value)> = rustc_hash::FxHashMap::default();
    for &b in &blocks {
        for i in func.layout.block_insts(b) {
            if let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[i] {
                let c = func.dfg.resolve_aliases(args[0]);
                if let Some((x, y, ne)) = eq_key(func, c) {
                    sel.insert(func.dfg.first_result(i), ((x, y), ne, args[1], args[2]));
                } else if !cfacts.is_empty() {
                    csel.insert(func.dfg.first_result(i), (c, args[1], args[2]));
                }
            }
        }
    }
    for &b in &blocks {
        let live: Vec<&((Value, Value), bool, Block)> =
            facts.iter().filter(|f| domtree.block_dominates(f.2, b)).collect();
        let clive: Vec<&(Value, bool, Block)> =
            cfacts.iter().filter(|f| domtree.block_dominates(f.2, b)).collect();
        if live.is_empty() && clive.is_empty() {
            continue;
        }
        // The arm a select on a decided condition always takes here.
        let pick = |v: Value| -> Option<Value> {
            if let Some(&(key, ne, a, bb)) = sel.get(&v)
                && let Some(f) = live.iter().find(|f| f.0 == key)
            {
                return Some(if f.1 == ne { a } else { bb });
            }
            let &(c, a, bb) = csel.get(&v)?;
            let f = clive.iter().find(|f| f.0 == c)?;
            Some(if f.1 { a } else { bb })
        };
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for &i in &insts {
            let mut rmap: Vec<(Value, Value)> = Vec::new();
            for v in func.dfg.inst_values(i) {
                let rv = func.dfg.resolve_aliases(v);
                // Through single-edge join params (their argument dominates
                // the join, so it dominates this use too).
                let fv = if implied { crate::loopidiom::fwd_param(func, &cfg, rv) } else { rv };
                if kparam
                    && let Some(nv) = param_known(func, &cfg, &domtree, b, rv, &live, &clive)
                {
                    rmap.push((v, nv));
                    continue;
                }
                if let Some(mut nv) = pick(fv) {
                    // A decided select's arm may be another decided select
                    // (zip of zips: one `Option` join per level).
                    if implied {
                        for _ in 0..8 {
                            match pick(crate::loopidiom::fwd_param(func, &cfg, nv)) {
                                Some(n2) => nv = n2,
                                None => break,
                            }
                        }
                    }
                    rmap.push((v, nv));
                }
            }
            if rmap.is_empty() || !pliron_cfg::bisect("edgeknown") {
                continue;
            }
            func.dfg.map_inst_values(i, |v| rmap.iter().find(|(o, _)| *o == v).map_or(v, |&(_, nv)| nv));
            n += 1;
        }
        for i in insts {
            if func.layout.inst_block(i).is_none() {
                continue;
            }
            let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[i] else { continue };
            let c = func.dfg.resolve_aliases(args[0]);
            // The condition is true when "differs" matches the compare's sense.
            let taken = match eq_key(func, c) {
                Some((x, y, ne)) => live.iter().find(|f| f.0 == (x, y)).map(|f| f.1 == ne),
                None => clive.iter().find(|f| f.0 == c).map(|f| f.1),
            };
            let Some(taken) = taken else { continue };
            if !pliron_cfg::bisect("edgeknown") {
                continue;
            }
            let pick = if taken { args[1] } else { args[2] };
            let r = func.dfg.first_result(i);
            func.dfg.clear_results(i);
            func.dfg.change_to_alias(r, pick);
            func.layout.remove_inst(i);
            n += 1;
        }
    }
    n
}

/// `PLIRON_SELKNOWN_PARAM=1`: join parameters the facts of a region decide.
fn selknown_param() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SELKNOWN_PARAM", "1"));
    *ON
}

/// The constant a join parameter `v` has wherever the condition facts
/// `clive` (and the equality facts `live`) hold in `b`: every incoming edge
/// of its block `j` whose guard does not contradict a fact passes the same
/// constant `a`.
/// A guard is the `brif` side that leads to the edge, directly or through
/// up to four single-predecessor blocks. zip's `Option` join of
/// `chunks_exact(32)`: `len = phi(0, 32)` on the iterator's `has_next`,
/// which the loop body's region already knows, so the chunk's bounds checks
/// read `i <u 32`.
///
/// Facts and the edge's guard must be about the same dynamic instance of a
/// condition, and `a` must still be the value it was on the edge: each
/// guard's condition and `a` are defined in blocks that strictly dominate
/// `j`, and `j` dominates `b`. Then between the last entry to `j` and `b`
/// neither is evaluated again (a path from `j` back to their block and on to
/// `b` would give a path from the entry to `b` that skips `j`).
fn param_known(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &cranelift_codegen::dominator_tree::DominatorTree,
    b: Block,
    v: Value,
    live: &[&((Value, Value), bool, Block)],
    clive: &[&(Value, bool, Block)],
) -> Option<Value> {
    let cranelift_codegen::ir::ValueDef::Param(j, pi) = func.dfg.value_def(v) else { return None };
    if Some(j) == func.layout.entry_block() || !domtree.block_dominates(j, b) {
        return None;
    }
    let def_block = |x: Value| -> Option<Block> {
        match func.dfg.value_def(x) {
            cranelift_codegen::ir::ValueDef::Result(i, _) => func.layout.inst_block(i),
            cranelift_codegen::ir::ValueDef::Param(bb, _) => Some(bb),
            _ => None,
        }
    };
    let sdom = |x: Value| def_block(x).is_some_and(|d| d != j && domtree.block_dominates(d, j));
    // Whether the guard `(c, side)` contradicts a fact, `None` if `c` is
    // defined where its instance could differ.
    let dead = |c: Value, side: bool| -> Option<bool> {
        let hit_c = clive.iter().any(|f| f.0 == c && f.1 != side);
        let hit_e = eq_key(func, c).is_some_and(|(x, y, ne)| live.iter().any(|f| f.0 == (x, y) && f.1 != (ne == side)));
        if hit_c || hit_e {
            return Some(sdom(c)).filter(|&o| o).map(|_| true);
        }
        Some(false)
    };
    let mut common: Option<Value> = None;
    let mut preds = 0;
    let mut killed = 0;
    for pred in cfg.pred_iter(j) {
        preds += 1;
        let dests = func.dfg.insts[pred.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        for (di, d) in dests.iter().enumerate() {
            if d.block(&func.dfg.value_lists) != j {
                continue;
            }
            // The guard: this edge's own `brif` side, else the side of the
            // `brif` the single-predecessor chain above `pred` hangs from.
            let mut is_dead = false;
            if let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[pred.inst] {
                if bt.block(&func.dfg.value_lists) != bf.block(&func.dfg.value_lists) {
                    is_dead = dead(func.dfg.resolve_aliases(arg), di == 0) == Some(true);
                }
            } else {
                let mut cur = pred.block;
                for _ in 0..4 {
                    let mut ps = cfg.pred_iter(cur);
                    let (Some(up), None) = (ps.next(), ps.next()) else { break };
                    if let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[up.inst] {
                        let (tb, fb) = (bt.block(&func.dfg.value_lists), bf.block(&func.dfg.value_lists));
                        if tb != fb {
                            is_dead = dead(func.dfg.resolve_aliases(arg), tb == cur) == Some(true);
                        }
                        break;
                    }
                    cur = up.block;
                }
            }
            if is_dead {
                killed += 1;
                continue;
            }
            let BlockArg::Value(a) = d.args(&func.dfg.value_lists).nth(pi as usize)? else { return None };
            let a = func.dfg.resolve_aliases(a);
            match common {
                None => common = Some(a),
                Some(c) if same_val(func, c, a) => {}
                _ => return None,
            }
        }
    }
    let a = common?;
    // Constants only: any other argument would be live across the join
    // next to the parameter its other uses keep.
    if preds < 2 || killed == 0 || a == v || !sdom(a) || iconst(func, a).is_none() {
        return None;
    }
    Some(a)
}

std::thread_local! {
    /// Whether `PLIRON_SELKNOWN_VEC` applies to the target being compiled
    /// (`pipeline::selknown_vec_target` sets it per call: not on x86-64
    /// unless `PLIRON_SELKNOWN_VEC_X64=1`; callers outside the pipeline keep
    /// the knob as is).
    pub static SK_VEC_TGT: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// `PLIRON_SELKNOWN_VEC=1`: `PLIRON_SELKNOWN_COND`'s fold, only for loop
/// exit conditions of loops loopvec could take.
pub(crate) fn selknown_vec() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SELKNOWN_VEC", "1"));
    *ON && SK_VEC_TGT.with(|c| c.get())
}

/// Exit conditions that `selects` may treat as decided facts under
/// `PLIRON_SELKNOWN_VEC`: a loop block ending in an exit test `brif c` with
/// a select on `c` in the block (if-conversion's `Option` join of `zip`/`enumerate`:
/// `p' = select c, p + 1, p`), in a loop whose body is lane-typed: no
/// call, no value wider than 64 bits, no vector. That is the shape loopvec
/// converts, and it cannot see through the selects (their back-edge
/// arguments are not affine). The fold is exact anywhere; the gate is a
/// cost rule: with every exit select folded, `indvars` and `ivrefold` pick
/// other induction variables than the select form leads to, and on a
/// bignum limb loop (`u128` products, num-bigint-dig's `montgomery`) that
/// was 13 instructions a limb instead of 11 (blind-sig +14%).
fn vec_loop_conds(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &cranelift_codegen::dominator_tree::DominatorTree,
    out: &mut rustc_hash::FxHashSet<Value>,
) {
    let (la, bad) = lane_loops(func, cfg, domtree);
    for b in func.layout.blocks() {
        let Some(l) = la.innermost_loop(b) else { continue };
        if bad.contains(&l) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { continue };
        // An exit test: one side leaves the loop (the header's own, or a
        // `take(n)` loop's second test in the body).
        let exits = blocks.iter().any(|bc| !la.is_in_loop(bc.block(&func.dfg.value_lists), l));
        if !exits {
            continue;
        }
        let c = func.dfg.resolve_aliases(arg);
        let has_sel = func.layout.block_insts(b).any(|i| {
            matches!(func.dfg.insts[i], InstructionData::Ternary { opcode: Opcode::Select, args }
                if func.dfg.resolve_aliases(args[0]) == c)
        });
        if has_sel {
            out.insert(c);
        }
    }
}

/// Headers of the loops `vec_loop_conds` took an exit condition of (at
/// least one exit test with a select on it).
pub(crate) fn lane_loop_headers(func: &Function) -> rustc_hash::FxHashSet<Block> {
    let cfg = ControlFlowGraph::with_function(func);
    let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(func, &cfg);
    let (la, bad) = lane_loops(func, &cfg, &dt);
    let mut out = rustc_hash::FxHashSet::default();
    for b in func.layout.blocks() {
        let Some(l) = la.innermost_loop(b) else { continue };
        if bad.contains(&l) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { continue };
        if !blocks.iter().any(|bc| !la.is_in_loop(bc.block(&func.dfg.value_lists), l)) {
            continue;
        }
        let c = func.dfg.resolve_aliases(arg);
        if func.layout.block_insts(b).any(|i| {
            matches!(func.dfg.insts[i], InstructionData::Ternary { opcode: Opcode::Select, args }
                if func.dfg.resolve_aliases(args[0]) == c)
        }) {
            out.insert(la.loop_header(l));
        }
    }
    out
}

/// Headers of every innermost lane-typed loop (no call, no vector, no
/// value wider than 64 bits), with or without an exit select: what
/// `PLIRON_VEC_NNTHREAD`'s sweep ahead of loopvec takes.
/// Second set: every block of those loops.
pub(crate) fn lane_typed_headers(
    func: &Function,
) -> (rustc_hash::FxHashSet<Block>, rustc_hash::FxHashSet<Block>) {
    let cfg = ControlFlowGraph::with_function(func);
    let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(func, &cfg);
    let (la, bad) = lane_loops(func, &cfg, &dt);
    let parents: rustc_hash::FxHashSet<_> = la.loops().filter_map(|l| la.loop_parent(l)).collect();
    let ok = |l| !bad.contains(&l) && !parents.contains(&l);
    let hdrs = la.loops().filter(|&l| ok(l)).map(|l| la.loop_header(l)).collect();
    let blocks = func
        .layout
        .blocks()
        .filter(|&b| la.innermost_loop(b).is_some_and(ok))
        .collect();
    (hdrs, blocks)
}

/// Loop analysis and its loops that are not lane-typed.
fn lane_loops(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &cranelift_codegen::dominator_tree::DominatorTree,
) -> (
    cranelift_codegen::loop_analysis::LoopAnalysis,
    rustc_hash::FxHashSet<cranelift_codegen::loop_analysis::Loop>,
) {
    use cranelift_codegen::loop_analysis::LoopAnalysis;
    let mut la = LoopAnalysis::new();
    la.compute(func, cfg, domtree);
    let mut bad: rustc_hash::FxHashSet<cranelift_codegen::loop_analysis::Loop> = rustc_hash::FxHashSet::default();
    for b in func.layout.blocks() {
        let Some(l) = la.innermost_loop(b) else { continue };
        let mut nok = false;
        for i in func.layout.block_insts(b) {
            let d = &func.dfg.insts[i];
            if d.opcode().is_call() {
                nok = true;
                break;
            }
            for &r in func.dfg.inst_results(i) {
                let t = func.dfg.value_type(r);
                if t.is_vector() || t.bits() > 64 {
                    nok = true;
                }
            }
            if nok {
                break;
            }
        }
        if nok {
            // A loop contains its inner loops' blocks.
            let mut cur = Some(l);
            while let Some(c) = cur {
                if !bad.insert(c) {
                    break;
                }
                cur = la.loop_parent(c);
            }
        }
    }
    (la, bad)
}

/// `a cc b` on `bits`-wide constants.
fn eval_cc(cc: IntCC, a: i64, b: i64, bits: u32) -> bool {
    let (ua, ub) = if bits >= 64 {
        (a as u64, b as u64)
    } else {
        let m = (1u64 << bits) - 1;
        ((a as u64) & m, (b as u64) & m)
    };
    let sx = |u: u64| if bits >= 64 { u as i64 } else { ((u << (64 - bits)) as i64) >> (64 - bits) };
    let (sa, sb) = (sx(ua), sx(ub));
    match cc {
        IntCC::Equal => ua == ub,
        IntCC::NotEqual => ua != ub,
        IntCC::UnsignedLessThan => ua < ub,
        IntCC::UnsignedLessThanOrEqual => ua <= ub,
        IntCC::UnsignedGreaterThan => ua > ub,
        IntCC::UnsignedGreaterThanOrEqual => ua >= ub,
        IntCC::SignedLessThan => sa < sb,
        IntCC::SignedLessThanOrEqual => sa <= sb,
        IntCC::SignedGreaterThan => sa > sb,
        IntCC::SignedGreaterThanOrEqual => sa >= sb,
    }
}

/// `(p, cc, k)` when `v = icmp cc p, k` (or `k, p`, swapped) with `p` a
/// block parameter and `k` a constant.
fn param_cmp(
    func: &Function,
    home: &rustc_hash::FxHashMap<Value, (Block, usize)>,
    v: Value,
) -> Option<(Value, IntCC, i64)> {
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[func.dfg.value_def(v).inst()?] else {
        return None;
    };
    let (x, y) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
    if home.contains_key(&x) && let Some(k) = iconst(func, y) {
        return Some((x, cond, k));
    }
    if home.contains_key(&y) && let Some(k) = iconst(func, x) {
        return Some((y, cond.swap_args(), k));
    }
    None
}

/// Whether `a cc k` holds when control leaves `term` over its `then` (or
/// else) edge: `a` a constant, or `term` a branch on that same compare.
fn edge_cmp(func: &Function, term: Inst, then: bool, a: Value, cc: IntCC, k: i64) -> Option<bool> {
    let a = func.dfg.resolve_aliases(a);
    if let Some(ka) = iconst(func, a) {
        return Some(eval_cc(cc, ka, k, func.dfg.value_type(a).bits()));
    }
    let InstructionData::Brif { arg, .. } = func.dfg.insts[term] else { return None };
    let c = func.dfg.resolve_aliases(arg);
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[func.dfg.value_def(c).inst()?] else {
        return None;
    };
    let (x, y) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
    let (cond, other) = if x == a {
        (cond, y)
    } else if y == a {
        (cond.swap_args(), x)
    } else {
        return None;
    };
    if iconst(func, other) != Some(k) {
        return None;
    }
    if cond == cc {
        Some(then)
    } else if cond == cc.complement() {
        Some(!then)
    } else {
        None
    }
}

/// A `brif` on `p cc K` whose block parameter `p` every incoming edge
/// already decided becomes a `jump` (`PLIRON_SELKNOWN_IMPL=1`): a rotated
/// `for i in 0..32` enters with `0` and comes back over the latch's own
/// `i + 1 <u 32`, so the bounds checks `i <u 32` the chunk's length became
/// once `param_arms` folded it are dead. `run` decides zero tests only.
pub fn param_cmps(func: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let entry = func.layout.entry_block();
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut home: rustc_hash::FxHashMap<Value, (Block, usize)> = rustc_hash::FxHashMap::default();
    for &b in &blocks {
        if Some(b) == entry {
            continue;
        }
        for (i, &p) in func.dfg.block_params(b).iter().enumerate() {
            home.insert(p, (b, i));
        }
    }
    let mut memo: rustc_hash::FxHashMap<(Value, IntCC, i64), Option<bool>> = rustc_hash::FxHashMap::default();
    let mut n = 0;
    for b in blocks {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[t] else { continue };
        let c = func.dfg.resolve_aliases(arg);
        let Some((p, cc, k)) = param_cmp(func, &home, c) else { continue };
        let (hb, pi) = home[&p];
        let known = *memo.entry((p, cc, k)).or_insert_with(|| {
            let mut known: Option<bool> = None;
            for pred in cfg.pred_iter(hb) {
                let dests =
                    func.dfg.insts[pred.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let hits: Vec<usize> =
                    (0..dests.len()).filter(|&i| dests[i].block(&func.dfg.value_lists) == hb).collect();
                let [i] = hits[..] else { return None };
                let Some(BlockArg::Value(a)) = dests[i].args(&func.dfg.value_lists).nth(pi) else {
                    return None;
                };
                let mut fact = edge_cmp(func, pred.inst, i == 0, a, cc, k);
                if fact.is_none()
                    && matches!(func.dfg.insts[pred.inst], InstructionData::Jump { .. })
                    && Some(pred.block) != entry
                {
                    let mut ps = cfg.pred_iter(pred.block);
                    if let (Some(pp), None) = (ps.next(), ps.next()) {
                        let d2 = func.dfg.insts[pp.inst]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                        let h2: Vec<usize> =
                            (0..d2.len()).filter(|&i| d2[i].block(&func.dfg.value_lists) == pred.block).collect();
                        if let [j] = h2[..] {
                            fact = edge_cmp(func, pp.inst, j == 0, a, cc, k);
                        }
                    }
                }
                match (fact, known) {
                    (Some(f), None) => known = Some(f),
                    (Some(f), Some(g)) if f == g => {}
                    _ => return None,
                }
            }
            known
        });
        let Some(holds) = known else { continue };
        if !pliron_cfg::bisect("edgeknown") {
            continue;
        }
        let keep = if holds { bt } else { bf };
        let (kb, kargs): (Block, Vec<BlockArg>) =
            (keep.block(&func.dfg.value_lists), keep.args(&func.dfg.value_lists).collect());
        func.layout.remove_inst(t);
        FuncCursor::new(func).at_bottom(b).ins().jump(kb, &kargs);
        n += 1;
    }
    n
}

/// Resolve `v` to an unsigned `u64` constant through at most `depth`
/// `iadd`s and single-predecessor block params (handles `v115 = iadd v229, 1`
/// where `v229` is passed `0` by the unique predecessor).
fn const_u64(func: &Function, cfg: &ControlFlowGraph, v: Value, depth: u8) -> Option<u64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        ValueDef::Result(i, 0) => match func.dfg.insts[i] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => {
                let bits = func.dfg.value_type(v).bits();
                let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                Some((imm.bits() as u64) & mask)
            }
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } if depth > 0 => {
                let x = const_u64(func, cfg, a, depth - 1)?;
                let y = const_u64(func, cfg, b, depth - 1)?;
                let bits = func.dfg.value_type(v).bits();
                let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                Some((x.wrapping_add(y)) & mask)
            }
            _ => None,
        },
        ValueDef::Param(pb, idx) if depth > 0 => {
            let mut ps = cfg.pred_iter(pb);
            let (Some(p), None) = (ps.next(), ps.next()) else {
                return None;
            };
            let dests = func.dfg.insts[p.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            let mut hits = dests
                .iter()
                .filter(|d| d.block(&func.dfg.value_lists) == pb);
            let (Some(bc), None) = (hits.next(), hits.next()) else {
                return None;
            };
            let BlockArg::Value(arg) = bc.args(&func.dfg.value_lists).nth(idx)? else {
                return None;
            };
            const_u64(func, cfg, arg, depth - 1)
        }
        _ => None,
    }
}

/// `PLIRON_CMPPARAM_RECONST=1` (opt-in): dual of `unreach::phicmp`.
/// Reconstructs `icmp cc, lhs, p_m (+ off)` directly before each `brif` use
/// when a block's `i8` param `p_k` receives `icmp cc, lhs, rhs_e` on every
/// incoming edge (same `cc` and `lhs` strictly dominating `b`), and
/// `rhs_e == arg_m + off` (non-wrapping `u64` offset) for another surviving
/// param `p_m` of `b`.
pub fn reconst_cmp_params(func: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let entry = func.layout.entry_block();
    let blocks: Vec<Block> = func.layout.blocks().collect();

    let mut is_i8_param: rustc_hash::FxHashSet<Value> = rustc_hash::FxHashSet::default();
    for &b in &blocks {
        if Some(b) == entry {
            continue;
        }
        for &p in func.dfg.block_params(b) {
            if func.dfg.value_type(p) == cranelift_codegen::ir::types::I8 {
                is_i8_param.insert(p);
            }
        }
    }
    if is_i8_param.is_empty() {
        return 0;
    }
    let mut param_uses: rustc_hash::FxHashMap<Value, Vec<(Block, Inst)>> =
        rustc_hash::FxHashMap::default();
    for &b in &blocks {
        for inst in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(inst) {
                let rv = func.dfg.resolve_aliases(v);
                if is_i8_param.contains(&rv) {
                    param_uses.entry(rv).or_default().push((b, inst));
                }
            }
        }
    }

    let mut changed = 0;
    for b in blocks {
        if Some(b) == entry {
            continue;
        }
        let nparams = func.dfg.num_block_params(b);
        if nparams < 2 {
            continue;
        }
        let preds: Vec<(Inst, usize)> = {
            let mut v = Vec::new();
            let mut ok = true;
            for pred in cfg.pred_iter(b) {
                if !matches!(
                    func.dfg.insts[pred.inst].opcode(),
                    Opcode::Jump | Opcode::Brif
                ) {
                    ok = false;
                    break;
                }
                let dests = func.dfg.insts[pred.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let hits: Vec<usize> = (0..dests.len())
                    .filter(|&i| dests[i].block(&func.dfg.value_lists) == b)
                    .collect();
                let [slot] = hits[..] else {
                    ok = false;
                    break;
                };
                v.push((pred.inst, slot));
            }
            if !ok || v.len() < 2 {
                continue;
            }
            v
        };

        let mut drop_idxs: Vec<usize> = Vec::new();
        let mut pinned_idxs: rustc_hash::FxHashSet<usize> = rustc_hash::FxHashSet::default();
        for k in 0..nparams {
            if pinned_idxs.contains(&k) {
                continue;
            }
            let pk = func.dfg.block_params(b)[k];
            if func.dfg.value_type(pk) != cranelift_codegen::ir::types::I8 {
                continue;
            }
            let Some(uses) = param_uses.get(&pk) else {
                continue;
            };
            if uses.is_empty() {
                continue;
            }
            if !uses.iter().all(|&(ub, uinst)| {
                (ub == b || dt.block_dominates(b, ub))
                    && matches!(
                        func.dfg.insts[uinst],
                        InstructionData::Brif { arg, .. } if func.dfg.resolve_aliases(arg) == pk
                    )
            }) {
                continue;
            }
            let mut common: Option<(IntCC, Value)> = None;
            let mut rhss: Vec<Value> = Vec::with_capacity(preds.len());
            let mut ok = true;
            for &(pi, slot) in &preds {
                let dests = func.dfg.insts[pi]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let Some(BlockArg::Value(ak)) = dests[slot].args(&func.dfg.value_lists).nth(k)
                else {
                    ok = false;
                    break;
                };
                let ak = func.dfg.resolve_aliases(ak);
                let Some(ci) = func.dfg.value_def(ak).inst() else {
                    ok = false;
                    break;
                };
                let InstructionData::IntCompare { cond, args: [a0, a1], .. } = func.dfg.insts[ci]
                else {
                    ok = false;
                    break;
                };
                let (a0, a1) = (func.dfg.resolve_aliases(a0), func.dfg.resolve_aliases(a1));
                match common {
                    None => {
                        let lhs_ty = func.dfg.value_type(a0);
                        if !lhs_ty.is_int() || lhs_ty.bits() > 64 {
                            ok = false;
                            break;
                        }
                        let lhs_dom = match func.dfg.value_def(a0) {
                            ValueDef::Result(di, _) => func
                                .layout
                                .inst_block(di)
                                .is_some_and(|db| db != b && dt.block_dominates(db, b)),
                            ValueDef::Param(db, _) => db != b && dt.block_dominates(db, b),
                            _ => false,
                        };
                        if !lhs_dom {
                            ok = false;
                            break;
                        }
                        common = Some((cond, a0));
                        rhss.push(a1);
                    }
                    Some((cc, lhs)) if cond == cc && a0 == lhs => rhss.push(a1),
                    Some((cc, lhs)) if cond == cc.swap_args() && a1 == lhs => rhss.push(a0),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            let (true, Some((cc, lhs))) = (ok, common) else {
                continue;
            };
            let lhs_ty = func.dfg.value_type(lhs);
            let mut matched: Option<(usize, Value, u64)> = None;
            for m in 0..nparams {
                if m == k || drop_idxs.contains(&m) {
                    continue;
                }
                let pm = func.dfg.block_params(b)[m];
                if func.dfg.value_type(pm) != lhs_ty {
                    continue;
                }
                let exact_eq = preds.iter().zip(&rhss).all(|(&(pi, slot), &rhs)| {
                    let dests = func.dfg.insts[pi]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    matches!(
                        dests[slot].args(&func.dfg.value_lists).nth(m),
                        Some(BlockArg::Value(am)) if func.dfg.resolve_aliases(am) == rhs
                    )
                });
                if exact_eq {
                    matched = Some((m, pm, 0));
                    break;
                }
                let mut off: Option<u64> = None;
                let mut ok_m = true;
                for (&(pi, slot), &rhs) in preds.iter().zip(&rhss) {
                    let dests = func.dfg.insts[pi]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    let Some(BlockArg::Value(am)) = dests[slot].args(&func.dfg.value_lists).nth(m)
                    else {
                        ok_m = false;
                        break;
                    };
                    let (Some(rc), Some(mc)) = (
                        const_u64(func, &cfg, rhs, 2),
                        const_u64(func, &cfg, am, 2),
                    ) else {
                        ok_m = false;
                        break;
                    };
                    let Some(d) = rc.checked_sub(mc) else {
                        ok_m = false;
                        break;
                    };
                    match off {
                        None => off = Some(d),
                        Some(o) if o == d => {}
                        _ => {
                            ok_m = false;
                            break;
                        }
                    }
                }
                if ok_m && let Some(d) = off {
                    matched = Some((m, pm, d));
                    break;
                }
            }
            let Some((m, pm, off)) = matched else {
                continue;
            };
            pinned_idxs.insert(m);
            for &(_, uinst) in uses {
                let mut cur = FuncCursor::new(func).at_inst(uinst);
                let rhs_v = if off == 0 {
                    pm
                } else {
                    let kv = cur.ins().iconst(lhs_ty, off as i64);
                    cur.ins().iadd(pm, kv)
                };
                let nc = cur.ins().icmp(cc, lhs, rhs_v);
                if let InstructionData::Brif { arg, .. } = &mut func.dfg.insts[uinst] {
                    *arg = nc;
                }
            }
            drop_idxs.push(k);
            changed += 1;
        }
        drop_idxs.sort_unstable_by(|a, b| b.cmp(a));
        for k in drop_idxs {
            let pk = func.dfg.block_params(b)[k];
            for &(pi, slot) in &preds {
                let dfg = &mut func.dfg;
                let (target, new_args) = {
                    let dests = dfg.insts[pi]
                        .branch_destination(&dfg.jump_tables, &dfg.exception_tables);
                    let target = dests[slot].block(&dfg.value_lists);
                    let new_args: Vec<BlockArg> = dests[slot]
                        .args(&dfg.value_lists)
                        .enumerate()
                        .filter_map(|(i, a)| (i != k).then_some(a))
                        .collect();
                    (target, new_args)
                };
                let new_bc = cranelift_codegen::ir::BlockCall::new(
                    target,
                    new_args,
                    &mut dfg.value_lists,
                );
                let dests = dfg.insts[pi]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
                dests[slot] = new_bc;
            }
            func.dfg.remove_block_param(pk);
        }
    }
    changed
}

/// Same value, or two constants with one value.
fn same_val(func: &Function, a: Value, b: Value) -> bool {
    a == b || matches!((iconst(func, a), iconst(func, b)), (Some(x), Some(y)) if x == y)
}

/// `x != k` holds in `root`'s region. When `x = select c, a, k` the
/// select did not take its `k` arm: `c` holds there, and so does `a != k`
/// (`PLIRON_SELKNOWN_IMPL=1`). zip's `Option` joins, if-converted, test
/// `select(has_next, item, 0) == 0`, nested once per `zip`.
fn sel_implied(
    func: &Function,
    cfg: &ControlFlowGraph,
    x: Value,
    k: Value,
    root: Block,
    out: &mut Vec<(Value, bool, Block)>,
    depth: u32,
) {
    if depth == 0 {
        return;
    }
    // Through the single-edge joins the if-converted `next` jumps to.
    let x = crate::loopidiom::fwd_param(func, cfg, x);
    let Some(i) = func.dfg.value_def(x).inst() else { return };
    let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[i] else { return };
    let c = func.dfg.resolve_aliases(args[0]);
    let (a, b) = (func.dfg.resolve_aliases(args[1]), func.dfg.resolve_aliases(args[2]));
    if same_val(func, b, k) && !same_val(func, a, k) {
        out.push((c, true, root));
        sel_implied(func, cfg, a, k, root, out, depth - 1);
    } else if same_val(func, a, k) && !same_val(func, b, k) {
        out.push((c, false, root));
        sel_implied(func, cfg, b, k, root, out, depth - 1);
    }
}

/// `select c, p, x` in block `B` with `p` a parameter of `B`: the arm is
/// read only when `c` holds, so only the edges into `B` on which `c` may
/// hold matter. When they all pass the same value `v` (dominating `B`),
/// the arm becomes `v` (`PLIRON_SELKNOWN_IMPL=1`). The `Option` join an
/// if-converted iterator `next` leaves: `B(p) <- (32 | 0)`, `c` the test
/// that chose the edge.
fn param_arms(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &cranelift_codegen::dominator_tree::DominatorTree,
    blocks: &[Block],
    cfacts: &[(Value, bool, Block)],
) -> usize {
    let conds: rustc_hash::FxHashSet<Value> = cfacts.iter().map(|f| f.0).collect();
    let mut n = 0;
    for &b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for i in insts {
            let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[i] else { continue };
            let c = func.dfg.resolve_aliases(args[0]);
            if !conds.contains(&c) {
                continue;
            }
            // `c` must be computed above `b`: then its value on an edge into
            // `b` is its value at the select.
            let cdef = match func.dfg.value_def(c) {
                cranelift_codegen::ir::ValueDef::Result(ci, _) => func.layout.inst_block(ci),
                cranelift_codegen::ir::ValueDef::Param(pb, _) => Some(pb),
                _ => None,
            };
            let Some(cdef) = cdef else { continue };
            if cdef == b || !domtree.block_dominates(cdef, b) {
                continue;
            }
            for (ai, want) in [(1usize, true), (2usize, false)] {
                let p = func.dfg.resolve_aliases(args[ai]);
                let Some(pi) = func.dfg.block_params(b).iter().position(|&q| q == p) else { continue };
                let mut common: Option<Value> = None;
                let mut ok = true;
                for pred in cfg.pred_iter(b) {
                    let term = &func.dfg.insts[pred.inst];
                    // Is `c` decided on this edge?
                    let mut known: Option<bool> = None;
                    if let InstructionData::Brif { arg, blocks: [bt, bf], .. } = *term
                        && func.dfg.resolve_aliases(arg) == c
                    {
                        let (tb, fb) = (bt.block(&func.dfg.value_lists), bf.block(&func.dfg.value_lists));
                        if tb != fb {
                            known = Some(tb == b);
                        }
                    }
                    // A jump out of a block whose only way in is one side of
                    // a branch on `c` (the if-converted arm's landing block).
                    if known.is_none() && matches!(*term, InstructionData::Jump { .. }) {
                        let mut ps = cfg.pred_iter(pred.block);
                        if let (Some(pp), None) = (ps.next(), ps.next())
                            && let InstructionData::Brif { arg, blocks: [bt, bf], .. } = func.dfg.insts[pp.inst]
                            && func.dfg.resolve_aliases(arg) == c
                        {
                            let (tb, fb) = (bt.block(&func.dfg.value_lists), bf.block(&func.dfg.value_lists));
                            if tb != fb {
                                known = Some(tb == pred.block);
                            }
                        }
                    }
                    if known.is_none() {
                        known = cfacts
                            .iter()
                            .find(|f| f.0 == c && domtree.block_dominates(f.2, pred.block))
                            .map(|f| f.1);
                    }
                    if known == Some(!want) {
                        continue;
                    }
                    let dests = term.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    for d in dests.iter().filter(|d| d.block(&func.dfg.value_lists) == b) {
                        match d.args(&func.dfg.value_lists).nth(pi) {
                            Some(BlockArg::Value(v)) => {
                                let v = func.dfg.resolve_aliases(v);
                                match common {
                                    None => common = Some(v),
                                    Some(cv) if same_val(func, cv, v) => {}
                                    _ => ok = false,
                                }
                            }
                            _ => ok = false,
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                let Some(v) = common.filter(|_| ok) else { continue };
                if v == p {
                    continue;
                }
                let vdef = match func.dfg.value_def(v) {
                    cranelift_codegen::ir::ValueDef::Result(vi, _) => func.layout.inst_block(vi),
                    cranelift_codegen::ir::ValueDef::Param(pb, _) => Some(pb),
                    _ => None,
                };
                let Some(vdef) = vdef else { continue };
                if vdef == b || !domtree.block_dominates(vdef, b) || !pliron_cfg::bisect("edgeknown") {
                    continue;
                }
                if let InstructionData::Ternary { args, .. } = &mut func.dfg.insts[i] {
                    args[ai] = v;
                }
                n += 1;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::{
        AbiParam, Function, InstBuilder, Signature, UserFuncName, types,
    };
    use cranelift_codegen::isa::CallConv;

    /// `assume(i < 54)` as a branch, then the slice check on a fresh
    /// `icmp ult` of the same operands: the second branch is decided.
    #[test]
    fn retests_folds_repeated_ult() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let mid = func.dfg.make_block();
        let ok = func.dfg.make_block();
        let bad = func.dfg.make_block();
        let dead = func.dfg.make_block();
        for b in [entry, mid, ok, bad, dead] {
            func.layout.append_block(b);
        }
        let i = func.dfg.append_block_param(entry, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k = cur.ins().iconst(types::I32, 54);
        let c1 = cur.ins().icmp(IntCC::UnsignedLessThan, i, k);
        cur.ins().brif(c1, mid, &[], dead, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(mid);
        let c2 = cur.ins().icmp(IntCC::UnsignedLessThan, i, k);
        cur.ins().brif(c2, ok, &[], bad, &[]);

        for b in [ok, bad, dead] {
            FuncCursor::new(&mut func).at_bottom(b).ins().return_(&[]);
        }

        assert_eq!(retests(&mut func), 1);
        let term = func.layout.last_inst(mid).unwrap();
        assert_eq!(func.dfg.insts[term].opcode(), Opcode::Jump);
    }

    #[test]
    fn trichotomy_folds_ord_cmp_cascade_and_pairs() {
        let build = |pcc: IntCC, mcc: IntCC, tcc: IntCC, swap_m: bool, same_target: bool| {
            let mut sig = Signature::new(CallConv::Fast);
            sig.params.push(AbiParam::new(types::I32));
            sig.params.push(AbiParam::new(types::I32));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let b1 = func.dfg.make_block();
            let b2 = func.dfg.make_block();
            let eqg = func.dfg.make_block();
            let lt = func.dfg.make_block();
            let bad = func.dfg.make_block();
            for b in [b0, b1, b2, eqg, lt, bad] {
                func.layout.append_block(b);
            }
            let x = func.dfg.append_block_param(b0, types::I32);
            let y = func.dfg.append_block_param(b0, types::I32);
            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let c0 = cur.ins().icmp(pcc, x, y);
            cur.ins().brif(c0, eqg, &[], b1, &[]);
            let mut cur = FuncCursor::new(&mut func).at_bottom(b1);
            let c1 = if swap_m {
                cur.ins().icmp(mcc, y, x)
            } else {
                cur.ins().icmp(mcc, x, y)
            };
            cur.ins().brif(c1, lt, &[], b2, &[]);
            let mut cur = FuncCursor::new(&mut func).at_bottom(b2);
            let c2 = cur.ins().icmp(tcc, x, y);
            cur.ins().brif(c2, if same_target { eqg } else { lt }, &[], bad, &[]);
            for b in [eqg, lt, bad] {
                FuncCursor::new(&mut func).at_bottom(b).ins().return_(&[]);
            }
            (func, b0, b1, b2, eqg, lt)
        };

        // Direct test of trichotomy mask logic (env-free).
        let (x, y) = (Value::from_u32(1), Value::from_u32(2));
        let _ = (x, y);
        assert_eq!(rel_mask(IntCC::Equal), (None, 0b010));
        assert_eq!(rel_mask(IntCC::NotEqual), (None, 0b101));
        assert_eq!(swap_mask(0b001), 0b100);
        assert_eq!(swap_mask(0b110), 0b011);

        // Unsigned `eq -> ult -> ugt` with eq/gt sharing `eqg` collapses to one `ult` via `retests_inner`!
        let (mut func, b0, _b1, _b2, eqg, lt) =
            build(IntCC::Equal, IntCC::UnsignedLessThan, IntCC::UnsignedGreaterThan, false, true);
        assert_eq!(retests_inner(&mut func, true), 2);
        let term = func.layout.last_inst(b0).unwrap();
        let InstructionData::Brif { blocks: [t0, f0], .. } = func.dfg.insts[term] else {
            panic!();
        };
        assert_eq!(t0.block(&func.dfg.value_lists), lt);
        assert_eq!(f0.block(&func.dfg.value_lists), eqg);
        cranelift_codegen::verify_function(&func, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();

        // Negative: mixed signedness (`eq -> slt -> ugt`) must NOT fold `ugt`!
        let (mut func, _b0, _b1, b2, _eqg, _lt) =
            build(IntCC::Equal, IntCC::SignedLessThan, IntCC::UnsignedGreaterThan, false, true);
        assert_eq!(retests_inner(&mut func, true), 0);
        assert!(matches!(func.dfg.insts[func.layout.last_inst(b2).unwrap()], InstructionData::Brif { .. }));

        // Negative: different targets (`eq` -> eqg, `gt` -> lt) must NOT merge.
        let (mut func, _b0, _b1, b2, _eqg, lt) =
            build(IntCC::Equal, IntCC::UnsignedLessThan, IntCC::UnsignedGreaterThan, false, false);
        assert_eq!(retests_inner(&mut func, true), 1);
        assert!(matches!(func.dfg.insts[func.layout.last_inst(b2).unwrap()], InstructionData::Jump { .. }));
        let _ = lt;

        // Signed swapped: `eq(x,y) -> sgt(y,x) [== slt(x,y)] -> sgt(x,y)` merges too!
        let (mut func, b0, _b1, _b2, eqg, lt) =
            build(IntCC::Equal, IntCC::SignedGreaterThan, IntCC::SignedGreaterThan, true, true);
        assert_eq!(retests_inner(&mut func, true), 2);
        let term = func.layout.last_inst(b0).unwrap();
        let InstructionData::Brif { blocks: [t0, f0], .. } = func.dfg.insts[term] else {
            panic!();
        };
        assert_eq!(t0.block(&func.dfg.value_lists), lt);
        assert_eq!(f0.block(&func.dfg.value_lists), eqg);
        cranelift_codegen::verify_function(&func, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();

        // Aliased block args on `eq` vs `gt` trampoline arms (the real
        // `BinaryHeap::sift_down` shape: `v4394 -> v873`, `v4398 -> v873`).
        {
            let mut sig = Signature::new(CallConv::SystemV);
            for _ in 0..4 {
                sig.params.push(cranelift_codegen::ir::AbiParam::new(types::I32));
            }
            let mut func = Function::with_name_signature(
                UserFuncName::testcase("trichotomy_alias_args"),
                sig,
            );
            let b0 = func.dfg.make_block();
            let b1 = func.dfg.make_block();
            let b2 = func.dfg.make_block();
            let t1 = func.dfg.make_block();
            let merge = func.dfg.make_block();
            let cold = func.dfg.make_block();
            for b in [b0, b1, b2, t1, merge, cold] {
                func.layout.append_block(b);
            }
            let x = func.dfg.append_block_param(b0, types::I32);
            let y = func.dfg.append_block_param(b0, types::I32);
            let a_lt = func.dfg.append_block_param(b0, types::I32);
            let a_ge = func.dfg.append_block_param(b0, types::I32);
            let _mp = func.dfg.append_block_param(merge, types::I32);
            let dummy1 = FuncCursor::new(&mut func).at_bottom(b0).ins().iconst(types::I32, 0);
            let dummy2 = FuncCursor::new(&mut func).at_bottom(b0).ins().iconst(types::I32, 1);
            let d1i = func.dfg.value_def(dummy1).unwrap_inst();
            let d2i = func.dfg.value_def(dummy2).unwrap_inst();
            func.layout.remove_inst(d1i);
            func.layout.remove_inst(d2i);
            func.dfg.clear_results(d1i);
            func.dfg.clear_results(d2i);
            func.dfg.change_to_alias(dummy1, a_ge);
            func.dfg.change_to_alias(dummy2, a_ge);
            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let c0 = cur.ins().icmp(IntCC::Equal, x, y);
            cur.ins().brif(c0, merge, &[BlockArg::Value(dummy1)], b1, &[]);
            let mut cur = FuncCursor::new(&mut func).at_bottom(b1);
            let c1 = cur.ins().icmp(IntCC::UnsignedLessThan, x, y);
            cur.ins().brif(c1, merge, &[BlockArg::Value(a_lt)], b2, &[]);
            let mut cur = FuncCursor::new(&mut func).at_bottom(b2);
            let c2 = cur.ins().icmp(IntCC::UnsignedGreaterThan, x, y);
            cur.ins().brif(c2, t1, &[], cold, &[]);
            FuncCursor::new(&mut func).at_bottom(t1).ins().jump(merge, &[BlockArg::Value(dummy2)]);
            FuncCursor::new(&mut func).at_bottom(cold).ins().jump(merge, &[BlockArg::Value(a_lt)]);
            FuncCursor::new(&mut func).at_bottom(merge).ins().return_(&[]);
            assert_eq!(retests_inner(&mut func, true), 2);
            let term = func.layout.last_inst(b0).unwrap();
            let InstructionData::Jump { destination, .. } = func.dfg.insts[term] else {
                panic!("expected branchless select+jump, got {:?}", func.dfg.insts[term]);
            };
            assert_eq!(destination.block(&func.dfg.value_lists), merge);
            let args: Vec<_> = destination.args(&func.dfg.value_lists).collect();
            assert_eq!(args.len(), 1);
            let BlockArg::Value(sel) = args[0] else { panic!() };
            let si = func.dfg.value_def(sel).unwrap_inst();
            assert!(matches!(func.dfg.insts[si], InstructionData::Ternary { opcode: Opcode::Select, .. }));
            cranelift_codegen::verify_function(
                &func,
                &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
            )
            .unwrap();
        }
    }
}
