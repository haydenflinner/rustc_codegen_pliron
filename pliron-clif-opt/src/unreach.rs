//! Drop edges into unreachable code on Cranelift IR (LLVM SimplifyCFG's
//! `unreachable` handling). A block that only computes pure values and then
//! hits the `unreachable` trap (or jumps to such a block) can never be
//! entered in a well-defined execution, so a `brif` with one such target
//! becomes a `jump` to the other, and `br_table` entries are redirected.
//! This removes the range/null checks guarding `unreachable_unchecked`,
//! `unwrap_unchecked` and `match` `otherwise: unreachable` arms.
//!
//! On wasm, before that edge is dropped, a dominated `brif` on the same
//! relational compare is folded too. `assume(i < n)` lowers as a branch
//! to this trap; the slice check on `i < n` is the dominated copy.
//! Native does not fold: that use of the fact was not timed on native
//! (`modes` says which half a target gets).

use cranelift_codegen::ir::{
    Block, Function, InstructionData, Opcode, TrapCode, Value, ValueDef, condcodes::IntCC,
};
use rustc_hash::FxHashSet;

/// The trap code `lower` uses for LLVM `unreachable`.
pub const UNREACHABLE: u8 = 2;

fn quiet(func: &Function, i: cranelift_codegen::ir::Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    !op.is_call()
        && !op.can_store()
        && !op.can_trap()
        && !op.other_side_effects()
        && !op.is_terminator()
        && !op.is_branch()
}

fn dead_blocks(func: &Function) -> FxHashSet<Block> {
    let mut dead: FxHashSet<Block> = FxHashSet::default();
    loop {
        let mut changed = false;
        for b in func.layout.blocks() {
            if dead.contains(&b) {
                continue;
            }
            let Some(t) = func.layout.last_inst(b) else {
                continue;
            };
            let term_dead = match func.dfg.insts[t] {
                InstructionData::Trap {
                    opcode: Opcode::Trap,
                    code,
                } => code == TrapCode::unwrap_user(UNREACHABLE),
                InstructionData::Jump { destination, .. } => {
                    dead.contains(&destination.block(&func.dfg.value_lists))
                }
                _ => false,
            };
            if term_dead && func.layout.block_insts(b).all(|i| i == t || quiet(func, i)) {
                dead.insert(b);
                changed = true;
            }
        }
        if !changed {
            return dead;
        }
    }
}

/// Some `brif` enters a block that is just the `unreachable` trap: an
/// `assume` (or an `unreachable_unchecked` arm) whose condition is a
/// fact on the other edge. One look at each block's terminator.
pub fn has_assume_edge(func: &Function) -> bool {
    let is_trap = |b: Block| {
        func.layout.first_inst(b).is_some_and(|i| {
            matches!(
                func.dfg.insts[i],
                InstructionData::Trap { opcode: Opcode::Trap, code }
                    if code == TrapCode::unwrap_user(UNREACHABLE)
            )
        })
    };
    func.layout.blocks().any(|b| {
        func.layout.last_inst(b).is_some_and(|t| match func.dfg.insts[t] {
            InstructionData::Brif { blocks, .. } => blocks
                .iter()
                .any(|bc| is_trap(bc.block(&func.dfg.value_lists))),
            _ => false,
        })
    })
}

/// `PLIRON_SWITCH_KEEPDEAD=1`: `br_table`s keep an `unreachable` default
/// (only their entries are redirected), so a table that reaches Cranelift
/// drops its bounds clamp; brchain treats such a default as a don't-care.
pub static KEEP_DEFAULT: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_SWITCH_KEEPDEAD", "1"));

/// `PLIRON_UNREACH_PHICMP=1` (opt-in): before `unreach` drops assume edges,
/// fold uniform-constant block params (clearing dead arms behind them) and
/// replace an unsigned `icmp cc, p, K` over a block param `p` with a new `i8`
/// block param when every incoming edge proves the compare constant via its
/// dominating `brif` / wrapping-sub `assume` range check.
fn phicmp_on() -> bool {
    pliron_cfg::env_is("PLIRON_UNREACH_PHICMP", "1")
}

/// Unsigned range `[lo, hi]` for `v` along edge `(pred_block, pred_inst, slot)`
/// walking up a short chain of single-predecessor blocks. Only handles
/// unsigned/eq/ne compares and non-wrapping `(w - lo) <=u span` range checks.
fn edge_urange(
    func: &Function,
    preds: &cranelift_codegen::entity::SecondaryMap<
        Block,
        Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
    >,
    table_target: &FxHashSet<Block>,
    start_inst: cranelift_codegen::ir::Inst,
    start_slot: u8,
    raw_val: Value,
) -> Option<(u64, u64)> {
    let mut val = func.dfg.resolve_aliases(raw_val);
    let mut bits = vbits(func, val)?;
    let mut umask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };

    // Constant value directly.
    if let Opnd::K(k) = opnd(func, val) {
        let ku = mask(k as u64, bits);
        return Some((ku, ku));
    }

    // Peel `uextend` so a narrow byte test (`b0 <u 128`) bounds `uextend.i32(b0)`.
    if let ValueDef::Result(i, _) = func.dfg.value_def(val)
        && let InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } = func.dfg.insts[i]
    {
        let src = func.dfg.resolve_aliases(arg);
        if let Some(sb) = vbits(func, src) {
            val = src;
            bits = sb;
            umask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
        }
    }

    let (mut lo, mut hi) = (0u64, umask);
    let mut narrowed = false;
    let mut cur = Some((start_inst, start_slot));
    for _ in 0..8 {
        let Some((ct, cs)) = cur else { break };
        if let InstructionData::Brif { arg: c, .. } = func.dfg.insts[ct] {
            let c = func.dfg.resolve_aliases(c);
            if let ValueDef::Result(ci, _) = func.dfg.value_def(c)
                && let InstructionData::IntCompare {
                    cond,
                    args: [lhs, rhs],
                    ..
                } = func.dfg.insts[ci]
            {
                let lhs = func.dfg.resolve_aliases(lhs);
                let rhs = func.dfg.resolve_aliases(rhs);
                let eff_cc = if cs == 0 { cond } else { cranelift_codegen::ir::condcodes::CondCode::complement(cond) };
                if let Opnd::K(k) = opnd(func, rhs) {
                    let k = mask(k as u64, bits);
                    if lhs == val && vbits(func, lhs) == Some(bits) {
                        match eff_cc {
                            IntCC::UnsignedLessThan => {
                                hi = hi.min(k.checked_sub(1)?);
                                narrowed = true;
                            }
                            IntCC::UnsignedLessThanOrEqual => {
                                hi = hi.min(k);
                                narrowed = true;
                            }
                            IntCC::UnsignedGreaterThan => {
                                lo = lo.max(k.checked_add(1)?.min(umask));
                                narrowed = true;
                            }
                            IntCC::UnsignedGreaterThanOrEqual => {
                                lo = lo.max(k);
                                narrowed = true;
                            }
                            IntCC::Equal => {
                                lo = lo.max(k);
                                hi = hi.min(k);
                                narrowed = true;
                            }
                            IntCC::NotEqual if k == lo && lo < umask => {
                                lo += 1;
                                narrowed = true;
                            }
                            IntCC::NotEqual if k == hi && hi > 0 => {
                                hi -= 1;
                                narrowed = true;
                            }
                            _ => {}
                        }
                    } else if let ValueDef::Result(si, _) = func.dfg.value_def(lhs)
                        && let InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: [w, sub_k],
                        } = func.dfg.insts[si]
                        && func.dfg.resolve_aliases(w) == val
                        && vbits(func, w) == Some(bits)
                        && let Opnd::K(sk) = opnd(func, sub_k)
                    {
                        // `(val - base) <=u span` (with `base + span <= umask`)
                        // proves `base <=u val <=u base + span`.
                        let base = mask(sk as u64, bits);
                        let span_opt = match eff_cc {
                            IntCC::UnsignedLessThanOrEqual => Some(k),
                            IntCC::UnsignedLessThan => k.checked_sub(1),
                            _ => None,
                        };
                        if let Some(span) = span_opt
                            && let Some(end) = base.checked_add(span)
                            && end <= umask
                        {
                            lo = lo.max(base);
                            hi = hi.min(end);
                            narrowed = true;
                        }
                    }
                }
            }
        }
        let Some(q) = func.layout.inst_block(ct) else { break };
        cur = match preds[q].as_slice() {
            [(_, pt, ps)] if !table_target.contains(&q) && func.layout.inst_block(*pt) != Some(q) => {
                Some((*pt, *ps))
            }
            _ => None,
        };
    }
    if lo > hi {
        return None;
    }
    narrowed.then_some((lo, hi))
}

