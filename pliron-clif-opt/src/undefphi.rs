//! Block parameters whose incoming values are one value or undefined.
//!
//! The lowering has no `undef`: a variable read on a path with no write,
//! a promoted local restarted by a lifetime marker (`PLIRON_LTUNDEF`) and
//! LLVM `undef`/`poison` constants all become a plain `iconst 0`. A join
//! that merges a real value with such a zero is then a real merge, while
//! LLVM's `phi [v, undef]` folds to `v`. The common shape is a
//! `Result`/`Option` whose error path leaves the payload unwritten:
//! `usize::try_from(isize).unwrap_unchecked()` (memchr's `distance`) kept
//! `x >= 0 ? x : 0` in the hot loop, and loop-carried copies of the
//! unwritten payload went around the loop.
//!
//! `run` takes the lowering's list of those zeros and solves, per
//! parameter, the optimistic lattice `undef > one value > many` over its
//! incoming edge arguments (a parameter that is itself `many` contributes
//! itself; a cycle of parameters fed only undefined values stays
//! `undef`), with a worklist: each parameter is re-evaluated when one of
//! its argument parameters changes. A parameter that ends at one value
//! `v` whose definition dominates its block becomes an alias of `v`, and
//! its argument slot is stripped from every edge. Choosing `v` for the
//! undefined inputs is one of the values they may take. Parameters that
//! stay `undef` are left alone. Edges other than `jump`/`brif` make their
//! target's parameters `many`.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, BlockArg, Function, Inst, Opcode, Value, ValueDef};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum L {
    Undef,
    One(Value),
    Many,
}

fn meet(a: L, b: L) -> L {
    match (a, b) {
        (L::Undef, x) | (x, L::Undef) => x,
        (L::One(x), L::One(y)) if x == y => L::One(x),
        _ => L::Many,
    }
}

