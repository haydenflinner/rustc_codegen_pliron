//! Treeification: placing some values "under" others if only used
//! once, to generate more AST-like Wasm code.

use crate::cfg::CFGInfo;
use crate::entity::EntityRef;
use crate::ir::{Block, FunctionBody, Value, ValueDef};
use crate::Operator;
use fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::convert::TryFrom;

/// One "argument slot" of an operator defining a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValueArg(Value, u16);

impl ValueArg {
    /// PLIRON: the value whose arg slot this is — needed by
    /// localify's steal analysis to walk a treeified chain to its
    /// consuming root.
    pub fn root_value(&self) -> Value {
        self.0
    }
}

#[derive(Clone, Debug)]
pub struct Trees {
    /// Is a value placed "under" the given arg slot of the given
    /// other value?
    pub owner: HashMap<Value, ValueArg>,
    /// For a given value that is defined by an operator, which
    /// Values, if any, live at each slot?
    pub owned: HashMap<ValueArg, Value>,
    /// Values that are regenerated every time they are used.
    pub remat: HashSet<Value>,
}

fn is_remat(op: &Operator) -> bool {
    // Only ops with no args can be always-rematerialized.
    match op {
        Operator::I32Const { .. }
        | Operator::I64Const { .. }
        | Operator::F32Const { .. }
        | Operator::F64Const { .. } => true,
        _ => false,
    }
}

/// PLIRON: unary ops cheap enough that rematting ≤2 uses beats a local.
fn is_cheap_unary(op: &Operator) -> bool {
    matches!(
        op,
        Operator::I32Eqz
            | Operator::I64Eqz
            | Operator::I32WrapI64
            | Operator::I64ExtendI32U
            | Operator::I64ExtendI32S
            | Operator::I32Extend8S
            | Operator::I32Extend16S
            | Operator::I64Extend8S
            | Operator::I64Extend16S
            | Operator::I64Extend32S
            | Operator::I32Clz
            | Operator::I32Ctz
            | Operator::I32Popcnt
            | Operator::I64Clz
            | Operator::I64Ctz
            | Operator::I64Popcnt
    )
}