fn decide_urange(cc: IntCC, lo: u64, hi: u64, k: u64) -> Option<bool> {
    match cc {
        IntCC::UnsignedLessThan => {
            if hi < k {
                Some(true)
            } else if lo >= k {
                Some(false)
            } else {
                None
            }
        }
        IntCC::UnsignedLessThanOrEqual => {
            if hi <= k {
                Some(true)
            } else if lo > k {
                Some(false)
            } else {
                None
            }
        }
        IntCC::UnsignedGreaterThan => {
            if lo > k {
                Some(true)
            } else if hi <= k {
                Some(false)
            } else {
                None
            }
        }
        IntCC::UnsignedGreaterThanOrEqual => {
            if lo >= k {
                Some(true)
            } else if hi < k {
                Some(false)
            } else {
                None
            }
        }
        IntCC::Equal => {
            if lo == k && hi == k {
                Some(true)
            } else if hi < k || lo > k {
                Some(false)
            } else {
                None
            }
        }
        IntCC::NotEqual => {
            if hi < k || lo > k {
                Some(true)
            } else if lo == k && hi == k {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Build reachable and all predecessor edges `(pred_block, pred_inst, slot)`
/// plus the set of `br_table` targets.
fn build_reachable_preds(
    func: &Function,
) -> (
    cranelift_codegen::dominator_tree::DominatorTree,
    cranelift_codegen::entity::SecondaryMap<Block, Vec<(Block, cranelift_codegen::ir::Inst, u8)>>,
    cranelift_codegen::entity::SecondaryMap<Block, Vec<(Block, cranelift_codegen::ir::Inst, u8)>>,
    FxHashSet<Block>,
) {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    let cfg = ControlFlowGraph::with_function(func);
    let dom = DominatorTree::with_function(func, &cfg);
    let mut preds: cranelift_codegen::entity::SecondaryMap<
        Block,
        Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
    > = cranelift_codegen::entity::SecondaryMap::new();
    let mut all_preds: cranelift_codegen::entity::SecondaryMap<
        Block,
        Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
    > = cranelift_codegen::entity::SecondaryMap::new();
    let mut table_target: FxHashSet<Block> = FxHashSet::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let reach = dom.is_reachable(b);
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                let d = destination.block(&func.dfg.value_lists);
                all_preds[d].push((b, t, 0));
                if reach {
                    preds[d].push((b, t, 0));
                }
            }
            InstructionData::Brif { blocks, .. } => {
                for (k, bc) in blocks.iter().enumerate() {
                    let d = bc.block(&func.dfg.value_lists);
                    all_preds[d].push((b, t, k as u8));
                    if reach {
                        preds[d].push((b, t, k as u8));
                    }
                }
            }
            _ => {
                for bc in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    table_target.insert(bc.block(&func.dfg.value_lists));
                }
            }
        }
    }
    (dom, preds, all_preds, table_target)
}

/// Resolve a block param argument through single-predecessor pass-through
/// blocks (bounded depth) to find an underlying `iconst`.
fn const_arg(
    func: &Function,
    preds: &cranelift_codegen::entity::SecondaryMap<
        Block,
        Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
    >,
    table_target: &FxHashSet<Block>,
    mut v: Value,
) -> Option<u64> {
    for _ in 0..4 {
        v = func.dfg.resolve_aliases(v);
        if let Opnd::K(k) = opnd(func, v) {
            return Some(mask(k as u64, vbits(func, v)?));
        }
        let ValueDef::Param(pb, pk) = func.dfg.value_def(v) else {
            return None;
        };
        if table_target.contains(&pb) {
            return None;
        }
        let [(_, pt, ps)] = preds[pb].as_slice() else {
            return None;
        };
        let bc = match func.dfg.insts[*pt] {
            InstructionData::Jump { destination, .. } => destination,
            InstructionData::Brif { blocks, .. } => blocks[*ps as usize],
            _ => return None,
        };
        v = bc.args(&func.dfg.value_lists).nth(pk)?.as_value()?;
    }
    None
}

/// When a `brif` in `use_b` (or a short single-pred chain leading to `use_b`)
/// rules out a specific value of `param` (e.g. `brif (p != -1), block25, block27`),
/// or a companion flag param `valid` (e.g. `brif (valid & 1), block30, block31`),
/// collect those edge-exclusion guards as `(param_value, must_equal_or_ne_val, is_ne)`.
fn path_guards(
    func: &Function,
    preds: &cranelift_codegen::entity::SecondaryMap<
        Block,
        Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
    >,
    table_target: &FxHashSet<Block>,
    start_block: Block,
) -> Vec<(Value, u64, bool)> {
    let mut guards = Vec::new();
    let mut cur = start_block;
    for _ in 0..8 {
        if table_target.contains(&cur) {
            break;
        }
        let [(_, pt, ps)] = preds[cur].as_slice() else {
            break;
        };
        let Some(pb) = func.layout.inst_block(*pt) else {
            break;
        };
        if pb == cur {
            break;
        }
        if let InstructionData::Brif { arg, .. } = func.dfg.insts[*pt] {
            let mut c = func.dfg.resolve_aliases(arg);
            let mut want_nz = *ps == 0;
            // Peel `band (ireduce (select (x == k), 0, 1)), 1` (rustc's `Option` check).
            if let ValueDef::Result(bi, _) = func.dfg.value_def(c)
                && let InstructionData::Binary {
                    opcode: Opcode::Band,
                    args: [a, b],
                } = func.dfg.insts[bi]
                && matches!(opnd(func, b), Opnd::K(1))
            {
                c = func.dfg.resolve_aliases(a);
            }
            if let ValueDef::Result(ri, _) = func.dfg.value_def(c)
                && let InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg: a,
                } = func.dfg.insts[ri]
            {
                c = func.dfg.resolve_aliases(a);
            }
            if let ValueDef::Result(si, _) = func.dfg.value_def(c)
                && let InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [sc, tv, fv],
                } = func.dfg.insts[si]
                && let (Opnd::K(tk), Opnd::K(fk)) = (opnd(func, tv), opnd(func, fv))
            {
                if tk == 0 && fk != 0 {
                    c = func.dfg.resolve_aliases(sc);
                    want_nz = !want_nz;
                } else if tk != 0 && fk == 0 {
                    c = func.dfg.resolve_aliases(sc);
                }
            }
            if let ValueDef::Result(ci, _) = func.dfg.value_def(c)
                && let InstructionData::IntCompare {
                    cond,
                    args: [lhs, rhs],
                    ..
                } = func.dfg.insts[ci]
                && let Opnd::K(k) = opnd(func, rhs)
            {
                let lhs = func.dfg.resolve_aliases(lhs);
                if let Some(bits) = vbits(func, lhs) {
                    let eff = if want_nz {
                        cond
                    } else {
                        cranelift_codegen::ir::condcodes::CondCode::complement(cond)
                    };
                    match eff {
                        IntCC::Equal => guards.push((lhs, mask(k as u64, bits), false)),
                        IntCC::NotEqual => guards.push((lhs, mask(k as u64, bits), true)),
                        _ => {}
                    }
                }
            } else if let Some(bits) = vbits(func, c) {
                // `brif (valid & 1), taken, not_taken` -> on taken, `valid != 0`.
                if want_nz && bits == 8 {
                    guards.push((c, 0, true));
                } else if want_nz && bits == 32 {
                    guards.push((c, 0, true));
                }
            }
        }
        cur = pb;
    }
    guards
}