/// Returns the number of parameters removed.
pub fn run(func: &mut Function, undef: &[Value]) -> usize {
    let u: FxHashSet<Value> = undef.iter().map(|&v| func.dfg.resolve_aliases(v)).collect();
    if u.is_empty() {
        return 0;
    }
    let Some(entry) = func.layout.entry_block() else { return 0 };
    // Incoming arguments per parameter (`None`: not a plain value, or an
    // edge from something other than `jump`/`brif`).
    let mut inc: FxHashMap<Value, Vec<Option<Value>>> = FxHashMap::default();
    let mut bad: FxHashSet<Block> = FxHashSet::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let plain = matches!(func.dfg.insts[t].opcode(), Opcode::Jump | Opcode::Brif);
        for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
            let tgt = bc.block(&func.dfg.value_lists);
            if !plain {
                bad.insert(tgt);
                continue;
            }
            let params = func.dfg.block_params(tgt);
            for (k, a) in bc.args(&func.dfg.value_lists).enumerate() {
                let Some(&p) = params.get(k) else { continue };
                let v = match a {
                    BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                    _ => None,
                };
                inc.entry(p).or_default().push(v);
            }
        }
    }
    if !inc.keys().any(|_| true) {
        return 0;
    }
    let is_param = |func: &Function, v: Value| matches!(func.dfg.value_def(v), ValueDef::Param(..));
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    // `PLIRON_UNDEFPHI_HDR=1` also solves loop headers' parameters. By
    // default they stay opaque: an undefined zero entering a loop is its
    // start value, which later passes use (a counter or an index starting
    // at a known 0, a compare against it that folds); choosing the back
    // edge's value instead lost those (regex +0.6%, blind-sig's
    // `add_mul_vvw` got its bounds checks back: +26%).
    let hdr_ok = crate::env_is("PLIRON_UNDEFPHI_HDR", "1");
    let header = |b: Block| cfg.pred_iter(b).any(|pr| dt.block_dominates(b, pr.block));
    // `PLIRON_UNDEFPHI_LOOPS=1` also solves parameters of blocks inside
    // loops. By default only joins outside every loop are rewritten: in a
    // loop the undefined zero is often what the induction-variable passes
    // read as a start or an offset (blind-sig's `montgomery`: with a zip
    // state's undefined fields taken from the other edge, `ivptr`,
    // `ivdown` and `postinc` no longer fired and `add_mul_vvw` kept its
    // bounds checks, +26% executed instructions).
    let loops_ok = crate::env_is("PLIRON_UNDEFPHI_LOOPS", "1");
    let mut la = cranelift_codegen::loop_analysis::LoopAnalysis::new();
    if !loops_ok {
        la.compute(func, &cfg, &dt);
    }
    let in_loop = |b: Block| !loops_ok && la.innermost_loop(b).is_some();
    // State: every parameter with incoming edges starts optimistic.
    let mut st: FxHashMap<Value, L> = FxHashMap::default();
    let mut users: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
    let mut work: Vec<Value> = Vec::new();
    for b in func.layout.blocks() {
        let ok = b != entry && !bad.contains(&b) && (hdr_ok || !header(b)) && !in_loop(b);
        for &p in func.dfg.block_params(b) {
            let s = if ok && inc.contains_key(&p) { L::Undef } else { L::Many };
            st.insert(p, s);
            if s == L::Undef {
                work.push(p);
                for a in inc[&p].iter().flatten() {
                    if is_param(func, *a) {
                        users.entry(*a).or_default().push(p);
                    }
                }
            }
        }
    }
    let def_block = |func: &Function, v: Value| -> Option<Block> {
        match func.dfg.value_def(v) {
            ValueDef::Result(i, _) => func.layout.inst_block(i),
            ValueDef::Param(b, _) => Some(b),
            _ => None,
        }
    };
    // `v` holds the same value as a parameter of `b` on every path only
    // when `v` dominates `b`; an instruction of `b` itself does not (a
    // loop's back edge passing a value computed in the header): only
    // `b`'s other parameters do. A header parameter fed `undef` on entry
    // and `y` on the back edge is the previous iteration's `y`, not `y`:
    // it must stay opaque (`many`), or a join of it with the current `y`
    // would fold.
    let dominates = |func: &Function, v: Value, b: Block| -> bool {
        def_block(func, v).is_some_and(|db| {
            dt.block_dominates(db, b)
                && (db != b || matches!(func.dfg.value_def(v), ValueDef::Param(..)))
        })
    };
    let pblock = |func: &Function, p: Value| match func.dfg.value_def(p) {
        ValueDef::Param(b, _) => b,
        _ => unreachable!(),
    };
    // Each state change is a step down the lattice or a switch from
    // `One(v)` to `One(q)` after `q` fell to `many`; the budget only
    // guards against a bug.
    let mut budget = 16 * st.len() + 64;
    while let Some(p) = work.pop() {
        if budget == 0 {
            return 0;
        }
        budget -= 1;
        if st[&p] == L::Many {
            continue;
        }
        let mut s = L::Undef;
        for a in &inc[&p] {
            let c = match *a {
                None => L::Many,
                Some(a) if a == p => L::Undef,
                Some(a) if u.contains(&a) => L::Undef,
                Some(a) => match st.get(&a) {
                    Some(L::Undef) => L::Undef,
                    Some(L::One(v)) => L::One(*v),
                    Some(L::Many) => L::One(a),
                    None => L::One(a),
                },
            };
            s = meet(s, c);
            if s == L::Many {
                break;
            }
        }
        if let L::One(v) = s {
            if !dominates(func, v, pblock(func, p)) {
                s = L::Many;
            }
        }
        if s != st[&p] {
            st.insert(p, s);
            if let Some(us) = users.get(&p) {
                work.extend(us.iter().copied());
            }
        }
    }
    // A parameter whose value is stored keeps the zero: the store writes
    // bytes nobody reads either way, and a zero is the cheaper value to
    // write (`xzr`, merged zero stores; regex's `MaybeInst::fill` stored
    // the `goto` into an unused field of each variant: +8.7% executed
    // instructions). `PLIRON_UNDEFPHI_STORED=1` rewrites those too.
    let stored_ok = crate::env_is("PLIRON_UNDEFPHI_STORED", "1");
    let mut stored: FxHashSet<Value> = FxHashSet::default();
    if !stored_ok {
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                if let cranelift_codegen::ir::InstructionData::Store { args, .. } = func.dfg.insts[i] {
                    stored.insert(func.dfg.resolve_aliases(args[0]));
                }
            }
        }
        // Through edges: a parameter passed on to a parameter that is
        // stored is stored too (the variant fields of `fill` travel two
        // joins before their store).
        let mut wl: Vec<Value> = stored.iter().copied().filter(|&v| is_param(func, v)).collect();
        while let Some(q) = wl.pop() {
            if let Some(args) = inc.get(&q) {
                for &a in args.iter().flatten() {
                    if is_param(func, a) && stored.insert(a) {
                        wl.push(a);
                    }
                }
            }
        }
    }
    // (block, index, param, value), checked for dominance.
    let mut rm: Vec<(Block, usize, Value, Value)> = Vec::new();
    for b in func.layout.blocks() {
        for (k, &p) in func.dfg.block_params(b).iter().enumerate() {
            let Some(L::One(v)) = st.get(&p).copied() else { continue };
            if v == p || func.dfg.value_type(v) != func.dfg.value_type(p) || stored.contains(&p) {
                continue;
            }
            if !dominates(func, v, b) {
                continue;
            }
            rm.push((b, k, p, v));
        }
    }
    if rm.is_empty() {
        return 0;
    }
    let mut idx: FxHashMap<Block, Vec<usize>> = FxHashMap::default();
    for r in &rm {
        idx.entry(r.0).or_default().push(r.1);
    }
    for v in idx.values_mut() {
        v.sort_unstable_by(|a, b| b.cmp(a));
    }
    let mut seen: FxHashSet<Inst> = FxHashSet::default();
    for (&b, is) in &idx {
        seen.clear();
        for pred in cfg.pred_iter(b) {
            let t = pred.inst;
            if !seen.insert(t) {
                continue;
            }
            let dfg = &mut func.dfg;
            for bc in dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                if bc.block(&dfg.value_lists) != b {
                    continue;
                }
                for &i in is {
                    bc.remove(i, &mut dfg.value_lists);
                }
            }
        }
    }
    for &(_, _, p, v) in &rm {
        func.dfg.remove_block_param(p);
        func.dfg.change_to_alias(p, v);
    }
    rm.len()
}