impl Trees {
    pub fn compute(body: &FunctionBody, cfg: &CFGInfo) -> Trees {
        let mut owner = HashMap::default();
        let mut owned = HashMap::default();
        let mut remat = HashSet::default();
        let mut multi_use = HashSet::default();
        // PLIRON: values rematerialized at their one use, an edge or
        // terminator argument (emitted exactly once, at the terminator).
        let mut remat_once: HashSet<Value> = HashSet::default();
        // PLIRON: read once per pass.
        let loads_ok = !std::env::var_os("PLIRON_WTREELOAD").is_some_and(|v| v == "0");
        // PLIRON: `PLIRON_WTREE_EFFECT` (default on since 2026-12-22,
        // `=0` off): any single-result op (a call, a division,
        // `global.get`, `memory.size`) may sit in its consumer's tree
        // too, when only pure ops lie between it and the root
        // (`validate_load_sinks`). Without it a call result used once by
        // the next instruction took a `local.set` and a `local.get`.
        let effects_ok = !std::env::var_os("PLIRON_WTREE_EFFECT").is_some_and(|v| v == "0");
        // PLIRON: keep a tree from pulling a def into a loop it sits
        // outside of — a single-use invariant licm hoisted would otherwise
        // be re-emitted at its in-loop use. `PLIRON_WTREE_LOOP=0` off.
        let nest = (!std::env::var_os("PLIRON_WTREE_LOOP").is_some_and(|v| v == "0"))
            .then(|| LoopNest::compute(cfg));

        for (block, block_def) in body.blocks.entries() {
            for &value in &block_def.insts {
                match &body.values[value] {
                    &ValueDef::Operator(op, args, _) => {
                        // Ignore operators with invalid args: these must
                        // always be unreachable.
                        if body.arg_pool[args].iter().any(|arg| arg.is_invalid()) {
                            continue;
                        }
                        // If this is an always-rematerialized operator,
                        // mark it as such and continue.
                        if is_remat(&op) {
                            remat.insert(value);
                            continue;
                        }

                        // For each of the args, if the value is produced
                        // by a single-output op and is movable, and is
                        // not already recorded in `multi_use`, place it
                        // in the arg slot. Otherwise if owned already
                        // somewhere else, undo that and put in
                        // `multi_use`.
                        for (i, &arg) in body.arg_pool[args].iter().enumerate() {
                            let arg = body.resolve_alias(arg);
                            if multi_use.contains(&arg) {
                                continue;
                            } else if let Some(old_owner) = owner.remove(&arg) {
                                owned.remove(&old_owner);
                                multi_use.insert(arg);
                            } else if Self::is_movable(body, arg, loads_ok, effects_ok) {
                                // A use this tree can't serve still counts:
                                // `multi_use` stops a later use owning it.
                                if nest
                                    .as_ref()
                                    .is_some_and(|n| !n.encloses(cfg.def_block[arg], block))
                                {
                                    multi_use.insert(arg);
                                    continue;
                                }
                                let pos = u16::try_from(i).unwrap();
                                let value_arg = ValueArg(value, pos);
                                owner.insert(arg, value_arg);
                                owned.insert(value_arg, arg);
                            }
                        }
                    }
                    &ValueDef::PickOutput(..) => {
                        // Can ignore use: multi-arity values are never treeified.
                    }
                    &ValueDef::BlockParam(..)
                    | &ValueDef::Alias(..)
                    | &ValueDef::Placeholder(..)
                    | &ValueDef::None => {}
                }
            }
        }
        for block in body.blocks.values() {
            block.terminator.visit_uses(|u| {
                let u = body.resolve_alias(u);
                if let Some(old_owner) = owner.remove(&u) {
                    owned.remove(&old_owner);
                }
            });
        }

        // PLIRON: pure values used *only* as terminator/edge args
        // (ownership was purged above) rematerialize at each edge
        // instead of `local.set` + `local.get`s — LLVM's shape for
        // throwaway arithmetic on branches. Inst-uses keep the local.
        // `PLIRON_WTREEREMAT=0` disables.
        if !std::env::var_os("PLIRON_WTREEREMAT").is_some_and(|v| v == "0") {
            let mut inst_uses = vec![0u32; body.values.len()];
            let mut term_uses = vec![0u32; body.values.len()];
            // PLIRON: values passed to a target of a conditional branch
            // (`CondBr`/`Select` target args, not the condition). A remat
            // there turns an arm that only moves values — which an
            // engine compiles as a branch straight to the join — into an
            // arm with code and a jump of its own (tokenize's ASCII arm,
            // `next = p + 1`: V8 `tbnz; add; b join` instead of `tbz
            // join`). Such a value stays where the pipeline placed it;
            // `PLIRON_WTREEREMAT_CONDARG=1` remats it again. An edge
            // that leaves a loop of the branch block still remats: there
            // the edge is the cheaper place (matmul's `i + 1` and row
            // step, used only once the inner loop is done, would run on
            // every inner trip). Back edges remat too.
            let keep_condarg =
                !std::env::var_os("PLIRON_WTREEREMAT_CONDARG").is_some_and(|v| v == "1");
            let cond_nest = keep_condarg.then(|| LoopNest::compute(cfg));
            let mut cond_arg = vec![false; body.values.len()];
            for (src, block) in body.blocks.entries() {
                for &iv in &block.insts {
                    if let &ValueDef::Operator(_, args, _) = &body.values[iv] {
                        for &a in &body.arg_pool[args] {
                            let a = body.resolve_alias(a);
                            if let Some(slot) = inst_uses.get_mut(a.index()) {
                                *slot = slot.saturating_add(1);
                            }
                        }
                    }
                }
                block.terminator.visit_uses(|u| {
                    let u = body.resolve_alias(u);
                    if let Some(slot) = term_uses.get_mut(u.index()) {
                        *slot = slot.saturating_add(1);
                    }
                });
                if let Some(nest) = &cond_nest {
                    let mut mark = |t: &crate::ir::BlockTarget| {
                        // Loop exits and back edges keep the remat (the
                        // latch's `i + 1` on the back edge measured 2%
                        // better on matmul than ahead of the test).
                        if !nest.encloses(t.block, src) || cfg.dominates(t.block, src) {
                            return;
                        }
                        for &a in &t.args {
                            let a = body.resolve_alias(a);
                            if let Some(slot) = cond_arg.get_mut(a.index()) {
                                *slot = true;
                            }
                        }
                    };
                    match &block.terminator {
                        crate::ir::Terminator::CondBr { if_true, if_false, .. } => {
                            mark(if_true);
                            mark(if_false);
                        }
                        crate::ir::Terminator::Select { targets, default, .. } => {
                            targets.iter().for_each(&mut mark);
                            mark(default);
                        }
                        _ => {}
                    }
                }
            }
            let unary_ok = !std::env::var_os("PLIRON_WTREEREMAT_UNARY")
                .is_some_and(|x| x == "0");
            for (v, def) in body.values.entries() {
                if remat.contains(&v) || owner.contains_key(&v) {
                    continue;
                }
                let iu = inst_uses.get(v.index()).copied().unwrap_or(0);
                let tu = term_uses.get(v.index()).copied().unwrap_or(0);
                let total = iu.saturating_add(tu);
                let &ValueDef::Operator(op, _, tys) = def else {
                    continue;
                };
                if tys.len() != 1 || !op.is_pure() || total == 0 {
                    continue;
                }
                // Single edge-only use: remat, unless it is an arm's
                // argument (see `keep_condarg`).
                if iu == 0 && tu == 1 {
                    if !cond_arg[v.index()] {
                        remat.insert(v);
                        remat_once.insert(v);
                    }
                    continue;
                }
                // Cheap unary, ≤2 uses total.
                if total <= 2 && unary_ok && is_cheap_unary(&op) {
                    remat.insert(v);
                }
            }
        }

        // PLIRON: validate load sinking. `is_movable` admits loads so a
        // single-use load can sit inside its consumer's operand tree,
        // emitting at the ultimate root's position instead of a
        // `local.set`/`local.get` round trip — the shape LLVM's wasm
        // backend produces. That moves the load later in program
        // order, so it is sound only when every inst strictly between
        // the def and the consuming root is pure or another load:
        // pure ops neither observe nor clobber memory (and cannot
        // trap, so they cannot change which trap fires first), and
        // reordering wasm loads is unobservable (loads don't write;
        // OOB traps are indistinguishable). Stores, calls, fences,
        // divides, and any other effect block the sink. The root must
        // also be in the def's own block: sinking onto a successor's
        // path would execute the load on edges that never reached it.
        if loads_ok || effects_ok {
            Self::validate_load_sinks(
                body,
                &mut owner,
                &mut owned,
                &remat,
                effects_ok.then_some(&remat_once),
            );
        }

        Trees {
            owner,
            owned,
            remat,
        }
    }