/// Check whether `edge_args` entering `join` is provably ruled out by `guards`
/// (e.g. `valid == 0` when `guard` requires `valid != 0`, or `arg == -1` when
/// `guard` requires `p != -1`).
fn edge_is_dead_for_guards(
    func: &Function,
    preds: &cranelift_codegen::entity::SecondaryMap<
        Block,
        Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
    >,
    table_target: &FxHashSet<Block>,
    join: Block,
    bc_args: &[cranelift_codegen::ir::BlockArg],
    guards: &[(Value, u64, bool)],
) -> bool {
    let params = func.dfg.block_params(join);
    for &(gv, gk, is_ne) in guards {
        let Some(idx) = params.iter().position(|&p| p == gv) else {
            continue;
        };
        let Some(av) = bc_args.get(idx).and_then(|a| a.as_value()) else {
            continue;
        };
        let Some(ck) = const_arg(func, preds, table_target, av) else {
            continue;
        };
        if (is_ne && ck == gk) || (!is_ne && ck != gk) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeFlag {
    Const(bool),
    FromBlock(Block),
}

/// Before `unreach` drops assume edges, replace an unsigned/eq/ne `icmp cc, v, K`
/// with a threaded `i8` block param across a short chain of param joins (e.g.
/// `block38 -> block55 -> block32 -> block99` in `str::chars().filter(is_ascii)`).
/// Edges provably ruled out on the path to `icmp` (such as `Option::None` arms
/// where `valid == 0` or `cp == -1`) receive `0` as a don't-care value; every
/// reachable live edge must prove `icmp cc, arg, K` constant via `edge_urange`
/// (including non-wrapping `(w - lo) <=u span` assume edges).
fn thread_phi_cmp(func: &mut Function) -> usize {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::{InstBuilder, types};
    let (dom, preds, all_preds, table_target) = build_reachable_preds(func);
    let entry = func.layout.entry_block();

    struct Plan {
        icmp_i: cranelift_codegen::ir::Inst,
        /// Joins to append an `i8` flag param to, ordered so a child join's
        /// `FromBlock(parent)` always refers to an already-added parent param.
        joins: Vec<(Block, Vec<(cranelift_codegen::ir::Inst, u8, EdgeFlag)>)>,
        /// Block whose flag param replaces `icmp_i` (or `None` if all constant).
        result_join: Option<Block>,
        const_val: bool,
    }

    let mut plans: Vec<Plan> = Vec::new();
    for b in func.layout.blocks() {
        if !dom.is_reachable(b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare {
                cond,
                args: [lhs, rhs],
                ..
            } = func.dfg.insts[i]
            else {
                continue;
            };
            if !matches!(
                cond,
                IntCC::UnsignedLessThan
                    | IntCC::UnsignedLessThanOrEqual
                    | IntCC::UnsignedGreaterThan
                    | IntCC::UnsignedGreaterThanOrEqual
                    | IntCC::Equal
                    | IntCC::NotEqual
            ) {
                continue;
            }
            let r = func.dfg.first_result(i);
            if func.dfg.value_type(r) != types::I8 {
                continue;
            }
            let lhs = func.dfg.resolve_aliases(lhs);
            let rhs = func.dfg.resolve_aliases(rhs);
            let Opnd::K(k) = opnd(func, rhs) else {
                continue;
            };
            let Some(bits) = vbits(func, lhs) else {
                continue;
            };
            let ku = mask(k as u64, bits);
            let ValueDef::Param(top_join, _) = func.dfg.value_def(lhs) else {
                continue;
            };
            if Some(top_join) == entry
                || table_target.contains(&top_join)
                || !dom.dominates(top_join, b, &func.layout)
            {
                continue;
            }
            let guards = path_guards(func, &preds, &table_target, b);

            // Recursively resolve `v` (must be a block param) across up to
            // depth 3 of joins, collecting the flag-param wiring for each join.
            let mut visited: FxHashSet<Block> = FxHashSet::default();
            let mut joins: Vec<(Block, Vec<(cranelift_codegen::ir::Inst, u8, EdgeFlag)>)> =
                Vec::new();
            let mut saw_true = false;
            let mut saw_false = false;

            #[allow(clippy::too_many_arguments)]
            fn solve(
                func: &Function,
                preds: &cranelift_codegen::entity::SecondaryMap<
                    Block,
                    Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
                >,
                all_preds: &cranelift_codegen::entity::SecondaryMap<
                    Block,
                    Vec<(Block, cranelift_codegen::ir::Inst, u8)>,
                >,
                table_target: &FxHashSet<Block>,
                entry: Option<Block>,
                guards: &[(Value, u64, bool)],
                cond: IntCC,
                ku: u64,
                v: Value,
                depth: usize,
                visited: &mut FxHashSet<Block>,
                joins: &mut Vec<(Block, Vec<(cranelift_codegen::ir::Inst, u8, EdgeFlag)>)>,
                saw_true: &mut bool,
                saw_false: &mut bool,
            ) -> bool {
                let v = func.dfg.resolve_aliases(v);
                let ValueDef::Param(join, pk) = func.dfg.value_def(v) else {
                    return false;
                };
                if Some(join) == entry
                    || table_target.contains(&join)
                    || visited.len() >= 16
                    || !visited.insert(join)
                {
                    return false;
                }
                let ps = &preds[join];
                if ps.is_empty() || ps.len() > 8 || all_preds[join].len() != ps.len() {
                    return false;
                }
                let mut edges: Vec<(cranelift_codegen::ir::Inst, u8, EdgeFlag)> =
                    Vec::with_capacity(ps.len());
                for &(_pb, pt, slot) in ps {
                    let bc = match func.dfg.insts[pt] {
                        InstructionData::Jump { destination, .. } => destination,
                        InstructionData::Brif { blocks, .. } => blocks[slot as usize],
                        _ => return false,
                    };
                    let bc_args: Vec<cranelift_codegen::ir::BlockArg> =
                        bc.args(&func.dfg.value_lists).collect();
                    let Some(av) = bc_args.get(pk).and_then(|a| a.as_value()) else {
                        return false;
                    };
                    let av = func.dfg.resolve_aliases(av);
                    if av == v {
                        return false;
                    }
                    // Dead edge under dominating guards (e.g. `valid == 0` or `cp == -1`).
                    if edge_is_dead_for_guards(func, preds, table_target, join, &bc_args, guards) {
                        edges.push((pt, slot, EdgeFlag::Const(false)));
                        continue;
                    }
                    // Direct range proof along this edge.
                    if let Some((lo, hi)) =
                        edge_urange(func, preds, table_target, pt, slot, av)
                        && let Some(val) = decide_urange(cond, lo, hi, ku)
                    {
                        if val {
                            *saw_true = true;
                        } else {
                            *saw_false = true;
                        }
                        edges.push((pt, slot, EdgeFlag::Const(val)));
                        continue;
                    }
                    // Otherwise recurse into a predecessor block param (bounded depth).
                    if depth > 0
                        && let ValueDef::Param(parent_join, _) = func.dfg.value_def(av)
                        && parent_join != join
                        && !visited.contains(&parent_join)
                    {
                        // Translate any guard on `join`'s params into `parent_join`'s
                        // params through `bc_args` (e.g. `v201 != 0` on `block55`
                        // becomes `v250 != 0` on `block38`).
                        let mut sub_guards: Vec<(Value, u64, bool)> = guards
                            .iter()
                            .filter_map(|&(gv, gk, is_ne)| {
                                if let Some(gi) = func
                                    .dfg
                                    .block_params(join)
                                    .iter()
                                    .position(|&p| p == gv)
                                    && let Some(mapped) =
                                        bc_args.get(gi).and_then(|a| a.as_value())
                                {
                                    Some((func.dfg.resolve_aliases(mapped), gk, is_ne))
                                } else {
                                    Some((gv, gk, is_ne))
                                }
                            })
                            .collect();
                        if let Some(pb) = func.layout.inst_block(pt) {
                            sub_guards.extend(path_guards(func, preds, table_target, pb));
                        }
                        if solve(
                            func,
                            preds,
                            all_preds,
                            table_target,
                            entry,
                            &sub_guards,
                            cond,
                            ku,
                            av,
                            depth - 1,
                            visited,
                            joins,
                            saw_true,
                            saw_false,
                        ) {
                            edges.push((pt, slot, EdgeFlag::FromBlock(parent_join)));
                            continue;
                        }
                    }
                    return false;
                }
                joins.push((join, edges));
                true
            }

            if solve(
                func,
                &preds,
                &all_preds,
                &table_target,
                entry,
                &guards,
                cond,
                ku,
                lhs,
                3,
                &mut visited,
                &mut joins,
                &mut saw_true,
                &mut saw_false,
            ) {
                if !saw_true && !saw_false {
                    continue;
                }
                if saw_true && saw_false {
                    plans.push(Plan {
                        icmp_i: i,
                        joins,
                        result_join: Some(top_join),
                        const_val: false,
                    });
                } else {
                    plans.push(Plan {
                        icmp_i: i,
                        joins: Vec::new(),
                        result_join: None,
                        const_val: saw_true,
                    });
                }
            }
        }
    }

    let mut n = 0;
    for plan in plans {
        if !matches!(func.dfg.insts[plan.icmp_i], InstructionData::IntCompare { .. }) {
            continue;
        }
        let r = func.dfg.first_result(plan.icmp_i);
        let Some(result_join) = plan.result_join else {
            func.dfg.insts[plan.icmp_i] = InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm: (plan.const_val as i64).into(),
            };
            n += 1;
            continue;
        };
        let mut param_of: rustc_hash::FxHashMap<Block, Value> = Default::default();
        for (join, edges) in plan.joins {
            let flag = func.dfg.append_block_param(join, types::I8);
            param_of.insert(join, flag);
            for (pt, slot, ef) in edges {
                let arg_val = match ef {
                    EdgeFlag::Const(val) => {
                        let mut cur = FuncCursor::new(func).at_inst(pt);
                        cur.ins().iconst(types::I8, val as i64)
                    }
                    EdgeFlag::FromBlock(pj) => param_of[&pj],
                };
                let bc = match func.dfg.insts[pt] {
                    InstructionData::Jump { destination, .. } => destination,
                    InstructionData::Brif { blocks, .. } => blocks[slot as usize],
                    _ => unreachable!(),
                };
                let mut new_args: Vec<cranelift_codegen::ir::BlockArg> =
                    bc.args(&func.dfg.value_lists).collect();
                new_args.push(arg_val.into());
                let new_bc = cranelift_codegen::ir::BlockCall::new(
                    join,
                    new_args,
                    &mut func.dfg.value_lists,
                );
                match &mut func.dfg.insts[pt] {
                    InstructionData::Jump { destination, .. } => *destination = new_bc,
                    InstructionData::Brif { blocks, .. } => blocks[slot as usize] = new_bc,
                    _ => unreachable!(),
                }
            }
        }
        let result_flag = param_of[&result_join];
        func.dfg.detach_inst_results(plan.icmp_i);
        func.layout.remove_inst(plan.icmp_i);
        func.dfg.change_to_alias(r, result_flag);
        n += 1;
    }
    n
}

/// An icmp operand: a value, or an `iconst` compared by its bits so two
/// fresh copies of `n` still match before GVN.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Opnd {
    V(Value),
    K(i64),
}