/// Replace non-edge uses of `Opcode::Undef` and block parameters whose
/// incoming `jump`/`brif` arguments are all `Opcode::Undef` (or cycles of
/// such parameters) with zero constants, keeping `undef` strictly on
/// `jump`/`brif` destination block-arg edges so x64 `uninit_elide` still
/// drops edge moves while `egraph`/`dgvn` fold `band(undef, -256) | tag`
/// and release dead `undef` parameters.
///
/// Only touches scalar `I8|I16|I32|I64|F32|F64` values; returns the number
/// of operand uses replaced.
pub fn materialize_non_edge_undefs(func: &mut Function) -> usize {
    use cranelift_codegen::cursor::{Cursor as _, FuncCursor};
    use cranelift_codegen::ir::immediates::{Ieee32, Ieee64};
    use cranelift_codegen::ir::{types, InstBuilder as _, Type};

    let undef_vals: FxHashSet<Value> = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Undef)
        .map(|i| func.dfg.first_result(i))
        .collect();
    if undef_vals.is_empty() {
        return 0;
    }
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let is_scalar = |ty: Type| {
        matches!(
            ty,
            types::I8 | types::I16 | types::I32 | types::I64 | types::F32 | types::F64
        )
    };
    let is_param = |func: &Function, v: Value| matches!(func.dfg.value_def(v), ValueDef::Param(..));

    // Greatest fixed point: a block param stays in `undef_set` iff every
    // incoming edge is from `jump`/`brif` and passes a value in `undef_set`
    // (or the param itself).
    let mut bad: FxHashSet<Block> = FxHashSet::default();
    let mut inc: FxHashMap<Value, Vec<Option<Value>>> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let plain = matches!(func.dfg.insts[t].opcode(), Opcode::Jump | Opcode::Brif);
        for bc in func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            let tgt = bc.block(&func.dfg.value_lists);
            if !plain {
                bad.insert(tgt);
                continue;
            }
            let params = func.dfg.block_params(tgt);
            for (k, a) in bc.args(&func.dfg.value_lists).enumerate() {
                let Some(&p) = params.get(k) else {
                    continue;
                };
                let v = match a {
                    BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                    _ => None,
                };
                inc.entry(p).or_default().push(v);
            }
        }
    }

    let mut undef_set: FxHashSet<Value> = undef_vals;
    let mut users: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
    let mut work: Vec<Value> = Vec::new();
    for b in func.layout.blocks() {
        if b == entry || bad.contains(&b) {
            continue;
        }
        for &p in func.dfg.block_params(b) {
            let Some(args) = inc.get(&p) else {
                continue;
            };
            if args.is_empty() || !is_scalar(func.dfg.value_type(p)) {
                continue;
            }
            if args.iter().any(|a| a.is_none()) {
                continue;
            }
            undef_set.insert(p);
            work.push(p);
            for &a in args.iter().flatten() {
                if a != p && is_param(func, a) {
                    users.entry(a).or_default().push(p);
                }
            }
        }
    }
    while let Some(p) = work.pop() {
        if !undef_set.contains(&p) {
            continue;
        }
        let all_u = inc[&p].iter().all(|a| match *a {
            Some(v) => v == p || undef_set.contains(&v),
            None => false,
        });
        if !all_u {
            undef_set.remove(&p);
            if let Some(us) = users.get(&p) {
                work.extend(us.iter().copied());
            }
        }
    }

    let mut zero_of: FxHashMap<(Block, Type), Value> = FxHashMap::default();
    let mut replaced = 0usize;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for i in insts {
            let op = func.dfg.insts[i].opcode();
            if !matches!(op, Opcode::Jump | Opcode::Brif) {
                let mut to_repl: Vec<Value> = Vec::new();
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let vr = func.dfg.resolve_aliases(v);
                            if undef_set.contains(&vr) && is_scalar(func.dfg.value_type(vr)) {
                                to_repl.push(vr);
                            }
                        }
                    }
                }
                if !to_repl.is_empty() {
                    let mut map: FxHashMap<Value, Value> = FxHashMap::default();
                    for vr in to_repl {
                        if map.contains_key(&vr) {
                            continue;
                        }
                        let ty = func.dfg.value_type(vr);
                        let z = *zero_of.entry((b, ty)).or_insert_with(|| {
                            let mut pos = FuncCursor::new(func).at_inst(i);
                            if ty == types::F32 {
                                pos.ins().f32const(Ieee32::with_bits(0))
                            } else if ty == types::F64 {
                                pos.ins().f64const(Ieee64::with_bits(0))
                            } else {
                                pos.ins().iconst(ty, 0)
                            }
                        });
                        map.insert(vr, z);
                    }
                    let mut full_map: FxHashMap<Value, Value> = FxHashMap::default();
                    for bc in func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    {
                        for a in bc.args(&func.dfg.value_lists) {
                            if let BlockArg::Value(v) = a {
                                let vr = func.dfg.resolve_aliases(v);
                                if let Some(&z) = map.get(&vr) {
                                    full_map.insert(v, z);
                                }
                            }
                        }
                    }
                    let dfg = &mut func.dfg;
                    for bc in dfg.insts[i].branch_destination_mut(
                        &mut dfg.jump_tables,
                        &mut dfg.exception_tables,
                    ) {
                        let mut new_args: Vec<BlockArg> = Vec::new();
                        let mut chg = false;
                        for a in bc.args(&dfg.value_lists) {
                            if let BlockArg::Value(v) = a
                                && let Some(&z) = full_map.get(&v)
                            {
                                new_args.push(BlockArg::Value(z));
                                chg = true;
                                replaced += 1;
                                continue;
                            }
                            new_args.push(a);
                        }
                        if chg {
                            bc.clear(&mut dfg.value_lists);
                            bc.extend(new_args, &mut dfg.value_lists);
                        }
                    }
                }
            }
            // Plain value operands never include `BlockCall` args, so
            // `brif`'s condition operand is covered while edge args stay.
            let nargs = func.dfg.inst_args(i).len();
            let hits: Vec<(usize, Type)> = func.dfg.inst_args(i)[..nargs]
                .iter()
                .enumerate()
                .filter_map(|(ai, &v)| {
                    let vr = func.dfg.resolve_aliases(v);
                    let ty = func.dfg.value_type(vr);
                    (undef_set.contains(&vr) && is_scalar(ty)).then_some((ai, ty))
                })
                .collect();
            for (ai, ty) in hits {
                let z = *zero_of.entry((b, ty)).or_insert_with(|| {
                    let mut pos = FuncCursor::new(func).at_inst(i);
                    if ty == types::F32 {
                        pos.ins().f32const(Ieee32::with_bits(0))
                    } else if ty == types::F64 {
                        pos.ins().f64const(Ieee64::with_bits(0))
                    } else {
                        pos.ins().iconst(ty, 0)
                    }
                });
                func.dfg.inst_args_mut(i)[ai] = z;
                replaced += 1;
            }
        }
    }
    replaced
}