    /// PLIRON: drop owned loads whose consumer tree would emit them in
    /// a different block or past an effectful inst.
    ///
    /// PLIRON: a load is also dropped from a tree that is rematerialized
    /// (`remat`). Such a tree is emitted again at every use, not once at
    /// its root's position, so the position check below says nothing
    /// about where the load runs: `x = wrap(load slot); slot = f(x);
    /// y = x - ..` re-read the slot after the store for the second use
    /// (itoa's `divmod100(remain as u32)` in unoptimized code printed 99
    /// as "00"; the optimizer normally forwards such loads away first).
    fn validate_load_sinks(
        body: &FunctionBody,
        owner: &mut HashMap<Value, ValueArg>,
        owned: &mut HashMap<ValueArg, Value>,
        remat: &HashSet<Value>,
        remat_once: Option<&HashSet<Value>>,
    ) {
        // Every owned value that is not pure is checked: a load may pass
        // pure ops and other loads, anything else (a call, a division,
        // `global.get`) pure ops only.
        let is_load = |v: Value| match &body.values[v] {
            &ValueDef::Operator(op, _, _) => !op.is_pure(),
            _ => false,
        };
        let is_real_load = |v: Value| match &body.values[v] {
            &ValueDef::Operator(op, _, _) => op.is_load(),
            _ => false,
        };
        // Owned loads grouped by def block; each block's check uses a
        // prefix count of non-(pure|load) insts so the between-query
        // is O(1) per load.
        let mut per_block: HashMap<crate::ir::Block, Vec<Value>> = HashMap::default();
        let mut orphan = Vec::new();
        for &v in owner.keys() {
            if !is_load(v) {
                continue;
            }
            let db = body.value_blocks[v];
            if db.is_valid() {
                per_block.entry(db).or_default().push(v);
            } else {
                orphan.push(v);
            }
        }
        for v in orphan {
            let slot = owner.remove(&v).unwrap();
            owned.remove(&slot);
        }
        for (db, vs) in per_block {
            // Ultimate (un-owned) root of each owned load, with its
            // inst position. Roots outside `db` fail.
            let insts = &body.blocks[db].insts;
            let mut pos = HashMap::default();
            for (i, &iv) in insts.iter().enumerate() {
                pos.insert(iv, i);
            }
            // bad[i] = count of non-(pure|load) insts in insts[..i);
            // impure[i] = count of non-pure insts (loads too).
            let mut bad = Vec::with_capacity(insts.len() + 1);
            let mut impure = Vec::with_capacity(insts.len() + 1);
            bad.push(0usize);
            impure.push(0usize);
            for &iv in insts.iter() {
                let (b, m) = match &body.values[iv] {
                    &ValueDef::Operator(op, _, _) if op.is_pure() => (0, 0),
                    &ValueDef::Operator(op, _, _) if op.is_load() => (0, 1),
                    _ => (1, 1),
                };
                bad.push(bad.last().unwrap() + b);
                impure.push(impure.last().unwrap() + m);
            }
            // Roots emitted once at this block's `return`/`br`.
            let mut once_at_end: HashSet<Value> = HashSet::default();
            if let Some(once) = remat_once {
                match &body.blocks[db].terminator {
                    crate::ir::Terminator::Return { values } => {
                        for &u in values {
                            let u = body.resolve_alias(u);
                            if once.contains(&u) {
                                once_at_end.insert(u);
                            }
                        }
                    }
                    crate::ir::Terminator::Br { target } => {
                        for &u in &target.args {
                            let u = body.resolve_alias(u);
                            if once.contains(&u) {
                                once_at_end.insert(u);
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut unown = Vec::new();
            for v in vs {
                // Walk the owner chain to the emitting root.
                let mut root = owner[&v].0;
                let mut rematted = remat.contains(&root);
                for _ in 0..64 {
                    match owner.get(&root) {
                        Some(&va) => {
                            root = va.0;
                            rematted |= remat.contains(&root);
                        }
                        None => break,
                    }
                }
                // (A chain longer than the walk has an unknown root.)
                if owner.contains_key(&root) {
                    unown.push(v);
                    continue;
                }
                // PLIRON: under `PLIRON_WTREE_EFFECT` a tree whose root
                // is rematerialized at its one use, an argument of this
                // block's own `return` or `br` (no condition is evaluated
                // there), runs once, at the end of the block: its
                // position is `insts.len()`. Intermediate nodes are never
                // rematted (`remat` skips owned values).
                let at_end = rematted && once_at_end.contains(&root) && pos.contains_key(&root);
                if rematted && !at_end {
                    unown.push(v);
                    continue;
                }
                let q_end = at_end.then_some(insts.len());
                let (Some(&p), Some(q)) = (pos.get(&v), q_end.or_else(|| pos.get(&root).copied())) else {
                    unown.push(v);
                    continue;
                };
                let blocked = if is_real_load(v) {
                    bad[q] - bad[p + 1]
                } else {
                    impure[q] - impure[p + 1]
                };
                if p >= q || blocked != 0 {
                    unown.push(v);
                }
            }
            for v in unown {
                let slot = owner.remove(&v).unwrap();
                owned.remove(&slot);
            }
        }
    }

    fn is_single_output_op(body: &FunctionBody, value: Value) -> Option<Operator> {
        match &body.values[value] {
            &ValueDef::Operator(op, _, ref tys) if tys.len() == 1 => Some(op),
            _ => None,
        }
    }

    fn is_movable(body: &FunctionBody, value: Value, loads_ok: bool, effects_ok: bool) -> bool {
        Self::is_single_output_op(body, value)
            // PLIRON: loads (and, under `PLIRON_WTREE_EFFECT`, every
            // other single-result op) are tentatively movable; unsafe
            // sinks are reverted by `validate_load_sinks`.
            .map(|op| op.is_pure() || (loads_ok && op.is_load()) || effects_ok)
            .unwrap_or(false)
    }
}

/// PLIRON: natural-loop membership per block — the ids of every loop
/// containing it (headers included).
struct LoopNest {
    loops: Vec<smallvec::SmallVec<[u32; 4]>>,
}

impl LoopNest {
    fn compute(cfg: &CFGInfo) -> LoopNest {
        let mut loops: Vec<smallvec::SmallVec<[u32; 4]>> = Vec::new();
        let mut stamp: Vec<u32> = Vec::new();
        let mut work: Vec<Block> = Vec::new();
        let mut id = 0u32;
        for &h in cfg.rpo.values() {
            let latches: smallvec::SmallVec<[Block; 2]> = cfg.preds[h]
                .iter()
                .copied()
                .filter(|&p| cfg.rpo_pos[p].is_some() && cfg.dominates(h, p))
                .collect();
            if latches.is_empty() {
                continue;
            }
            id += 1;
            let mark = |b: Block, loops: &mut Vec<smallvec::SmallVec<[u32; 4]>>, stamp: &mut Vec<u32>| {
                let i = b.index();
                if i >= stamp.len() {
                    stamp.resize(i + 1, 0);
                    loops.resize(i + 1, Default::default());
                }
                if stamp[i] == id {
                    return false;
                }
                stamp[i] = id;
                loops[i].push(id);
                true
            };
            mark(h, &mut loops, &mut stamp);
            work.extend(latches);
            while let Some(b) = work.pop() {
                if mark(b, &mut loops, &mut stamp) {
                    work.extend(
                        cfg.preds[b]
                            .iter()
                            .copied()
                            .filter(|&p| cfg.rpo_pos[p].is_some()),
                    );
                }
            }
        }
        LoopNest { loops }
    }

    /// Every loop containing `u` also contains `d`.
    fn encloses(&self, d: Block, u: Block) -> bool {
        let get = |b: Block| self.loops.get(b.index()).map_or(&[][..], |v| &v[..]);
        let dl = get(d);
        get(u).iter().all(|l| dl.contains(l))
    }
}