fn opnd(func: &Function, v: Value) -> Opnd {
    let v = func.dfg.resolve_aliases(v);
    if let ValueDef::Result(i, _) = func.dfg.value_def(v)
        && let InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } = func.dfg.insts[i]
    {
        return Opnd::K(imm.bits());
    }
    Opnd::V(v)
}

/// Same relational compare. Equality stays out: this fold is the
/// `assume(i < n)` fact, not a second copy of the eq/ne retest.
fn rel_key(func: &Function, v: Value) -> Option<(IntCC, Opnd, Opnd)> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[i] {
        InstructionData::IntCompare { cond, args, .. }
            if !matches!(cond, IntCC::Equal | IntCC::NotEqual) =>
        {
            Some((cond, opnd(func, args[0]), opnd(func, args[1])))
        }
        _ => None,
    }
}

/// `brif c, live, unreach` makes `c` known on `live`. A later `brif` on
/// the same compare, in a block `live` dominates, takes that side.
/// The source branch itself is left for the edge-drop below: its block
/// is not dominated by `live`.
fn fold_dominated(func: &mut Function, dead: &FxHashSet<Block>) -> usize {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    let cfg = ControlFlowGraph::with_function(func);
    let dom = DominatorTree::with_function(func, &cfg);
    let mut facts = Vec::new();
    for b in func.layout.blocks() {
        if dead.contains(&b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif {
            arg,
            blocks: [then, els],
            ..
        } = func.dfg.insts[t]
        else {
            continue;
        };
        let (tb, eb) = (
            then.block(&func.dfg.value_lists),
            els.block(&func.dfg.value_lists),
        );
        let (live, holds) = match (dead.contains(&tb), dead.contains(&eb)) {
            (false, true) => (tb, true),
            (true, false) => (eb, false),
            _ => continue,
        };
        let Some(k) = rel_key(func, arg) else {
            continue;
        };
        facts.push((live, k, holds));
    }
    if facts.is_empty() {
        return 0;
    }
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        if dead.contains(&b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif {
            arg,
            blocks: [then, els],
            ..
        } = func.dfg.insts[t]
        else {
            continue;
        };
        let (tb, eb) = (
            then.block(&func.dfg.value_lists),
            els.block(&func.dfg.value_lists),
        );
        if dead.contains(&tb) || dead.contains(&eb) {
            continue;
        }
        let Some(k) = rel_key(func, arg) else {
            continue;
        };
        let Some(holds) = facts
            .iter()
            .find(|(live, fk, _)| *fk == k && dom.try_dominates(*live, b, &func.layout))
            .map(|(_, _, h)| *h)
        else {
            continue;
        };
        let keep = if holds { then } else { els };
        func.dfg.insts[t] = InstructionData::Jump {
            opcode: Opcode::Jump,
            destination: keep,
        };
        n += 1;
    }
    n
}

/// Bits of `v`'s type, for the constant evaluator (ints up to 64 bits).
fn vbits(func: &Function, v: Value) -> Option<u32> {
    let t = func.dfg.value_type(v);
    (t.is_int() && t.bits() <= 64).then(|| t.bits())
}

fn mask(x: u64, bits: u32) -> u64 {
    if bits >= 64 { x } else { x & ((1u64 << bits) - 1) }
}

fn sext(x: u64, bits: u32) -> i64 {
    if bits >= 64 {
        x as i64
    } else {
        ((x << (64 - bits)) as i64) >> (64 - bits)
    }
}

/// The value of `v` when the block params in `env` hold the given
/// constants; `None` when it depends on anything else. `fuel` bounds
/// the walk (shared across the whole evaluation).
fn ceval(func: &Function, v: Value, env: &[(Value, u64)], fuel: &mut u32) -> Option<u64> {
    if *fuel == 0 {
        return None;
    }
    *fuel -= 1;
    let v = func.dfg.resolve_aliases(v);
    let bits = vbits(func, v)?;
    if let Some(&(_, k)) = env.iter().find(|(p, _)| *p == v) {
        return Some(mask(k, bits));
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    let r = match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => imm.bits() as u64,
        InstructionData::IntCompare { cond, args, .. } => {
            let ob = vbits(func, args[0])?;
            let a = ceval(func, args[0], env, fuel)?;
            let b = ceval(func, args[1], env, fuel)?;
            let (sa, sb) = (sext(a, ob), sext(b, ob));
            let r = match cond {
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
            };
            r as u64
        }
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => {
            let c = ceval(func, args[0], env, fuel)?;
            ceval(func, if c != 0 { args[1] } else { args[2] }, env, fuel)?
        }
        InstructionData::Binary { opcode, args } => {
            let a = ceval(func, args[0], env, fuel)?;
            let b = ceval(func, args[1], env, fuel)?;
            match opcode {
                Opcode::Band => a & b,
                Opcode::Bor => a | b,
                Opcode::Bxor => a ^ b,
                Opcode::Iadd => a.wrapping_add(b),
                Opcode::Isub => a.wrapping_sub(b),
                _ => return None,
            }
        }
        InstructionData::Unary { opcode, arg } => {
            let ab = vbits(func, arg)?;
            let a = ceval(func, arg, env, fuel)?;
            match opcode {
                Opcode::Ireduce | Opcode::Uextend => a,
                Opcode::Sextend => sext(a, ab) as u64,
                Opcode::Bnot => !a,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(mask(r, bits))
}

/// Edges that pass a constant into a block param and thereby decide a
/// `brif` toward unreachable code are themselves unreachable: redirect
/// them straight to the dead block, so the caller's `dead_blocks` /
/// edge-drop removes the test that guarded them too.
///
/// `unwrap_unchecked` on an `Option<&T>` built by a branch is the shape:
/// `P(p = phi(null, ptr))`, `brif p != 0, live, dead`. The `null` edge
/// cannot be taken, so the `ptr == end` branch selecting it folds.
///
/// Between the param block and the `brif` only quiet instructions run
/// (a chain of single-predecessor jumps), so entering along the edge
/// reaches the trap with no effect in between. One pass over the
/// blocks; each evaluation has a fixed fuel.
fn thread_const_edges(func: &mut Function, dead: &FxHashSet<Block>) -> usize {
    use cranelift_codegen::ir::Inst;
    // Predecessor edges: (pred terminator, slot in its `blocks`).
    let mut preds: cranelift_codegen::entity::SecondaryMap<Block, Vec<(Inst, u8)>> =
        cranelift_codegen::entity::SecondaryMap::new();
    let mut table_target: FxHashSet<Block> = FxHashSet::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                preds[destination.block(&func.dfg.value_lists)].push((t, 0));
            }
            InstructionData::Brif { blocks, .. } => {
                for (k, bc) in blocks.iter().enumerate() {
                    preds[bc.block(&func.dfg.value_lists)].push((t, k as u8));
                }
            }
            _ => {
                for bc in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    table_target.insert(bc.block(&func.dfg.value_lists));
                }
            }
        }
    }
    let all_quiet = |func: &Function, b: Block| {
        let t = func.layout.last_inst(b);
        func.layout.block_insts(b).all(|i| Some(i) == t || quiet(func, i))
    };
    // (pred terminator, slot, dead block to enter instead)
    let mut redirects: Vec<(Inst, u8, Block)> = Vec::new();
    for b in func.layout.blocks() {
        if dead.contains(&b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif {
            arg,
            blocks: [then, els],
            ..
        } = func.dfg.insts[t]
        else {
            continue;
        };
        let (tb, eb) = (
            then.block(&func.dfg.value_lists),
            els.block(&func.dfg.value_lists),
        );
        // `dead_when`: the condition value that enters the dead block.
        let (d, dcall, dead_when) = match (dead.contains(&tb), dead.contains(&eb)) {
            (true, false) => (tb, then, true),
            (false, true) => (eb, els, false),
            _ => continue,
        };
        if !dcall.args(&func.dfg.value_lists).next().is_none() || !all_quiet(func, b) {
            continue;
        }
        // The join the test hangs off: `b`, or up a short chain of
        // single-predecessor quiet jumps.
        let mut pb = b;
        let mut ok = true;
        for _ in 0..4 {
            // A join: its params, or its edges' own branch conditions,
            // are what the test can depend on.
            let ps = &preds[pb];
            if !func.dfg.block_params(pb).is_empty() || ps.len() > 1 {
                break;
            }
            if ps.len() != 1 || table_target.contains(&pb) {
                ok = false;
                break;
            }
            let (pt, _) = ps[0];
            if !matches!(func.dfg.insts[pt], InstructionData::Jump { .. }) {
                ok = false;
                break;
            }
            let Some(q) = func.layout.inst_block(pt) else {
                ok = false;
                break;
            };
            if q == pb || !all_quiet(func, q) {
                ok = false;
                break;
            }
            pb = q;
        }
        if !ok
            || (func.dfg.block_params(pb).is_empty() && preds[pb].len() < 2)
            || table_target.contains(&pb)
        {
            continue;
        }
        let params: Vec<Value> = func.dfg.block_params(pb).to_vec();
        let mut env: Vec<(Value, u64)> = Vec::new();
        for &(pt, slot) in &preds[pb] {
            let bc = match func.dfg.insts[pt] {
                InstructionData::Jump { destination, .. } => destination,
                InstructionData::Brif { blocks, .. } => blocks[slot as usize],
                _ => continue,
            };
            env.clear();
            for (p, a) in params.iter().zip(bc.args(&func.dfg.value_lists)) {
                let Some(a) = a.as_value() else { continue };
                if let Opnd::K(k) = opnd(func, a) {
                    env.push((*p, k as u64));
                }
            }
            // Branch conditions known along the edge: the edge's own
            // `brif`, and those up the single-predecessor chain above it
            // (jumpthread turns `phi(null, p) == null` into the test that
            // chose the `null` arm, so the fact is that test's value).
            let mut cur = Some((pt, slot));
            for _ in 0..4 {
                let Some((ct, cs)) = cur else { break };
                if let InstructionData::Brif { arg: c2, .. } = func.dfg.insts[ct] {
                    let c2 = func.dfg.resolve_aliases(c2);
                    let is_cmp = matches!(
                        func.dfg.value_def(c2),
                        ValueDef::Result(ci, _)
                            if matches!(func.dfg.insts[ci], InstructionData::IntCompare { .. })
                    );
                    if cs == 1 {
                        env.push((c2, 0));
                    } else if is_cmp {
                        env.push((c2, 1));
                    }
                }
                let Some(q) = func.layout.inst_block(ct) else { break };
                cur = match preds[q].as_slice() {
                    [one] if !table_target.contains(&q) && q != pb => Some(*one),
                    _ => None,
                };
            }
            if env.is_empty() {
                continue;
            }
            let mut fuel = 48;
            if let Some(c) = ceval(func, arg, &env, &mut fuel)
                && (c != 0) == dead_when
            {
                redirects.push((pt, slot, d));
            }
        }
    }
    let n = redirects.len();
    for (pt, slot, d) in redirects {
        let call = cranelift_codegen::ir::BlockCall::new(d, [], &mut func.dfg.value_lists);
        match &mut func.dfg.insts[pt] {
            InstructionData::Jump { destination, .. } => *destination = call,
            InstructionData::Brif { blocks, .. } => blocks[slot as usize] = call,
            _ => unreachable!(),
        }
    }
    n
}

/// Returns the number of edges removed.
///
/// `fold_facts` also folds a dominated copy of the compare. The pipeline
/// passes `Pipe::wasm`. Native stays the edge-drop only: the fold was
/// not timed there.
pub fn run(func: &mut Function, fold_facts: bool) -> usize {
    run_with(func, fold_facts, false)
}

/// `(fold_facts, phi)` for a target, `on(knob)` saying whether a knob is
/// `1`. Both halves were written for wasm and are on there
/// (`PLIRON_UNREACH_PHI=0` turns the threading off everywhere). Native
/// keeps the plain edge-drop unless asked:
///
/// * `PLIRON_UNREACH_PHI_X64`: the threading on x86-64. The scope records
///   where it was measured (the 8-app bench on Linux and Windows), not a
///   property of the architecture. `str::chars()` is the case: its
///   continuation bytes are `*iter.next().unwrap_unchecked()`, and without
///   the threading every one keeps `p == end ? null : p` as a select in
///   front of its load.
/// * `PLIRON_UNREACH_PHI_NATIVE`: the same on every native target.
/// * `PLIRON_UNREACH_FOLD_NATIVE`: the dominated-compare fold on native
///   (nothing to fold there today: only wasm lowers range assumes).
pub fn modes(wasm: bool, x64: bool, on: impl Fn(&str) -> bool) -> (bool, bool) {
    let native_phi =
        !wasm && (on("PLIRON_UNREACH_PHI_NATIVE") || (x64 && on("PLIRON_UNREACH_PHI_X64")));
    let phi = (wasm || native_phi) && on("PLIRON_UNREACH_PHI");
    let fold = wasm || on("PLIRON_UNREACH_FOLD_NATIVE");
    (fold, phi)
}

/// [`run`] with the constant-edge threading chosen by the caller.
pub fn run_with(func: &mut Function, fold_facts: bool, phi: bool) -> usize {
    let mut dead = dead_blocks(func);
    if dead.is_empty() {
        return 0;
    }
    let mut n = 0;
    // `PLIRON_UNREACH_PHICMP=1`: before dropping assume edges, fold
    // uniform-constant params and thread edge-decided unsigned compares over
    // block params into an `i8` flag param.
    if phicmp_on() {
        let k = thread_phi_cmp(func);
        if k > 0 {
            n += k;
            dead = dead_blocks(func);
        }
    }
    // `phi` (`PLIRON_UNREACH_PHI`): constant edges that decide a test toward
    // unreachable code. A redirected edge can make its source block dead
    // in turn, so the dead set is recomputed (bounded rounds).
    if phi {
        for _ in 0..3 {
            let k = thread_const_edges(func, &dead);
            if k == 0 {
                break;
            }
            n += k;
            dead = dead_blocks(func);
        }
    }
    if fold_facts {
        n += fold_dominated(func, &dead);
    }
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b in blocks {
        if dead.contains(&b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        match func.dfg.insts[t] {
            InstructionData::Brif {
                opcode: Opcode::Brif,
                blocks: [then, els],
                ..
            } => {
                let (tb, eb) = (
                    then.block(&func.dfg.value_lists),
                    els.block(&func.dfg.value_lists),
                );
                let keep = match (dead.contains(&tb), dead.contains(&eb)) {
                    (true, false) => els,
                    (false, true) => then,
                    _ => continue,
                };
                func.dfg.insts[t] = InstructionData::Jump {
                    opcode: Opcode::Jump,
                    destination: keep,
                };
                n += 1;
            }
            InstructionData::BranchTable { table, .. } => {
                let jt = &func.dfg.jump_tables[table];
                let pool = &func.dfg.value_lists;
                let Some(live) = jt
                    .all_branches()
                    .iter()
                    .find(|bc| !dead.contains(&bc.block(pool)))
                    .copied()
                else {
                    continue;
                };
                let live = live.deep_clone(&mut func.dfg.value_lists);
                let dfg = &mut func.dfg;
                let pool = &mut dfg.value_lists;
                let jt = &mut dfg.jump_tables[table];
                let branches = if *KEEP_DEFAULT { jt.as_mut_slice() } else { jt.all_branches_mut() };
                for bc in branches {
                    if dead.contains(&bc.block(pool)) {
                        *bc = live.deep_clone(pool);
                        n += 1;
                    }
                }
            }
            _ => {}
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

    fn brifs(func: &Function) -> usize {
        func.layout
            .blocks()
            .filter(|&b| {
                func.layout.last_inst(b).is_some_and(|t| {
                    matches!(func.dfg.insts[t], InstructionData::Brif { .. })
                })
            })
            .count()
    }

    /// `assume(i < assume_k)` as a trap edge, then a slice check on a
    /// fresh `iconst check_k`. Returns `(func, mid, ok)`.
    fn assume_then_check(assume_k: i64, check_k: i64) -> (Function, Block, Block) {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let mid = func.dfg.make_block();
        let ok = func.dfg.make_block();
        let panicb = func.dfg.make_block();
        let dead = func.dfg.make_block();
        for b in [entry, mid, ok, panicb, dead] {
            func.layout.append_block(b);
        }
        let i = func.dfg.append_block_param(entry, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k1 = cur.ins().iconst(types::I32, assume_k);
        let c1 = cur.ins().icmp(IntCC::UnsignedLessThan, i, k1);
        cur.ins().brif(c1, mid, &[], dead, &[]);
        FuncCursor::new(&mut func)
            .at_bottom(dead)
            .ins()
            .trap(TrapCode::unwrap_user(UNREACHABLE));
        let mut cur = FuncCursor::new(&mut func).at_bottom(mid);
        let k2 = cur.ins().iconst(types::I32, check_k);
        let c2 = cur.ins().icmp(IntCC::UnsignedLessThan, i, k2);
        cur.ins().brif(c2, ok, &[], panicb, &[]);
        FuncCursor::new(&mut func)
            .at_bottom(panicb)
            .ins()
            .trap(TrapCode::unwrap_user(1));
        FuncCursor::new(&mut func).at_bottom(ok).ins().return_(&[]);
        (func, mid, ok)
    }

    /// `assume(i < 54)` as a trap edge, then the slice check on a second
    /// `iconst 54`. The check becomes a jump; the assume edge does too.
    #[test]
    fn assume_ult_folds_the_later_check() {
        let (mut func, mid, ok) = assume_then_check(54, 54);
        assert_eq!(brifs(&func), 2);
        run(&mut func, true);
        assert_eq!(brifs(&func), 0, "assume and the dominated check both go");
        let mid_term = func.layout.last_inst(mid).unwrap();
        match func.dfg.insts[mid_term] {
            InstructionData::Jump { destination, .. } => {
                assert_eq!(destination.block(&func.dfg.value_lists), ok);
            }
            _ => panic!("check was not folded to the in-bounds arm"),
        }
    }

    /// A different bound is not the assume's fact.
    #[test]
    fn assume_ult_leaves_a_different_bound() {
        let (mut func, _, _) = assume_then_check(54, 7);
        run(&mut func, true);
        assert_eq!(brifs(&func), 1, "the other bound stays");
    }
    fn jumps_to(func: &Function, b: Block) -> Option<Block> {
        match func.dfg.insts[func.layout.last_inst(b)?] {
            InstructionData::Jump { destination, .. } => {
                Some(destination.block(&func.dfg.value_lists))
            }
            _ => None,
        }
    }

    /// `unwrap_unchecked` on `if p == e { None } else { Some(p) }`:
    /// `join(q = phi(0, p))`, `brif q, live, dead`. `store_first` puts a
    /// store ahead of the test in `join`. Returns `(func, entry, some)`.
    fn phi_null(store_first: bool) -> (Function, Block, Block) {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let [entry, none, some, join, live, dead] = [(); 6].map(|_| func.dfg.make_block());
        for b in [entry, none, some, join, live, dead] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(entry, types::I32);
        let e = func.dfg.append_block_param(entry, types::I32);
        let q = func.dfg.append_block_param(join, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let c = cur.ins().icmp(IntCC::Equal, p, e);
        cur.ins().brif(c, none, &[], some, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(none);
        let z = cur.ins().iconst(types::I32, 0);
        cur.ins().jump(join, &[z.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(some);
        cur.ins().jump(join, &[p.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(join);
        if store_first {
            cur.ins().store(cranelift_codegen::ir::MemFlagsData::trusted(), q, e, 0);
        }
        // The frontend's shape: `band (ireduce (select (q == 0), 0, 1)), 1`.
        let z = cur.ins().iconst(types::I32, 0);
        let isnull = cur.ins().icmp(IntCC::Equal, q, z);
        let one = cur.ins().iconst(types::I32, 1);
        let sel = cur.ins().select(isnull, z, one);
        let r = cur.ins().ireduce(types::I8, sel);
        let k1 = cur.ins().iconst(types::I8, 1);
        let m = cur.ins().band(r, k1);
        cur.ins().brif(m, live, &[], dead, &[]);
        FuncCursor::new(&mut func)
            .at_bottom(dead)
            .ins()
            .trap(TrapCode::unwrap_user(UNREACHABLE));
        let mut cur = FuncCursor::new(&mut func).at_bottom(live);
        let v = cur.ins().load(types::I32, cranelift_codegen::ir::MemFlagsData::trusted(), q, 0);
        cur.ins().return_(&[v]);
        (func, entry, some)
    }

    /// The `null` edge decides the test toward the trap, so the branch
    /// that chose it goes: `entry` jumps to the `Some` arm.
    #[test]
    fn phi_null_edge_drops_the_guard() {
        let (mut func, entry, some) = phi_null(false);
        assert_eq!(brifs(&func), 2);
        run_with(&mut func, false, true);
        assert_eq!(brifs(&func), 0);
        assert_eq!(jumps_to(&func, entry), Some(some));
    }

    /// Without the threading only the test at the join goes.
    #[test]
    fn phi_null_edge_off_keeps_the_guard() {
        let (mut func, entry, _) = phi_null(false);
        run_with(&mut func, false, false);
        assert_eq!(brifs(&func), 1);
        assert_eq!(jumps_to(&func, entry), None);
    }

    /// A store between the join and the test is an effect on the way to
    /// the trap: the edge is left alone.
    #[test]
    fn phi_null_edge_keeps_an_effect() {
        let (mut func, entry, _) = phi_null(true);
        run_with(&mut func, false, true);
        assert_eq!(jumps_to(&func, entry), None);
    }

    /// jumpthread's form: the join tests the condition that chose the
    /// arm (`brif c, none, some` ... `brif c, dead, live`).
    #[test]
    fn same_condition_edge_drops_the_guard() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        sig.params.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let [entry, none, some, join, live, dead] = [(); 6].map(|_| func.dfg.make_block());
        for b in [entry, none, some, join, live, dead] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(entry, types::I32);
        let e = func.dfg.append_block_param(entry, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let c = cur.ins().icmp(IntCC::Equal, p, e);
        cur.ins().brif(c, none, &[], some, &[]);
        FuncCursor::new(&mut func).at_bottom(none).ins().jump(join, &[]);
        FuncCursor::new(&mut func).at_bottom(some).ins().jump(join, &[]);
        FuncCursor::new(&mut func).at_bottom(join).ins().brif(c, dead, &[], live, &[]);
        FuncCursor::new(&mut func)
            .at_bottom(dead)
            .ins()
            .trap(TrapCode::unwrap_user(UNREACHABLE));
        FuncCursor::new(&mut func).at_bottom(live).ins().return_(&[]);
        run_with(&mut func, false, true);
        assert_eq!(brifs(&func), 0);
        assert_eq!(jumps_to(&func, entry), Some(some));
    }

    /// `chars_ascii` shape: ASCII arm (`b0 <u 128`, `uextend`) and multibyte
    /// arm (`(cp - 128) <=u 0xffff_ff7f` assume edge) merge through a
    /// uniform-constant validity flag and a dead-armed join before
    /// `icmp ule cp, 127`. `thread_phi_cmp` replaces the compare with an `i8`
    /// block param (`1` on ASCII, `0` on multibyte), making `cp` dead once
    /// the assume edges drop.
    #[test]
    fn phicmp_threads_ascii_flag_across_assume_merge() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I8));
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let [
            entry, ascii, ascii2, multi, multi_ok, multi_trap,
            join, check_valid, valid_b, invalid_b, merge, after,
        ] = [(); 12].map(|_| func.dfg.make_block());
        for b in [
            entry, ascii, ascii2, multi, multi_ok, multi_trap,
            join, check_valid, valid_b, invalid_b, merge, after,
        ] {
            func.layout.append_block(b);
        }
        let b0 = func.dfg.append_block_param(entry, types::I8);
        let mb = func.dfg.append_block_param(entry, types::I32);
        let valid_p = func.dfg.append_block_param(join, types::I32);
        let cp_p = func.dfg.append_block_param(join, types::I32);
        let res_p = func.dfg.append_block_param(merge, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k128_8 = cur.ins().iconst(types::I8, -128);
        let is_ascii = cur.ins().icmp(IntCC::UnsignedLessThan, b0, k128_8);
        cur.ins().brif(is_ascii, ascii, &[], multi, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(ascii);
        let ext = cur.ins().uextend(types::I32, b0);
        let one_a = cur.ins().iconst(types::I32, 1);
        cur.ins().jump(ascii2, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(ascii2);
        cur.ins().jump(join, &[one_a.into(), ext.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(multi);
        let k128 = cur.ins().iconst(types::I32, 128);
        let sub = cur.ins().isub(mb, k128);
        let span = cur.ins().iconst(types::I32, -129);
        let ok = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, sub, span);
        cur.ins().brif(ok, multi_ok, &[], multi_trap, &[]);
        FuncCursor::new(&mut func)
            .at_bottom(multi_trap)
            .ins()
            .trap(TrapCode::unwrap_user(UNREACHABLE));
        let mut cur = FuncCursor::new(&mut func).at_bottom(multi_ok);
        let one_m = cur.ins().iconst(types::I32, 1);
        cur.ins().jump(join, &[one_m.into(), mb.into()]);

        FuncCursor::new(&mut func).at_bottom(join).ins().jump(check_valid, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(check_valid);
        let v8 = cur.ins().ireduce(types::I8, valid_p);
        let m1 = cur.ins().iconst(types::I8, 1);
        let vt = cur.ins().band(v8, m1);
        cur.ins().brif(vt, valid_b, &[], invalid_b, &[]);
        FuncCursor::new(&mut func).at_bottom(valid_b).ins().jump(merge, &[cp_p.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(invalid_b);
        let neg1 = cur.ins().iconst(types::I32, -1);
        cur.ins().jump(merge, &[neg1.into()]);
        FuncCursor::new(&mut func).at_bottom(merge).ins().jump(after, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(after);
        let k127 = cur.ins().iconst(types::I32, 127);
        let cmp = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, res_p, k127);
        let ret = cur.ins().uextend(types::I32, cmp);
        cur.ins().return_(&[ret]);

        let changed = thread_phi_cmp(&mut func);
        assert!(changed > 0, "expected thread_phi_cmp to fire");
        let after_has_icmp = func.layout.block_insts(after).any(|i| {
            matches!(func.dfg.insts[i], InstructionData::IntCompare { .. })
        });
        assert!(!after_has_icmp, "icmp ule cp, 127 should be replaced by flag param");
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&func, &flags).unwrap();
    }

    /// Without the assume edge on the multibyte arm, `mb` is unbounded and
    /// `icmp ule cp, 127` must stay untouched.
    #[test]
    fn phicmp_skips_when_multibyte_edge_unbounded() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I8));
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let [entry, ascii, multi, join] = [(); 4].map(|_| func.dfg.make_block());
        for b in [entry, ascii, multi, join] {
            func.layout.append_block(b);
        }
        let b0 = func.dfg.append_block_param(entry, types::I8);
        let mb = func.dfg.append_block_param(entry, types::I32);
        let cp = func.dfg.append_block_param(join, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k128_8 = cur.ins().iconst(types::I8, -128);
        let is_ascii = cur.ins().icmp(IntCC::UnsignedLessThan, b0, k128_8);
        cur.ins().brif(is_ascii, ascii, &[], multi, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(ascii);
        let ext = cur.ins().uextend(types::I32, b0);
        cur.ins().jump(join, &[ext.into()]);
        FuncCursor::new(&mut func).at_bottom(multi).ins().jump(join, &[mb.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(join);
        let k127 = cur.ins().iconst(types::I32, 127);
        let cmp = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, cp, k127);
        let ret = cur.ins().uextend(types::I32, cmp);
        cur.ins().return_(&[ret]);

        assert_eq!(thread_phi_cmp(&mut func), 0);
    }

    /// Wrapping `(mb - 128) <=u 0xffff_ff80` overflows `u32` (wraps around to 0),
    /// so it must NOT prove `mb >= 128`.
    #[test]
    fn phicmp_skips_wrapping_sub_range() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I8));
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let [entry, ascii, multi, multi_ok, multi_trap, join] =
            [(); 6].map(|_| func.dfg.make_block());
        for b in [entry, ascii, multi, multi_ok, multi_trap, join] {
            func.layout.append_block(b);
        }
        let b0 = func.dfg.append_block_param(entry, types::I8);
        let mb = func.dfg.append_block_param(entry, types::I32);
        let cp = func.dfg.append_block_param(join, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k128_8 = cur.ins().iconst(types::I8, -128);
        let is_ascii = cur.ins().icmp(IntCC::UnsignedLessThan, b0, k128_8);
        cur.ins().brif(is_ascii, ascii, &[], multi, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(ascii);
        let ext = cur.ins().uextend(types::I32, b0);
        cur.ins().jump(join, &[ext.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(multi);
        let k128 = cur.ins().iconst(types::I32, 128);
        let sub = cur.ins().isub(mb, k128);
        let span = cur.ins().iconst(types::I32, -128); // 128 + 0xffff_ff80 overflows u32!
        let ok = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, sub, span);
        cur.ins().brif(ok, multi_ok, &[], multi_trap, &[]);
        FuncCursor::new(&mut func)
            .at_bottom(multi_trap)
            .ins()
            .trap(TrapCode::unwrap_user(UNREACHABLE));
        FuncCursor::new(&mut func).at_bottom(multi_ok).ins().jump(join, &[mb.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(join);
        let k127 = cur.ins().iconst(types::I32, 127);
        let cmp = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, cp, k127);
        let ret = cur.ins().uextend(types::I32, cmp);
        cur.ins().return_(&[ret]);

        assert_eq!(thread_phi_cmp(&mut func), 0);
    }

    /// A join block entered by a `try_call` (normal return or exception edge)
    /// must be treated as a `table_target` so `thread_phi_cmp` neither appends
    /// an unmatched block param nor corrupts the `try_call` argument count.
    /// Regression for `literate-seal`/`literate-mls`/`literate-eval-gen` ICE
    /// at `remove_constant_phis.rs:299` (`edge.args.len() != dst_formals.len()`).
    #[test]
    fn phicmp_skips_try_call_target() {
        use cranelift_codegen::ir::{
            BlockArg, BlockCall, ExceptionTableData, ExceptionTableItem, ExtFuncData,
            ExternalName,
        };
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I8));
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let mut csig = Signature::new(CallConv::SystemV);
        csig.returns.push(AbiParam::new(types::I32));
        let sig_ref = func.import_signature(csig);
        let uname = func.declare_imported_user_function(
            cranelift_codegen::ir::UserExternalName::new(0, 1),
        );
        let callee = func.import_function(ExtFuncData {
            name: ExternalName::user(uname),
            signature: sig_ref,
            colocated: false,
            patchable: false,
        });
        let [entry, ascii, callb, lpad, join] = [(); 5].map(|_| func.dfg.make_block());
        for b in [entry, ascii, callb, lpad, join] {
            func.layout.append_block(b);
        }
        let b0 = func.dfg.append_block_param(entry, types::I8);
        let cp = func.dfg.append_block_param(join, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k128 = cur.ins().iconst(types::I8, -128);
        let is_ascii = cur.ins().icmp(IntCC::UnsignedLessThan, b0, k128);
        cur.ins().brif(is_ascii, ascii, &[], callb, &[]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(ascii);
        let ext = cur.ins().uextend(types::I32, b0);
        cur.ins().jump(join, &[ext.into()]);
        let normal = BlockCall::new(join, [BlockArg::TryCallRet(0)], &mut func.dfg.value_lists);
        let eh = BlockCall::new(lpad, [], &mut func.dfg.value_lists);
        let et = func.dfg.exception_tables.push(ExceptionTableData::new(
            sig_ref,
            normal,
            [ExceptionTableItem::Default(eh)],
        ));
        FuncCursor::new(&mut func).at_bottom(callb).ins().try_call(callee, &[], et);
        let mut cur = FuncCursor::new(&mut func).at_bottom(lpad);
        let neg1 = cur.ins().iconst(types::I32, -1);
        cur.ins().jump(join, &[neg1.into()]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(join);
        let k127 = cur.ins().iconst(types::I32, 127);
        let cmp = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, cp, k127);
        let ret = cur.ins().uextend(types::I32, cmp);
        cur.ins().return_(&[ret]);

        assert_eq!(thread_phi_cmp(&mut func), 0);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&func, &flags).unwrap();
    }
}
