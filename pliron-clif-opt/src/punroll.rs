//! Partial unrolling of latch-tested counted loops (`PLIRON_PUNROLL`).
//!
//! `bcheck` versioning (and plain `for i in 0..n` loops) leaves a fast path
//! that still pays one compare+branch per element; LLVM instead emits K body
//! copies per iteration and tests once. Loops here have the rotated shape
//!
//! ```text
//! h(p0..pn):          # header: entry edge(s) + latch backedge
//!     ...             # h may itself be the latch
//!     jump b1(...)
//! b1: ...
//!     brif (a cc bound) -> h(next..) | exit(..)
//! ```
//!
//! with `a` affine in a header param stepping by a positive constant
//! (`a = iv + d`, backedge `iv' = iv + s`, `s` const > 0) and `bound`
//! loop-invariant. The body must be a *linear chain* — every non-latch block
//! ends in an unconditional `jump` — so no mid-group exit can fire: when the
//! group runs, copies 0..K-2's continue tests are all implied by the guard.
//!
//! ```text
//! hu(p0..pn):
//!     ok1 = (a0 cc bound)                     # body1's precondition;
//!                                             # also forces rem >= 0
//!     ok2 = (bound - a0) ucmp (K-2)*s         # computed wide so it can't wrap
//!     brif ok1 & ok2 -> ub0(p0..pn) | h(p0..pn)
//! ub[k][i]:           # copy k of chain block i
//!     latch k<K-1:  jump ub[k+1][0](cont args)     # continue test elided
//!     latch k==K-1: brif c' -> hu(cont args) | exit(exit args)
//! ```
//!
//! Rotated while-loops (`bcheck` fast clones: `h: brif (a cc bound) ->
//! body | exit; body..: jump h`) unroll the same way — h's own brif is
//! the counting test, so the guard covers copies 0..K-2's entry tests
//! verbatim (entry test of copy kk is `a0 + kk*s`, the same budget the
//! do-while guard proves); the last copy keeps the test (`brif c' ->
//! copy-body | exit`) and the chain's `jump h` becomes `jump hu`.
//!
//! The original loop is untouched: it handles the `< K` tail, plus the
//! a0-fails entry with the same one-iteration semantics the rotation had.
//! Copy order is preserved, so ordered accumulators (`fadd` chains, memory
//! order) are unaffected.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::instructions::InstructionMapper;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Constant, DynamicStackSlot, ExceptionTable, FuncRef, Function,
    GlobalValue, Immediate, Inst, InstBuilder, InstructionData, JumpTable, Opcode, SigRef,
    StackSlot, Type, Value, ValueList, types,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use rustc_hash::{FxHashMap, FxHashSet};

/// Successful unroll/jam/peel transforms per function
/// (`PLIRON_PUNROLL_MAX=N` overrides).
const MAX_LOOPS: usize = 8;
const MAX_CHAIN: usize = 4;
/// Non-terminator instructions along the whole chain, summed.
const MAX_BODY: usize = 24;
const UNROLL: i64 = 8;
const UNROLL_BIG: i64 = 4;
/// Unroll-and-jam width: J copies of the outer body fused into one inner
/// loop (J independent reduction chains).
const JAM: usize = 4;
/// Inner-chain non-terminator insts eligible for jamming.
const MAX_JAM_BODY: usize = 16;

fn debug() -> bool {
    pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::punroll", tracing::Level::DEBUG)
}

struct Vm<'a> {
    func: &'a mut Function,
    vmap: &'a FxHashMap<Value, Value>,
    bmap: &'a FxHashMap<Block, Block>,
}

impl Vm<'_> {
    fn mv(&self, v: Value) -> Value {
        let v = self.func.dfg.resolve_aliases(v);
        self.vmap.get(&v).copied().unwrap_or(v)
    }
    fn mb(&self, b: Block) -> Block {
        self.bmap.get(&b).copied().unwrap_or(b)
    }
}

impl InstructionMapper for Vm<'_> {
    fn map_value(&mut self, v: Value) -> Value {
        self.mv(v)
    }
    fn map_value_list(&mut self, value_list: ValueList) -> ValueList {
        let mut out = ValueList::new();
        let vals: Vec<Value> = value_list.as_slice(&self.func.dfg.value_lists).to_vec();
        for v in vals {
            out.push(self.mv(v), &mut self.func.dfg.value_lists);
        }
        out
    }
    fn map_global_value(&mut self, gv: GlobalValue) -> GlobalValue {
        gv
    }
    fn map_jump_table(&mut self, jt: JumpTable) -> JumpTable {
        jt
    }
    fn map_exception_table(&mut self, et: ExceptionTable) -> ExceptionTable {
        et
    }
    fn map_block_call(&mut self, bc: BlockCall) -> BlockCall {
        let blk = self.mb(bc.block(&self.func.dfg.value_lists));
        let args: Vec<BlockArg> = bc
            .args(&self.func.dfg.value_lists)
            .map(|a| match a {
                BlockArg::Value(v) => BlockArg::Value(self.mv(v)),
                a => a,
            })
            .collect();
        BlockCall::new(blk, args.iter().copied(), &mut self.func.dfg.value_lists)
    }
    fn map_block(&mut self, b: Block) -> Block {
        self.mb(b)
    }
    fn map_func_ref(&mut self, r: FuncRef) -> FuncRef {
        r
    }
    fn map_sig_ref(&mut self, r: SigRef) -> SigRef {
        r
    }
    fn map_stack_slot(&mut self, s: StackSlot) -> StackSlot {
        s
    }
    fn map_dynamic_stack_slot(&mut self, s: DynamicStackSlot) -> DynamicStackSlot {
        s
    }
    fn map_constant(&mut self, c: Constant) -> Constant {
        c
    }
    fn map_immediate(&mut self, i: Immediate) -> Immediate {
        i
    }
}

/// Reverse-postorder over the dominance cone rooted at `root`, restricted to
/// `cset` (blocks reachable from `root` through `cset` members only).
fn cone_rpo(func: &Function, root: Block, cset: &FxHashSet<Block>) -> Vec<Block> {
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    let mut order: Vec<Block> = Vec::new();
    let mut stack: Vec<(Block, bool)> = vec![(root, false)];
    while let Some((b, ex)) = stack.pop() {
        if ex {
            order.push(b);
            continue;
        }
        if !seen.insert(b) {
            continue;
        }
        stack.push((b, true));
        for i in func.layout.block_insts(b) {
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let t = bc.block(&func.dfg.value_lists);
                if cset.contains(&t) && !seen.contains(&t) {
                    stack.push((t, false));
                }
            }
        }
    }
    order.reverse();
    order
}

/// Clone `corder` blocks' instructions into their `cmap` images, threading
/// values through `xmap` (already seeded with param/lval bindings; clone
/// results are added as they are emitted).
fn emit_cone_clone(
    func: &mut Function,
    corder: &[Block],
    cmap: &FxHashMap<Block, Block>,
    xmap: &mut FxHashMap<Value, Value>,
) {
    for &b in corder {
        let nb = cmap[&b];
        for (j, &sp) in func.dfg.block_params(b).to_vec().iter().enumerate() {
            xmap.insert(sp, func.dfg.block_params(nb)[j]);
        }
        for ii in func.layout.block_insts(b).collect::<Vec<_>>() {
            let src = func.dfg.insts[ii];
            let data = {
                let mut m = Vm {
                    func,
                    vmap: xmap,
                    bmap: cmap,
                };
                src.map(&mut m)
            };
            let ni = func.dfg.make_inst(data);
            let ctv = func.dfg.ctrl_typevar(ii);
            func.set_srcloc(ni, func.srcloc(ii));
            func.dfg.make_inst_results(ni, ctv);
            func.layout.append_inst(ni, nb);
            for (&o, &nv) in func
                .dfg
                .inst_results(ii)
                .iter()
                .zip(func.dfg.inst_results(ni).iter())
            {
                xmap.insert(func.dfg.resolve_aliases(o), nv);
            }
        }
    }
}

pub(crate) fn iconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    if let InstructionData::UnaryImm {
        opcode: Opcode::Iconst,
        imm,
    } = func.dfg.insts[i]
    {
        Some(imm.bits())
    } else {
        None
    }
}

pub(crate) fn param_idx(func: &Function, h: Block, v: Value) -> Option<usize> {
    let v = func.dfg.resolve_aliases(v);
    if let cranelift_codegen::ir::ValueDef::Param(b, i) = func.dfg.value_def(v)
        && b == h
    {
        return Some(i);
    }
    None
}

/// Match `(p + base) + d` or `base + (p + d)` where `base` is
/// loop-invariant (dominates every entry edge of `h`). Used when `cparm`
/// dropped a stepped pointer param in favor of its 0-based counter.
fn affine_with_inv(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    a: Value,
) -> Option<(usize, i64, Value)> {
    let is_inv = |v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        if let Some(bi) = func.dfg.value_def(v).inst() {
            let Some(bb) = func.layout.inst_block(bi) else {
                return false;
            };
            if body.contains(&bb) {
                return false;
            }
            cfg.pred_iter(h)
                .filter(|p| !body.contains(&p.block))
                .all(|p| dt.try_dominates(bi, p.inst, &func.layout))
        } else {
            matches!(
                func.dfg.value_def(v),
                cranelift_codegen::ir::ValueDef::Param(bb, _)
                    if bb != h && dt.try_dominates(bb, h, &func.layout)
            )
        }
    };
    let av = func.dfg.resolve_aliases(a);
    let ai = func.dfg.value_def(av).inst()?;
    let InstructionData::Binary { opcode: Opcode::Iadd, args: [l, r] } = func.dfg.insts[ai] else {
        return None;
    };
    let try_pair = |x: Value, y: Value| -> Option<(usize, i64, Value)> {
        let xv = func.dfg.resolve_aliases(x);
        let yv = func.dfg.resolve_aliases(y);
        if let Some(k) = iconst(func, yv)
            && let Some(xi) = func.dfg.value_def(xv).inst()
            && let InstructionData::Binary { opcode: Opcode::Iadd, args: [xl, xr] } =
                func.dfg.insts[xi]
        {
            for (pa, bv) in [(xl, xr), (xr, xl)] {
                let bv = func.dfg.resolve_aliases(bv);
                if is_inv(bv)
                    && let Some((pidx, d0)) = resolve_affine(func, cfg, h, body, pa, 16)
                {
                    return Some((pidx, d0.wrapping_add(k), bv));
                }
            }
        }
        if is_inv(yv)
            && let Some((pidx, d0)) = resolve_affine(func, cfg, h, body, xv, 16)
        {
            return Some((pidx, d0, yv));
        }
        None
    };
    try_pair(l, r).or_else(|| try_pair(r, l))
}

/// `v` as `param[h][i] + d` (d = 0 for a bare param).
fn affine_param(func: &Function, h: Block, v: Value) -> Option<(usize, i64)> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(i) = param_idx(func, h, v) {
        return Some((i, 0));
    }
    let i = func.dfg.value_def(v).inst()?;
    if let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args,
    } = func.dfg.insts[i]
    {
        for (x, c) in [(args[0], args[1]), (args[1], args[0])] {
            if let Some(idx) = param_idx(func, h, x)
                && let Some(k) = iconst(func, c)
            {
                return Some((idx, k));
            }
        }
    }
    None
}

/// The counted continue-test: `a cc bound` where `a` is `p + d`, `p` a header
/// param stepping `+s` along the backedge, `bound` loop-invariant. `bound`
/// is either a plain value usable anywhere the header is reachable or a
/// header param index (`bpidx`) passed back unchanged on the backedge.
pub(crate) struct Cnt {
    pub(crate) pidx: usize,
    pub(crate) d: i64,
    pub(crate) step: i64,
    pub(crate) bound: Value,
    pub(crate) bpidx: Option<usize>,
    pub(crate) le: bool,
    pub(crate) signed: bool,
    /// Exit-on-`a == bound` (a `!=` continue test): the guard's strict
    /// `a_{K-2} < bound` check is the same — a monotone counter that
    /// hasn't reached `bound` can't equal it.
    pub(crate) eq: bool,
    /// Optional loop-invariant base added to `p + d` in `eq` tests
    /// (`(p + base + d) != bound`, `PLIRON_PUNROLL_BASEINV=1`). When
    /// `cparm` drops a stepped pointer in favor of its 0-based counter,
    /// the latch compare arrives in this form.
    pub(crate) base: Option<Value>,
}

/// `size -= size/2` until `size <= 1`, entry size a constant in 2..=64.
/// One block: the header is the latch, its `brif` continues on the
/// updated size and exits otherwise. Each copy is straight-line; the
/// last jumps to the original exit. The orphaned header is deleted.
fn halving_unroll(func: &mut Function, an: &mut crate::pipeline::Analysis, name: &str) -> usize {
    let mut n = 0;
    for _ in 0..4 {
        let hit = {
            let crate::pipeline::CfgDtLa { cfg, la, .. } = an.cfg_dt_la(func);
            let mut found = None;
            for lp in la.loops() {
                let h = la.loop_header(lp);
                if match_halving(func, &cfg, h).is_some()
                    || match_halving_body(func, &cfg, h).is_some()
                    || match_halving_chain(func, &cfg, h).is_some()
                {
                    found = Some(h);
                    break;
                }
            }
            found
        };
        let Some(h) = hit else { break };
        let crate::pipeline::CfgDtLa { cfg, .. } = an.cfg_dt_la(func);
        let single = match_halving(func, &cfg, h);
        let body = if single.is_none() { match_halving_body(func, &cfg, h) } else { None };
        let chain = if single.is_none() && body.is_none() {
            match_halving_chain(func, &cfg, h)
        } else {
            None
        };
        drop(cfg);
        let ok = if let Some(info) = single {
            apply_halving(func, info)
        } else if let Some(info) = body {
            apply_halving_body(func, info)
        } else if let Some(info) = chain {
            tracing::debug!(target: "pliron::punroll", "half-chain {name} trip {}", info.trip);
            apply_halving_chain(func, info)
        } else {
            false
        };
        if !ok {
            break;
        }
        crate::jumpthread::remove_unreachable_blocks(func);
        an.invalidate(func);
        n += 1;
    }
    n
}

struct Half {
    h: Block,
    entry_inst: Inst,
    entry_slot: usize,
    trip: u32,
}

fn halving_trips(mut c: i64) -> Option<u32> {
    if !(2..=64).contains(&c) {
        return None;
    }
    let mut n = 0u32;
    while c > 1 {
        c -= c >> 1;
        n += 1;
        if n > 8 {
            return None;
        }
    }
    Some(n)
}

fn is_half(func: &Function, v: Value, size: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let cranelift_codegen::ir::ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Ushr | Opcode::Sshr,
            args,
        } if func.dfg.resolve_aliases(args[0]) == size && iconst(func, args[1]) == Some(1) => true,
        InstructionData::Binary {
            opcode: Opcode::Udiv,
            args,
        } if func.dfg.resolve_aliases(args[0]) == size && iconst(func, args[1]) == Some(2) => true,
        _ => false,
    }
}

/// `isub size, size/2`.
fn is_halving_step(func: &Function, v: Value, size: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let cranelift_codegen::ir::ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    let InstructionData::Binary {
        opcode: Opcode::Isub,
        args,
    } = func.dfg.insts[i]
    else {
        return false;
    };
    func.dfg.resolve_aliases(args[0]) == size && is_half(func, args[1], size)
}

/// Continue iff the updated size is still above 1.
fn continues_while_big(cc: IntCC, new_on_left: bool, k: i64, then_continues: bool) -> bool {
    let cont_if_true = then_continues;
    match (new_on_left, k, cc) {
        (true, 2, IntCC::UnsignedGreaterThanOrEqual) => cont_if_true,
        (true, 2, IntCC::UnsignedLessThan) => !cont_if_true,
        (true, 1, IntCC::UnsignedGreaterThan) => cont_if_true,
        (true, 1, IntCC::UnsignedLessThanOrEqual) => !cont_if_true,
        (false, 2, IntCC::UnsignedLessThanOrEqual) => cont_if_true,
        (false, 2, IntCC::UnsignedGreaterThan) => !cont_if_true,
        (false, 1, IntCC::UnsignedLessThan) => cont_if_true,
        (false, 1, IntCC::UnsignedGreaterThanOrEqual) => !cont_if_true,
        _ => false,
    }
}

fn match_halving(func: &Function, cfg: &ControlFlowGraph, h: Block) -> Option<Half> {
    let mut insts = func.layout.block_insts(h);
    let first = insts.next()?;
    let ninst = 1 + insts.count();
    if ninst > 32 {
        return None;
    }
    let term = func.layout.last_inst(h)?;
    if func.layout.block_insts(h).any(|i| {
        i != term && func.dfg.insts[i].opcode().is_branch()
    }) {
        return None;
    }
    let InstructionData::Brif {
        arg,
        blocks: [bt, bf],
        ..
    } = func.dfg.insts[term]
    else {
        return None;
    };
    let (tb, fb) = (
        bt.block(&func.dfg.value_lists),
        bf.block(&func.dfg.value_lists),
    );
    let (cont, then_continues) = if tb == h && fb != h {
        (bt, true)
    } else if fb == h && tb != h {
        (bf, false)
    } else {
        return None;
    };
    let params = func.dfg.block_params(h);
    let cont_args: Vec<Value> = cont
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if cont_args.len() != params.len() {
        return None;
    }
    let mut size_slot = None;
    for (i, &p) in params.iter().enumerate() {
        if is_halving_step(func, cont_args[i], p) {
            if size_slot.is_some() {
                return None;
            }
            size_slot = Some(i);
        }
    }
    let slot = size_slot?;
    let new_size = cont_args[slot];
    let cranelift_codegen::ir::ValueDef::Result(ci, _) = func.dfg.value_def(func.dfg.resolve_aliases(arg)) else {
        return None;
    };
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
        return None;
    };
    let (x, y) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    let (new_on_left, k) = if x == new_size {
        (true, iconst(func, y)?)
    } else if y == new_size {
        (false, iconst(func, x)?)
    } else {
        return None;
    };
    if !continues_while_big(cond, new_on_left, k, then_continues) {
        return None;
    }
    let mut entry = None;
    for p in cfg.pred_iter(h) {
        if p.block == h {
            continue;
        }
        if entry.is_some() {
            return None;
        }
        let dests = func.dfg.insts[p.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let mut slot_i = None;
        for (s, bc) in dests.iter().enumerate() {
            if bc.block(&func.dfg.value_lists) == h {
                if slot_i.is_some() {
                    return None;
                }
                slot_i = Some(s);
            }
        }
        entry = Some((p.inst, slot_i?));
    }
    let (entry_inst, entry_slot) = entry?;
    let ebc = func.dfg.insts[entry_inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[entry_slot];
    let eargs: Vec<Value> = ebc
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let c0 = iconst(func, *eargs.get(slot)?)?;
    let trip = halving_trips(c0)?;
    // The exit edge's args are cloned on the last copy; a non-value
    // arg (a block param of the target) has nothing to remap.
    let exit_bc = if then_continues { bf } else { bt };
    for a in exit_bc.args(&func.dfg.value_lists) {
        if !matches!(a, BlockArg::Value(_)) {
            return None;
        }
    }
    let _ = first;
    Some(Half { h, entry_inst, entry_slot, trip })
}

/// Record `old -> new` under the alias root. Cloned uses resolve
/// aliases before the lookup (`Vm::mv`), so the key has to be the root
/// or a GVN'd operand misses the map and keeps pointing at the
/// original inst after the loop is deleted.
fn map_val(func: &Function, vmap: &mut FxHashMap<Value, Value>, old: Value, new: Value) {
    vmap.insert(func.dfg.resolve_aliases(old), new);
}

fn remap_call(func: &Function, bc: BlockCall, vmap: &FxHashMap<Value, Value>) -> Option<Vec<Value>> {
    let mut out = Vec::new();
    for a in bc.args(&func.dfg.value_lists) {
        match a {
            BlockArg::Value(v) => {
                let v = func.dfg.resolve_aliases(v);
                out.push(vmap.get(&v).copied().unwrap_or(v));
            }
            _ => return None,
        }
    }
    Some(out)
}

fn seal_halving(func: &mut Function, copies: &[Block]) {
    for &b in copies {
        if func.layout.last_inst(b).is_none() {
            FuncCursor::new(func).at_bottom(b).ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
        }
    }
}

fn apply_halving(func: &mut Function, info: Half) -> bool {
    let Half { h, entry_inst, entry_slot, trip } = info;
    let params: Vec<Value> = func.dfg.block_params(h).to_vec();
    let term = func.layout.last_inst(h).unwrap();
    let InstructionData::Brif { blocks: [bt, bf], .. } = func.dfg.insts[term] else {
        return false;
    };
    let (cont, exit) = if bt.block(&func.dfg.value_lists) == h {
        (bt, bf)
    } else {
        (bf, bt)
    };
    let exit_block = exit.block(&func.dfg.value_lists);
    let ebc = func.dfg.insts[entry_inst].branch_destination(
        &func.dfg.jump_tables,
        &func.dfg.exception_tables,
    )[entry_slot];
    let mut incoming: Vec<Value> = Vec::new();
    for a in ebc.args(&func.dfg.value_lists) {
        let BlockArg::Value(v) = a else { return false };
        incoming.push(func.dfg.resolve_aliases(v));
    }
    if incoming.len() != params.len() {
        return false;
    }
    let copies: Vec<Block> = (0..trip)
        .map(|_| {
            let b = func.dfg.make_block();
            func.layout.append_block(b);
            b
        })
        .collect();
    let body: Vec<Inst> = func.layout.block_insts(h).filter(|&i| i != term).collect();
    let mut last_vmap: FxHashMap<Value, Value> = FxHashMap::default();
    for (k, &dst) in copies.iter().enumerate() {
        let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
        for (i, &p) in params.iter().enumerate() {
            map_val(func, &mut vmap, p, incoming[i]);
        }
        for &ii in &body {
            let old: Vec<Value> = func.dfg.inst_results(ii).to_vec();
            let ni = clone_inst_into(func, ii, dst, &vmap);
            let newr: Vec<Value> = func.dfg.inst_results(ni).to_vec();
            for (o, n) in old.into_iter().zip(newr) {
                map_val(func, &mut vmap, o, n);
            }
        }
        if k + 1 == trip as usize {
            last_vmap = vmap.clone();
        }
        let Some(cont_vals) = remap_call(func, cont, &vmap) else {
            seal_halving(func, &copies);
            return false;
        };
        let Some(exit_vals) = remap_call(func, exit, &vmap) else {
            seal_halving(func, &copies);
            return false;
        };
        let cont_args: Vec<BlockArg> = cont_vals.iter().copied().map(BlockArg::Value).collect();
        let exit_args: Vec<BlockArg> = exit_vals.iter().copied().map(BlockArg::Value).collect();
        let mut pos = FuncCursor::new(func).at_bottom(dst);
        if k + 1 == trip as usize {
            pos.ins().jump(exit_block, &exit_args);
        } else {
            pos.ins().jump(copies[k + 1], &[] as &[BlockArg]);
            incoming = cont_vals;
        }
        let _ = cont_args;
    }
    // The exit region was dominated by the loop block and may name its
    // values directly, not only through the exit edge's arguments
    // (regex-syntax's `unicode::class`: the found index of an 18-entry
    // `binary_search_by` feeds the code after the loop). Those uses
    // take the last copy's values, as in the chain form.
    let mut skip: FxHashSet<Block> = copies.iter().copied().collect();
    skip.insert(h);
    rewrite_carried_uses(func, exit_block, &skip, &last_vmap);
    let dfg = &mut func.dfg;
    let new_bc = BlockCall::new(copies[0], std::iter::empty(), &mut dfg.value_lists);
    dfg.insts[entry_inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
        [entry_slot] = new_bc;
    true
}

/// Header tests the incoming size, body is one param-less block that
/// jumps back with `size - size/2`. The shape `looprot` leaves for a
/// `while size > 1` whose step is not an affine add.
struct HalfBody {
    h: Block,
    body: Block,
    entry_inst: Inst,
    entry_slot: usize,
    trip: u32,
}

fn match_halving_body(func: &Function, cfg: &ControlFlowGraph, h: Block) -> Option<HalfBody> {
    let term = func.layout.last_inst(h)?;
    let InstructionData::Brif {
        arg,
        blocks: [bt, bf],
        ..
    } = func.dfg.insts[term]
    else {
        return None;
    };
    let (tb, fb) = (
        bt.block(&func.dfg.value_lists),
        bf.block(&func.dfg.value_lists),
    );
    if tb == h || fb == h {
        return None;
    }
    // The continue arm is the body: its terminator jumps back to `h`.
    let body_of = |b: Block| -> Option<Block> {
        if func.dfg.block_params(b).is_empty()
            && func.layout.last_inst(b).is_some_and(|t| {
                matches!(
                    func.dfg.insts[t],
                    InstructionData::Jump { destination, .. }
                        if destination.block(&func.dfg.value_lists) == h
                )
            })
        {
            Some(b)
        } else {
            None
        }
    };
    let (body, then_continues) = if let Some(b) = body_of(tb) {
        (b, true)
    } else if let Some(b) = body_of(fb) {
        (b, false)
    } else {
        return None;
    };
    let ninst = func.layout.block_insts(h).count() + func.layout.block_insts(body).count();
    if ninst > 32 {
        return None;
    }
    let jump = func.layout.last_inst(body)?;
    let InstructionData::Jump { destination, .. } = func.dfg.insts[jump] else {
        return None;
    };
    let params = func.dfg.block_params(h);
    let back: Vec<Value> = destination
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if back.len() != params.len() {
        return None;
    }
    let mut size_slot = None;
    for (i, &p) in params.iter().enumerate() {
        if is_halving_step(func, back[i], p) {
            if size_slot.is_some() {
                return None;
            }
            size_slot = Some(i);
        }
    }
    let slot = size_slot?;
    let size = params[slot];
    let cranelift_codegen::ir::ValueDef::Result(ci, _) =
        func.dfg.value_def(func.dfg.resolve_aliases(arg))
    else {
        return None;
    };
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
        return None;
    };
    let (x, y) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    let (on_left, k) = if x == size {
        (true, iconst(func, y)?)
    } else if y == size {
        (false, iconst(func, x)?)
    } else {
        return None;
    };
    if !continues_while_big(cond, on_left, k, then_continues) {
        return None;
    }
    let exit_bc = if then_continues { bf } else { bt };
    for a in exit_bc.args(&func.dfg.value_lists) {
        if !matches!(a, BlockArg::Value(_)) {
            return None;
        }
    }
    // The branch into the body carries no args (the body reads `h`'s params).
    let into = if then_continues { bt } else { bf };
    if into.args(&func.dfg.value_lists).next().is_some() {
        return None;
    }
    let mut entry = None;
    for p in cfg.pred_iter(h) {
        if p.block == body || p.block == h {
            continue;
        }
        if entry.is_some() {
            return None;
        }
        let dests = func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let mut slot_i = None;
        for (s, bc) in dests.iter().enumerate() {
            if bc.block(&func.dfg.value_lists) == h {
                if slot_i.is_some() {
                    return None;
                }
                slot_i = Some(s);
            }
        }
        entry = Some((p.inst, slot_i?));
    }
    let (entry_inst, entry_slot) = entry?;
    let ebc = func.dfg.insts[entry_inst].branch_destination(
        &func.dfg.jump_tables,
        &func.dfg.exception_tables,
    )[entry_slot];
    let eargs: Vec<Value> = ebc
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let trip = halving_trips(iconst(func, *eargs.get(slot)?)?)?;
    Some(HalfBody { h, body, entry_inst, entry_slot, trip })
}

fn apply_halving_body(func: &mut Function, info: HalfBody) -> bool {
    let HalfBody { h, body, entry_inst, entry_slot, trip } = info;
    let params: Vec<Value> = func.dfg.block_params(h).to_vec();
    let term = func.layout.last_inst(h).unwrap();
    let InstructionData::Brif { blocks: [bt, bf], .. } = func.dfg.insts[term] else {
        return false;
    };
    let exit = if bt.block(&func.dfg.value_lists) == body { bf } else { bt };
    let exit_block = exit.block(&func.dfg.value_lists);
    let jump = func.layout.last_inst(body).unwrap();
    let InstructionData::Jump { destination, .. } = func.dfg.insts[jump] else {
        return false;
    };
    let ebc = func.dfg.insts[entry_inst].branch_destination(
        &func.dfg.jump_tables,
        &func.dfg.exception_tables,
    )[entry_slot];
    let mut incoming = Vec::new();
    for a in ebc.args(&func.dfg.value_lists) {
        let BlockArg::Value(v) = a else { return false };
        incoming.push(func.dfg.resolve_aliases(v));
    }
    if incoming.len() != params.len() {
        return false;
    }
    let copies: Vec<Block> = (0..trip)
        .map(|_| {
            let b = func.dfg.make_block();
            func.layout.append_block(b);
            b
        })
        .collect();
    let body_insts: Vec<Inst> = func.layout.block_insts(body).filter(|&i| i != jump).collect();
    let head_insts: Vec<Inst> = func.layout.block_insts(h).filter(|&i| i != term).collect();
    for (k, &dst) in copies.iter().enumerate() {
        let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
        for (i, &p) in params.iter().enumerate() {
            map_val(func, &mut vmap, p, incoming[i]);
        }
        for &ii in &body_insts {
            let old: Vec<Value> = func.dfg.inst_results(ii).to_vec();
            let ni = clone_inst_into(func, ii, dst, &vmap);
            for (o, n) in old.into_iter().zip(func.dfg.inst_results(ni).to_vec()) {
                map_val(func, &mut vmap, o, n);
            }
        }
        let Some(next) = remap_call(func, destination, &vmap) else {
            seal_halving(func, &copies);
            return false;
        };
        let last = k + 1 == trip as usize;
        if last {
            let mut end_map = FxHashMap::default();
            for (i, &p) in params.iter().enumerate() {
                map_val(func, &mut end_map, p, next[i]);
            }
            for &ii in &head_insts {
                let old: Vec<Value> = func.dfg.inst_results(ii).to_vec();
                let ni = clone_inst_into(func, ii, dst, &end_map);
                for (o, n) in old.into_iter().zip(func.dfg.inst_results(ni).to_vec()) {
                    map_val(func, &mut end_map, o, n);
                }
            }
            let Some(exit_vals) = remap_call(func, exit, &end_map) else {
                seal_halving(func, &copies);
                return false;
            };
            let exit_args: Vec<BlockArg> = exit_vals.into_iter().map(BlockArg::Value).collect();
            FuncCursor::new(func).at_bottom(dst).ins().jump(exit_block, &exit_args);
            // Header values named past the exit: the final test's copy.
            let mut skip: FxHashSet<Block> = copies.iter().copied().collect();
            skip.insert(h);
            skip.insert(body);
            rewrite_carried_uses(func, exit_block, &skip, &end_map);
        } else {
            FuncCursor::new(func)
                .at_bottom(dst)
                .ins()
                .jump(copies[k + 1], &[] as &[BlockArg]);
            incoming = next;
        }
    }
    let dfg = &mut func.dfg;
    let new_bc = BlockCall::new(copies[0], std::iter::empty(), &mut dfg.value_lists);
    dfg.insts[entry_inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
        [entry_slot] = new_bc;
    true
}

/// Rotated halving loop: the header is the body (`half = size >> 1`,
/// the load, the select) and a later block's `brif` is the
/// `new_size >= 2` test that jumps back. `binary_search`'s
/// `while size > 1` lands here once the latch is rotated out of the
/// header. The chain is a straight line of jumps ending at that brif.
struct HalfChain {
    h: Block,
    /// Header first, latch (the brif block) last.
    chain: Vec<Block>,
    entry_inst: Inst,
    entry_slot: usize,
    trip: u32,
}

fn bare_edge(func: &Function, bc: BlockCall) -> bool {
    bc.args(&func.dfg.value_lists).next().is_none()
}

fn match_halving_chain(func: &Function, cfg: &ControlFlowGraph, h: Block) -> Option<HalfChain> {
    let term = func.layout.last_inst(h)?;
    let InstructionData::Jump { destination, .. } = func.dfg.insts[term] else {
        return None;
    };
    if !bare_edge(func, destination) {
        return None;
    }
    let mut chain = vec![h];
    let mut b = destination.block(&func.dfg.value_lists);
    let latch = loop {
        if chain.len() > 6 || b == h || chain.contains(&b) {
            return None;
        }
        if !func.dfg.block_params(b).is_empty() {
            return None;
        }
        chain.push(b);
        let t = func.layout.last_inst(b)?;
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                if !bare_edge(func, destination) {
                    return None;
                }
                b = destination.block(&func.dfg.value_lists);
            }
            InstructionData::Brif { .. } => break b,
            _ => return None,
        }
    };
    let t = func.layout.last_inst(latch)?;
    let InstructionData::Brif {
        arg,
        blocks: [bt, bf],
        ..
    } = func.dfg.insts[t]
    else {
        return None;
    };
    let (tb, fb) = (
        bt.block(&func.dfg.value_lists),
        bf.block(&func.dfg.value_lists),
    );
    let (cont, exit_bc, then_continues) = if tb == h && fb != h {
        (bt, bf, true)
    } else if fb == h && tb != h {
        (bf, bt, false)
    } else {
        return None;
    };
    let exit_b = exit_bc.block(&func.dfg.value_lists);
    if chain.contains(&exit_b) {
        return None;
    }
    let ninst: usize = chain.iter().map(|&b| func.layout.block_insts(b).count()).sum();
    if ninst > 32 {
        return None;
    }
    let params = func.dfg.block_params(h);
    let cont_args: Vec<Value> = cont
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if cont_args.len() != params.len() {
        return None;
    }
    let mut size_slot = None;
    for (i, &p) in params.iter().enumerate() {
        if is_halving_step(func, cont_args[i], p) {
            if size_slot.is_some() {
                return None;
            }
            size_slot = Some(i);
        }
    }
    let slot = size_slot?;
    let new_size = cont_args[slot];
    let cranelift_codegen::ir::ValueDef::Result(ci, _) =
        func.dfg.value_def(func.dfg.resolve_aliases(arg))
    else {
        return None;
    };
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
        return None;
    };
    let (x, y) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    let (on_left, k) = if x == new_size {
        (true, iconst(func, y)?)
    } else if y == new_size {
        (false, iconst(func, x)?)
    } else {
        return None;
    };
    if !continues_while_big(cond, on_left, k, then_continues) {
        return None;
    }
    for a in exit_bc.args(&func.dfg.value_lists) {
        if !matches!(a, BlockArg::Value(_)) {
            return None;
        }
    }
    let mut entry = None;
    for p in cfg.pred_iter(h) {
        if p.block == latch {
            continue;
        }
        if entry.is_some() {
            return None;
        }
        let dests = func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let mut slot_i = None;
        for (s, bc) in dests.iter().enumerate() {
            if bc.block(&func.dfg.value_lists) == h {
                if slot_i.is_some() {
                    return None;
                }
                slot_i = Some(s);
            }
        }
        entry = Some((p.inst, slot_i?));
    }
    let (entry_inst, entry_slot) = entry?;
    let ebc = func.dfg.insts[entry_inst].branch_destination(
        &func.dfg.jump_tables,
        &func.dfg.exception_tables,
    )[entry_slot];
    let eargs: Vec<Value> = ebc
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let trip = halving_trips(iconst(func, *eargs.get(slot)?)?)?;
    Some(HalfChain { h, chain, entry_inst, entry_slot, trip })
}

fn apply_halving_chain(func: &mut Function, info: HalfChain) -> bool {
    let HalfChain { h, chain, entry_inst, entry_slot, trip } = info;
    let params: Vec<Value> = func.dfg.block_params(h).to_vec();
    let latch = *chain.last().unwrap();
    let lterm = func.layout.last_inst(latch).unwrap();
    let InstructionData::Brif { blocks: [bt, bf], .. } = func.dfg.insts[lterm] else {
        return false;
    };
    let (cont, exit) = if bt.block(&func.dfg.value_lists) == h {
        (bt, bf)
    } else if bf.block(&func.dfg.value_lists) == h {
        (bf, bt)
    } else {
        return false;
    };
    let exit_block = exit.block(&func.dfg.value_lists);
    let ebc = func.dfg.insts[entry_inst].branch_destination(
        &func.dfg.jump_tables,
        &func.dfg.exception_tables,
    )[entry_slot];
    let mut incoming = Vec::new();
    for a in ebc.args(&func.dfg.value_lists) {
        let BlockArg::Value(v) = a else { return false };
        incoming.push(func.dfg.resolve_aliases(v));
    }
    if incoming.len() != params.len() {
        return false;
    }
    let bodies: Vec<Vec<Inst>> = chain
        .iter()
        .map(|&b| {
            let term = func.layout.last_inst(b).unwrap();
            func.layout.block_insts(b).filter(|&i| i != term).collect()
        })
        .collect();
    let copies: Vec<Vec<Block>> = (0..trip)
        .map(|_| {
            chain
                .iter()
                .map(|_| {
                    let b = func.dfg.make_block();
                    func.layout.append_block(b);
                    b
                })
                .collect()
        })
        .collect();
    let flat: Vec<Block> = copies.iter().flatten().copied().collect();
    let mut last_vmap: FxHashMap<Value, Value> = FxHashMap::default();
    for k in 0..copies.len() {
        let row = copies[k].clone();
        let next_header = copies.get(k + 1).map(|r| r[0]);
        let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
        for (i, &p) in params.iter().enumerate() {
            map_val(func, &mut vmap, p, incoming[i]);
        }
        for (bi, dst) in row.iter().copied().enumerate() {
            for &ii in &bodies[bi] {
                let old: Vec<Value> = func.dfg.inst_results(ii).to_vec();
                let ni = clone_inst_into(func, ii, dst, &vmap);
                for (o, n) in old.into_iter().zip(func.dfg.inst_results(ni).to_vec()) {
                    map_val(func, &mut vmap, o, n);
                }
            }
            if let Some(&nb) = row.get(bi + 1) {
                FuncCursor::new(func).at_bottom(dst).ins().jump(nb, &[] as &[BlockArg]);
            } else if k + 1 == trip as usize {
                let Some(exit_vals) = remap_call(func, exit, &vmap) else {
                    seal_halving(func, &flat);
                    return false;
                };
                let exit_args: Vec<BlockArg> = exit_vals.into_iter().map(BlockArg::Value).collect();
                FuncCursor::new(func).at_bottom(dst).ins().jump(exit_block, &exit_args);
            } else {
                let Some(next) = remap_call(func, cont, &vmap) else {
                    seal_halving(func, &flat);
                    return false;
                };
                FuncCursor::new(func)
                    .at_bottom(dst)
                    .ins()
                    .jump(next_header.unwrap(), &[] as &[BlockArg]);
                incoming = next;
            }
        }
        if k + 1 == copies.len() {
            last_vmap = vmap;
        }
    }
    // The exit (and everything it reaches) was dominated by the old
    // loop, so it uses the last iteration's values directly. Point
    // those uses at the last copy. The copy jumps to the exit, so the
    // new defs dominate. Blocks inside the old loop stay as they are
    // and become unreachable once the entry moves.
    let skip: FxHashSet<Block> = chain.iter().copied().chain(flat.iter().copied()).collect();
    rewrite_carried_uses(func, exit_block, &skip, &last_vmap);
    // Anything defined in the old loop is about to become unreachable.
    // A cloned operand that still names one of those values dangles
    // once the entry skips the header. Bail and drop the copies.
    let mut region: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![h];
    while let Some(b) = stack.pop() {
        if !region.insert(b) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else { continue };
        for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            let d = bc.block(&func.dfg.value_lists);
            if d != exit_block {
                stack.push(d);
            }
        }
    }
    let mut dangling = None;
    for &b in &flat {
        for ii in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(ii) {
                let home = match func.dfg.value_def(v) {
                    cranelift_codegen::ir::ValueDef::Result(def, _) => func.layout.inst_block(def),
                    cranelift_codegen::ir::ValueDef::Param(pb, _) => Some(pb),
                    cranelift_codegen::ir::ValueDef::Union(_, _) => None,
                };
                let bad = match home {
                    Some(hb) => region.contains(&hb),
                    None => true,
                };
                if bad {
                    dangling = Some((ii, v, home));
                    break;
                }
            }
            if dangling.is_some() {
                break;
            }
        }
        if dangling.is_some() {
            break;
        }
    }
    if let Some((ii, v, home)) = dangling {
        tracing::debug!(
            target: "pliron::punroll",
            "half-chain bail {:?} uses {v:?} defblock {home:?} op {:?}",
            func.dfg.insts[ii].opcode(),
            func.dfg.value_def(v)
        );
        crate::jumpthread::remove_unreachable_blocks(func);
        return false;
    }
    let old_bc = {
        let dfg = &mut func.dfg;
        let old_bc = dfg.insts[entry_inst]
            .branch_destination(&dfg.jump_tables, &dfg.exception_tables)[entry_slot];
        let new_bc = BlockCall::new(copies[0][0], std::iter::empty(), &mut dfg.value_lists);
        dfg.insts[entry_inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            [entry_slot] = new_bc;
        old_bc
    };
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    if let Err(e) = cranelift_codegen::verify_function(func, &flags) {
        let dfg = &mut func.dfg;
        dfg.insts[entry_inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            [entry_slot] = old_bc;
        tracing::debug!(target: "pliron::punroll", "half-chain verify: {e}");
        crate::jumpthread::remove_unreachable_blocks(func);
        return false;
    }
    true
}

/// Rewrite uses of the old loop's values in the exit region to the
/// last unrolled copy. `skip` is the loop and the copies.
fn rewrite_carried_uses(
    func: &mut Function,
    exit: Block,
    skip: &FxHashSet<Block>,
    vmap: &FxHashMap<Value, Value>,
) {
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![exit];
    let mut users = Vec::new();
    while let Some(b) = stack.pop() {
        if !seen.insert(b) || skip.contains(&b) {
            continue;
        }
        if let Some(t) = func.layout.last_inst(b) {
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                stack.push(bc.block(&func.dfg.value_lists));
            }
        }
        for ii in func.layout.block_insts(b) {
            users.push(ii);
        }
    }
    let mut root: FxHashMap<Value, Value> = FxHashMap::default();
    for &ii in &users {
        for v in func.dfg.inst_values(ii) {
            root.insert(v, func.dfg.resolve_aliases(v));
        }
    }
    for ii in users {
        func.dfg.map_inst_values(ii, |v| {
            let r = root.get(&v).copied().unwrap_or(v);
            vmap.get(&r).copied().unwrap_or(v)
        });
    }
}

/// Measured average trip count: header executions per loop entry (the
/// header runs once per iteration plus the exit check, so the ratio is
/// within one of the real mean). `None` without `PLIRON_PGO_USE`.
fn trip_est(
    cfg: &ControlFlowGraph,
    la: &LoopAnalysis,
    lp: cranelift_codegen::loop_analysis::Loop,
    h: Block,
    prof: &FxHashMap<Block, u64>,
) -> Option<u64> {
    let hc = *prof.get(&h)?;
    let entry: u64 = cfg
        .pred_iter(h)
        .map(|p| p.block)
        .filter(|&p| !la.is_in_loop(p, lp))
        .filter_map(|p| prof.get(&p))
        .sum();
    Some(hc.max(1) / entry.max(1))
}

/// Largest unroll width the profile justifies: the group guard only
/// fires when `rem >= K`, so a K above the measured average trips makes
/// the unrolled clone dead weight — cap at the largest power of two
/// below it. `None` => no measured bound, keep `k`.
fn cap_unroll(k: i64, trip: Option<u64>) -> Option<i64> {
    let Some(t) = trip else {
        return Some(k);
    };
    // A loop measured at fewer than `min_trip_unroll()` trips a run
    // rarely fills even a group of two: it pays the group guard and
    // runs the scalar tail.
    if t < min_trip_unroll() {
        return None;
    }
    Some(k.min(t.next_power_of_two() as i64 / 2).max(2))
}

/// Measured average trips below which a loop is not group-unrolled
/// (`PLIRON_PUNROLL_MINTRIP`, default 4; it was 2). Profiled builds,
/// retired instructions, 4 against 2: rust-protobuf -0.2%, regex -0.5%,
/// pulldown-cmark 0, rust-html-rewriter +0.2%, rust-json +0.2%.
fn min_trip_unroll() -> u64 {
    static V: pliron_cfg::EnvMemo<u64> = pliron_cfg::EnvMemo::new(|| {
        crate::env_get("PLIRON_PUNROLL_MINTRIP").and_then(|s| s.parse().ok()).unwrap_or(4)
    });
    *V
}

/// `PLIRON_PEEL_MINTRIP` (default 0: no floor): a loop measured below
/// this many trips a run is not peeled. Measured, a floor loses: with
/// 2, rust-html-rewriter's profiled build runs 2.7% more instructions
/// (its short loops gain most from a straight-line first iteration),
/// for 0.1–0.5% on the other programs. The copy count is still capped
/// at the measured trips plus one.
fn min_trip_peel() -> u64 {
    static V: pliron_cfg::EnvMemo<u64> = pliron_cfg::EnvMemo::new(|| {
        crate::env_get("PLIRON_PEEL_MINTRIP").and_then(|s| s.parse().ok()).unwrap_or(0)
    });
    *V
}

/// Without a profile (`trip`), cap K by the trip bound the header's
/// dominating guards prove (`len <u 9` over an inline array): K copies only
/// run when `rem >= K`, and the bound is a worst case, so K stays within an
/// eighth of it — no unroll below 16 trips. `Err(bound)` when that leaves
/// K < 2.
fn guard_cap(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    cnt: &Cnt,
    k: i64,
    trip: Option<u64>,
) -> Result<i64, u64> {
    if trip.is_some() || cnt.base.is_some() {
        return Ok(k);
    }
    let iv0 = crate::loopidiom::entry_arg(func, cfg, dt, h, cnt.pidx);
    let m = iv0.and_then(|iv0| crate::loopidiom::trip_max(func, cfg, dt, h, iv0, cnt.bound, cnt.step, cnt.le));
    if debug() {
        tracing::debug!(target: "pliron::punroll", "guard_cap block{}: iv0 {iv0:?} bound {} step {} max {m:?}", h.as_u32(), cnt.bound, cnt.step);
    }
    let Some(m) = m else {
        return Ok(k);
    };
    let q = m / 8;
    if q < 2 {
        return Err(m);
    }
    Ok(k.min(1i64 << (63 - q.leading_zeros())))
}

/// Late unroll pass (`PLIRON_PUNROLL_ROT=1`) run after `looprot2`: targets
/// only loops whose header carries a register-rotation / shift-register web
/// (`>= 4` header params passed directly from distinct header params on the
/// backedge, e.g. SHA/ChaCha/filter round loops) whose body sits in
/// `(MAX_BODY, 96]`. Loops outside that set are untouched, and non-rotating
/// functions return in `O(loops)` with zero IR edits.
pub fn run_rot(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    name: &str,
    prof: &FxHashMap<Block, u64>,
    wasm: bool,
) -> usize {
    let mut tried: FxHashSet<Block> = FxHashSet::default();
    let mut n = 0;
    while n < MAX_LOOPS {
        let mut hit = false;
        {
            let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
            let mut loops: Vec<_> = la.loops().collect();
            loops.sort_by_key(|&lp| std::cmp::Reverse(la.loop_level(la.loop_header(lp)).level()));
            for lp in loops {
                let h = la.loop_header(lp);
                if tried.contains(&h) || func.dfg.block_params(h).len() < 4 {
                    continue;
                }
                tried.insert(h);
                if prof.get(&h) == Some(&0) {
                    continue;
                }
                let Some(Walk {
                    chain,
                    latch,
                    mid_exits,
                    rotated,
                    ..
                }) = walk(func, cfg, dt, la, lp, h, name)
                else {
                    continue;
                };
                if chain.len() > 2
                    || mid_exits.len() > usize::from(rotated)
                    || loop_uses_vectors(func, &chain)
                {
                    continue;
                }
                let ni = body_insts(func, &chain);
                if ni <= MAX_BODY || ni > 96 || rot_params(func, h, latch) < 4 {
                    continue;
                }
                let trip = trip_est(cfg, la, lp, h, prof);
                if run_loop(func, cfg, dt, la, lp, h, name, trip, wasm).is_some() {
                    n += 1;
                    hit = true;
                    break;
                }
            }
        }
        if !hit {
            break;
        }
        an.invalidate(func);
    }
    n
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    name: &str,
    prof: &FxHashMap<Block, u64>,
    // Wasm pipeline: opt-in `PLIRON_PEEL_MULONCE` peels at most one
    // mul-loop (parse_only: avoid 45 always-reachable `imul`s).
    wasm: bool,
) -> usize {
    // `PLIRON_PUNROLL_FNMAX=N`: skip duplicating loops when the function
    // already exceeds N instructions — every clone in a huge function is
    // pure code size and register pressure (brotli's HqZopfli gained ~400
    // unexecuted insns, `docs/history/2026-11-09-hqzopfli-insn-bloat.md`).
    // `PLIRON_PUNROLL_FNMAX_WASM=N` is the same cap read on wasm when
    // `PLIRON_PUNROLL_FNMAX` is unset: dragon's `format_shortest` /
    // `format_exact` copies are 1.5 KB of the wasm bench module that no
    // timed kernel runs, while native rust-compression loses 0.57% exact
    // instructions under the cap
    // (`docs/history/2026-12-22-wasm-op-genus.md`).
    let max_knob = match crate::env_get("PLIRON_PUNROLL_FNMAX") {
        Some(s) => Some(s),
        None if wasm => crate::env_get("PLIRON_PUNROLL_FNMAX_WASM"),
        None => None,
    };
    if let Some(max) = max_knob
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&m| m > 0)
        && func.dfg.num_insts() > max
    {
        return 0;
    }
    // PGO ablation: PLIRON_PGO_LOOP=0 blinds all profile reads.
    let empty_prof = FxHashMap::default();
    let prof: &FxHashMap<Block, u64> = if crate::pass_enabled("PLIRON_PGO_LOOP") {
        prof
    } else {
        &empty_prof
    };
    let jam_on = crate::pass_enabled("PLIRON_JAM");
    let peel_on = crate::pass_enabled("PLIRON_PEEL");
    PEELED.with(|s| s.borrow_mut().clear());
    // Opt-in: fully peel a proved ≤10-trip `* 10` loop on wasm (u32
    // `from_str`'s can_not_overflow path). The 12-inst / 16-site caps
    // otherwise stop at 4 copies and leave a residual loop the 8-digit
    // word still runs. Live env read so a unit test can flip it.
    let peel_digit = wasm
        && pliron_cfg::env_live_is("PLIRON_PEEL_DIGIT", "1");
    // Wasm `from_str`: ifconv2 can leave several digit-loop clones; peeling
    // each yields ~45 always-reachable `imul 10`s. Peel at most one
    // mul-loop per function when `PLIRON_PEEL_MULONCE=1`.
    let peel_mul_once = wasm
        && pliron_cfg::env_is("PLIRON_PEEL_MULONCE", "1")
        && !pliron_cfg::env_is("PLIRON_PEEL_MULMANY", "1");
    let mut peeled_mul = false;
    let peel_mul_only = peel_mul_once;
    let mut tried: FxHashSet<Block> = FxHashSet::default();
    let mut normed: FxHashSet<Block> = FxHashSet::default();
    let max = crate::env_get("PLIRON_PUNROLL_MAX")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(MAX_LOOPS);
    // Data-independent halving loops (`binary_search`: `size -= size/2`
    // while `size > 1`). The trip count is a function of the entry size
    // only, so a small constant entry fully unrolls. Opt-in, wasm only:
    // native was not timed. `PLIRON_HALFUNROLL=1`. Kept off the `n`
    // budget below so a search unroll doesn't eat a counted one.
    let half = if wasm && pliron_cfg::env_is("PLIRON_HALFUNROLL", "1") {
        halving_unroll(func, an, name)
    } else {
        0
    };
    let budget = growth_budget(func);
    let start = func.dfg.num_insts();
    let mut n = 0;
    while n < max {
        if budget.is_some_and(|b| func.dfg.num_insts() - start > b) {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::punroll", "punroll {name}: growth budget spent after {n}");
            }
            break;
        }
        let mut hit = false;
        {
            let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
            let loops: Vec<_> = la.loops().collect();
            // Canonicalize mid-chain counting exits into the latch: bcheck/
            // sameargs leave `brif const -> h` dead latches behind the real
            // trip test sitting mid-chain. Moving the test to the latch
            // gives jam and unroll the canonical do-while shape — jam's
            // "inner latch exits elsewhere" check needs exactly this.
            for lp in loops.iter().copied() {
                let h = la.loop_header(lp);
                if normed.contains(&h) {
                    continue;
                }
                normed.insert(h);
                if sink_test(func, cfg, dt, la, lp, h, name) {
                    hit = true;
                    break; // cfg/la stale; rescan
                }
            }
            // Unroll-and-jam runs first: an outer loop wrapping a single
            // linear inner chain gets J fused copies before punroll can
            // disturb the inner loop's shape. Jammed loop headers join
            // `tried` so a rescan doesn't re-jam the same outer loop.
            if jam_on {
                for lp in loops.iter().copied() {
                    let h = la.loop_header(lp);
                    if tried.contains(&h) {
                        continue;
                    }
                    let nch = la
                        .loops()
                        .filter(|&c| la.loop_parent(c) == Some(lp))
                        .count();
                    if debug() {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::punroll", "jam {name} block{}: children={}", h.as_u32(), nch)
                        };
                    }
                    if nch == 0 || nch > 2 {
                        continue;
                    }
                    tried.insert(h);
                    if prof.get(&h) == Some(&0) {
                        continue;
                    }
                    let r = if nch == 2 {
                        run_jam_chooser(func, cfg, dt, la, lp, h, name)
                    } else {
                        run_jam(func, cfg, dt, la, lp, h, name)
                    };
                    if let Some(newhs) = r {
                        tried.extend(newhs);
                        n += 1;
                        hit = true;
                        break; // cfg/la stale; rescan
                    }
                }
            }
            // Innermost loops first (`PLIRON_PUNROLL_DEEP=0` off), so the
            // `MAX_LOOPS` budget goes to the hot leaves (`format_exact`'s
            // bignum `mul_small`/`sub` loops) before cold outer ones.
            let mut loops = loops;
            if crate::pass_enabled("PLIRON_PUNROLL_DEEP") {
                loops.sort_by_key(|&lp| {
                    std::cmp::Reverse(la.loop_level(la.loop_header(lp)).level())
                });
            }
            for lp in loops {
                if hit {
                    break;
                }
                let h = la.loop_header(lp);
                if tried.contains(&h) {
                    continue;
                }
                tried.insert(h);
                // PGO: a header measured at 0 executions never runs — every
                // copy peel/unroll/jam clones is pure code size.
                if prof.get(&h) == Some(&0) {
                    continue;
                }
                let trip = trip_est(cfg, la, lp, h, prof);
                if debug() {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::punroll", "punroll {name} try block{}", h.as_u32())
                    };
                }
                WANT_PEEL.with(|c| c.set(false));
                if run_loop(func, cfg, dt, la, lp, h, name, trip, wasm).is_some()
                    || run_region(func, cfg, dt, la, lp, h, name, trip).is_some()
                {
                    n += 1;
                    hit = true;
                    break; // cfg/la stale; rescan
                }
                // `PLIRON_PUNROLL_PEELFIRST`: `run_loop` would unroll this
                // loop of unknown length; peel it first and leave the
                // header untried, so the rescan unrolls what remains.
                if peel_on
                    && WANT_PEEL.with(|c| c.replace(false))
                    && run_peel(func, cfg, dt, la, lp, h, name, trip, peel_digit, wasm).is_some()
                {
                    PEELED.with(|s| s.borrow_mut().insert(h));
                    tried.remove(&h);
                    n += 1;
                    hit = true;
                    break; // cfg/la stale; rescan
                }
                if PEELED.with(|s| s.borrow().contains(&h)) {
                    continue;
                }
                if peel_on {
                    if peel_mul_once && peeled_mul {
                        continue;
                    }
                    if peel_mul_only {
                        let has_mul = walk(func, cfg, dt, la, lp, h, name).is_some_and(|w| {
                            w.body.iter().any(|&b| {
                                func.layout.block_insts(b).any(|i| {
                                    matches!(
                                        func.dfg.insts[i].opcode(),
                                        Opcode::Imul | Opcode::Umulhi | Opcode::Smulhi
                                    )
                                })
                            })
                        });
                        if !has_mul {
                            continue;
                        }
                    }
                    if run_peel(func, cfg, dt, la, lp, h, name, trip, peel_digit, wasm).is_some() {
                        if peel_mul_once {
                            peeled_mul = true;
                        }
                        n += 1;
                        hit = true;
                        break; // cfg/la stale; rescan
                    }
                }
            }
        }
        if !hit {
            break;
        }
        an.invalidate(func);
    }
    n + half
}

/// `PLIRON_PUNROLL_GROWTH=<pct>` (opt-in): stop unrolling, peeling and
/// jamming once the instructions created exceed `pct`% of the function's
/// size, and at least `PLIRON_PUNROLL_GROWTH_MIN` (default 256), so a small
/// function keeps every copy. Loops go innermost first, so what a big
/// function loses is outer and straight-line loops (brotli's HqZopfli
/// carried ~400 instructions of copies that never ran,
/// `docs/history/2026-11-09-hqzopfli-insn-bloat.md`).
fn growth_budget(func: &Function) -> Option<usize> {
    static CFG: pliron_cfg::EnvMemo<Option<(usize, usize)>> = pliron_cfg::EnvMemo::new(|| {
        let pct = pliron_cfg::env_get("PLIRON_PUNROLL_GROWTH")?.parse::<usize>().ok().filter(|&p| p > 0)?;
        let min = pliron_cfg::env_get("PLIRON_PUNROLL_GROWTH_MIN").and_then(|s| s.parse().ok()).unwrap_or(256);
        Some((pct, min))
    });
    let (pct, min) = (*CFG)?;
    let size = func.layout.blocks().map(|b| func.layout.block_insts(b).count()).sum::<usize>();
    Some((size * pct / 100).max(min))
}

/// `PLIRON_PUNROLL_SEARCH=1`: unroll search loops too (see `warm_exit`).
fn search_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_SEARCH", "1"));
    *ON
}

/// `PLIRON_PUNROLL_COUNTED=1`: unroll counted loops of unknown length
/// without a profile (the behaviour before 2026-11-13).
/// `PLIRON_PUNROLL_COUNTED_WASM_FNMAX=N`: the `COUNTED_WASM` rule only in
/// functions of at most N instructions (see `run_loop`).
fn counted_wasm_fnmax() -> Option<usize> {
    static M: pliron_cfg::EnvMemo<Option<usize>> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_PUNROLL_COUNTED_WASM_FNMAX").and_then(|s| s.parse().ok()).filter(|&m| m > 0)
    });
    *M
}

/// `PLIRON_PUNROLL_COUNTED_WASM_FNMIN=N`: the `COUNTED_WASM` rule not in
/// functions of fewer than N instructions (see `run_loop`).
fn counted_wasm_fnmin() -> Option<usize> {
    static M: pliron_cfg::EnvMemo<Option<usize>> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_PUNROLL_COUNTED_WASM_FNMIN").and_then(|s| s.parse().ok()).filter(|&m| m > 0)
    });
    *M
}

/// `PLIRON_PUNROLL_COUNTED_WASM_NOSTORE=1`: the `COUNTED_WASM` rule only
/// for loops without stores (see `run_loop`).
fn nostore_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_COUNTED_WASM_NOSTORE", "1"));
    *ON
}

/// `PLIRON_PUNROLL_PEELFIRST=1`: a loop the `COUNTED_WASM` rule would
/// unroll is peeled first (see `run_loop`).
fn peelfirst_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_PEELFIRST", "1"));
    *ON
}

/// `PLIRON_PEEL_EXACTFULL=1` (opt-in): a counted loop proved to run at
/// most eight iterations is peel-first rather than runtime-unrolled. The
/// exact bound makes the peel a full unroll (the residual is dead), so the
/// ordinary small-body profitability cap is too narrow: arrayvec's checked
/// pushes are ~16 chain instructions, but peeling all eight recovers
/// LLVM's compare-cascade shape.
fn exactfull_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PEEL_EXACTFULL", "1"));
    *ON
}

/// Provable maximum number of body iterations for a counting test `cnt`,
/// adjusting `trip_max_exact` for `cnt.d` (whether the test checks `p`
/// directly or `p + step`).
///
/// `trip_max_exact(iv0, bound, step, ...)` returns `(bound - iv0) / step + 1`,
/// which is the exact maximum iteration count when `cnt.d == 0` (e.g. a
/// pre-incremented IV starting at 1 tested with `p < 3`, which executes 3
/// iterations: `p = 1, 2, 3`). When `cnt.d == cnt.step` (`p + step < bound`),
/// iteration 0 already tests `iv0 + step`, so the maximum iteration count is
/// one smaller (`(m - 1).max(1)`). Other `cnt.d` offsets return `None`.
fn exact_max_trips(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    iv0: Value,
    cnt: &Cnt,
) -> Option<u64> {
    if cnt.base.is_some() || (cnt.d != 0 && cnt.d != cnt.step) {
        return None;
    }
    let m = crate::loopidiom::trip_max_exact(
        func, cfg, dt, h, iv0, cnt.bound, cnt.step, cnt.le, cnt.eq, cnt.signed,
    )?;
    if cnt.d == 0 {
        Some(m)
    } else {
        if cnt.eq && m <= 1 {
            return None;
        }
        if !cnt.eq
            && let Some(a) = iconst(func, iv0)
        {
            let w = func.dfg.value_type(func.dfg.resolve_aliases(iv0)).bits();
            let smax = if w >= 64 { i64::MAX } else { (1i64 << (w - 1)) - 1 };
            if a.checked_add(cnt.step).is_none_or(|e| e > smax) {
                return None;
            }
        }
        Some(m.saturating_sub(1).max(1))
    }
}

/// The fact form of the loop's small exact max trip count when the exactfull
/// peel profitability rule applies (`1..=8` covers the 8-iteration ArrayVec shape).
fn exactfull_trip(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    cnt: &Cnt,
    n_insts: usize,
) -> Option<u64> {
    if !exactfull_on() || n_insts > MAX_BODY {
        return None;
    }
    let iv0 = crate::loopidiom::entry_arg(func, cfg, dt, h, cnt.pidx)?;
    let max_trips = exact_max_trips(func, cfg, dt, h, iv0, cnt)?;
    (max_trips >= 1 && max_trips <= 8).then_some(max_trips)
}

thread_local! {
    /// `run_loop` asks `run` to peel the loop before it unrolls it.
    static WANT_PEEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Headers this `run` call peeled for `PLIRON_PUNROLL_PEELFIRST`.
    static PEELED: std::cell::RefCell<FxHashSet<Block>> = std::cell::RefCell::new(FxHashSet::default());
}

/// `PLIRON_PUNROLL_DWLATCH=1`: a do-while's counting latch test is not
/// kept per copy (see `run_loop`).
fn dw_latch_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_DWLATCH", "1"));
    *ON
}

/// `PLIRON_PUNROLL_COUNTED_WASM=K`: the unroll width for counted loops of
/// unknown length on wasm (0 or 1: they stay rolled). See `run_loop`.
fn counted_wasm_k() -> i64 {
    static K: pliron_cfg::EnvMemo<i64> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_PUNROLL_COUNTED_WASM").and_then(|s| s.parse().ok()).unwrap_or(0)
    });
    *K
}

fn counted_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_COUNTED", "1"));
    *ON
}

/// `PLIRON_PUNROLL_COUNTED_CARRY` (default on since 2026-12-26, `=0` off): a
/// branchless carry-stepping counted loop — a header parameter `p` updated on
/// the latch backedge by `iadd(p, uextend(icmp ...))` or
/// `select(icmp ..., p + 1, p)` — unrolls even when its trip count is unknown.
/// Covers `branchless_partition` / compact / count loops (e.g.
/// `rayon::slice::sort::recurse`) without unrolling unrelated short table
/// loops (e.g. `fdeflate::read_compressed`).
fn counted_carry_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_COUNTED_CARRY", "1"));
    *ON
}

fn has_carry_step(func: &Function, h: Block, latch: Block, chain: &[Block]) -> bool {
    if chain.iter().any(|&b| {
        func.layout.block_insts(b).any(|i| {
            let op = func.dfg.insts[i].opcode();
            op.is_call() || op.other_side_effects()
        })
    }) {
        return false;
    }
    let Some(term) = func.layout.last_inst(latch) else {
        return false;
    };
    let hparams = func.dfg.block_params(h);
    let Some(bc) = func.dfg.insts[term]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .find(|bc| bc.block(&func.dfg.value_lists) == h)
    else {
        return false;
    };
    let is_uext_icmp = |v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        let Some(di) = func.dfg.value_def(v).inst() else {
            return false;
        };
        match func.dfg.insts[di] {
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } => {
                let arg = func.dfg.resolve_aliases(arg);
                func.dfg
                    .value_def(arg)
                    .inst()
                    .is_some_and(|ci| func.dfg.insts[ci].opcode() == Opcode::Icmp)
            }
            InstructionData::IntCompare { .. } => true,
            _ => false,
        }
    };
    let is_succ = |base: Value, cand: Value| -> bool {
        let base = func.dfg.resolve_aliases(base);
        let cand = func.dfg.resolve_aliases(cand);
        let Some(di) = func.dfg.value_def(cand).inst() else {
            return false;
        };
        match func.dfg.insts[di] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                let a = func.dfg.resolve_aliases(args[0]);
                let b = func.dfg.resolve_aliases(args[1]);
                (a == base && iconst(func, b) == Some(1))
                    || (b == base && iconst(func, a) == Some(1))
            }
            _ => false,
        }
    };
    for (idx, arg) in bc.args(&func.dfg.value_lists).enumerate() {
        let BlockArg::Value(v) = arg else { continue };
        let Some(&p) = hparams.get(idx) else { continue };
        let v = func.dfg.resolve_aliases(v);
        let Some(di) = func.dfg.value_def(v).inst() else {
            continue;
        };
        match func.dfg.insts[di] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                let a = func.dfg.resolve_aliases(args[0]);
                let b = func.dfg.resolve_aliases(args[1]);
                if (a == p && is_uext_icmp(b)) || (b == p && is_uext_icmp(a)) {
                    return true;
                }
            }
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } => {
                let c = args[0];
                let t = func.dfg.resolve_aliases(args[1]);
                let f = func.dfg.resolve_aliases(args[2]);
                if is_uext_icmp(c) && ((t == p && is_succ(p, f)) || (f == p && is_succ(p, t))) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// `PLIRON_PUNROLL_FILL=1` (opt-in): a pure splat fill — every memory
/// effect in the chain a store of a loop-invariant value, no loads, no
/// calls — unrolls even when its trip count is unknown. The stores of K
/// copies are independent, the amortized control flow is the loop's whole
/// cost (`vec![elem; n]`/`extend_with` fills: ~7 insts/element rolled,
/// LLVM compiles them ~3), and nothing else in the body can degrade.
fn fill_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_FILL", "1"));
    *ON
}

/// Every memory effect in `chain` is a store of a loop-invariant value.
/// An in-body `iconst` is invariant (it rematerializes); anything else
/// defined in the loop is not.
fn pure_fill(func: &Function, body: &FxHashSet<Block>, chain: &[Block]) -> bool {
    let mut stores = 0u32;
    for &b in chain {
        for i in func.layout.block_insts(b) {
            let data = &func.dfg.insts[i];
            let op = data.opcode();
            if op.is_terminator() {
                continue;
            }
            if let InstructionData::Store { args, .. } = data {
                let v = func.dfg.resolve_aliases(args[0]);
                let invariant = iconst(func, v).is_some()
                    || crate::loopidiom::def_block(func, v).is_none_or(|d| !body.contains(&d));
                if !invariant {
                    return false;
                }
                stores += 1;
                continue;
            }
            if op.can_store()
                || op.can_load()
                || op.is_call()
                || op.can_trap()
                || op.other_side_effects()
            {
                return false;
            }
        }
    }
    stores > 0
}

/// `eb` is ordinary code: not a cold block and not a trap stub.
///
/// A loop that leaves through a data test into warm code is a search
/// (`position`, `take_while(..).count()`, `any`): the trip test the
/// unroll amortizes is one exit of several, every copy keeps the data
/// test, and the trip count is whatever the data says — for
/// pulldown-cmark's scanners (`scan_ch_repeat`, `scan_while`,
/// `tests/parity/closing.rs`, `tests/parity/scan_while.rs`) a trip or
/// two, so each run pays the group guard and falls into the scalar
/// tail: `closing` grew from 91 to 283 instructions and the program
/// executed 0.6% more. Without a measured trip count such loops stay
/// rolled (LLVM's runtime unroller also refuses multi-exit loops unless
/// the other exits are cold). Exits to cold blocks (bounds-check
/// panics) are not searches and unroll as before.
fn warm_exit(func: &Function, eb: Block) -> bool {
    !func.layout.is_cold(eb)
        && func
            .layout
            .last_inst(eb)
            .is_none_or(|t| !matches!(func.dfg.insts[t].opcode(), Opcode::Trap))
}

macro_rules! wbail {
    ($name:expr, $h:expr, $why:expr) => {{
        if debug() {
            if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "punroll {} block{}: {}", $name, $h.as_u32(), $why) };
        }
        return None;
    }};
}

/// An out-of-body edge target whose dominance cone is cloned once
/// (shared by every copy's exit edge) when the cone uses loop values —
/// the clone root's appended params carry each edge's own bindings.
struct ExitCone {
    /// Exit-edge target.
    seblk: Block,
    /// Loop values used inside `seblk`'s dominance cone, in the order
    /// they become clone-root params (empty ⇒ edge retargets the
    /// original block, no clone needed).
    lvals: Vec<Value>,
    /// Dominance cone blocks in emission (RPO) order, cone clones, and
    /// the clone root when `lvals` is non-empty.
    corder: Vec<Block>,
    cmap: FxHashMap<Block, Block>,
    clone_root: Option<Block>,
}

/// A mid-chain `brif` in the linear chain: one dest continues the chain,
/// the other leaves the body (a side exit — bounds-check panic edge, or
/// the loop's own exit when the counting test sits mid-chain).
struct SideExit {
    /// Index in `chain` of the block whose `brif` exits.
    pos: usize,
    /// In-body `brif` edge (to `chain[pos+1]`).
    cont_bc: BlockCall,
    /// Out-of-body `brif` edge (the side exit).
    exit_bc: BlockCall,
    /// Position (0/1) of the exit dest in the original `brif`.
    epos: usize,
    cone: ExitCone,
}

struct Walk {
    body: FxHashSet<Block>,
    chain: Vec<Block>,
    mid_exits: Vec<SideExit>,
    latch: Block,
    /// `jump`-latch rotated loop: the latch is a plain `jump h` and h's
    /// own `brif` (a pos-0 side exit) is the counting test. `false` for
    /// brif-latch do-while loops. A `brif`-latch whose non-h dest leaves
    /// the body is also rotated — the counting test sits on h the same
    /// way, and the latch brif plays the data-exit's role (`latch_exit`).
    rotated: bool,
    /// Conditional backedge: the latch `brif -> h | exit` of a rotated
    /// loop (`while p != end && f(p)`) — its exit arm is a per-copy
    /// side exit like `mid_exits`, but at the chain's last position so
    /// its continue edge binds the next copy's header params.
    latch_exit: Option<SideExit>,
}

/// Walk the linear chain `h -> .. -> latch`: `jump` steps land on a fresh
/// in-body block; a mid-chain `brif` is allowed when exactly one dest is
/// a fresh in-body block (the loop continues) and the other leaves the
/// body. The `brif` whose dest is `h` is the latch (do-while); a `jump h`
/// latch marks a rotated while-loop. Anything else, any extra body
/// block, or a cold block disqualifies.
fn walk(
    func: &Function,
    _cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: cranelift_codegen::loop_analysis::Loop,
    h: Block,
    name: &str,
) -> Option<Walk> {
    if !dt.is_reachable(h) || func.layout.is_cold(h) {
        wbail!(name, h, "header unreachable/cold");
    }
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    let mut chain = vec![h];
    let mut mid_exits: Vec<SideExit> = Vec::new();
    let mut latch_exit = None;
    let latch;
    let mut rotated = false;
    loop {
        let cur = *chain.last().unwrap();
        if func.layout.is_cold(cur) {
            wbail!(name, h, "cold block in chain");
        }
        let t = func.layout.last_inst(cur)?;
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                let nb = destination.block(&func.dfg.value_lists);
                if nb == h {
                    latch = cur;
                    rotated = true;
                    break;
                }
                if !body.contains(&nb) || chain.contains(&nb) {
                    wbail!(name, h, "nonlinear chain");
                }
                chain.push(nb);
                if chain.len() > MAX_CHAIN {
                    wbail!(name, h, "chain too long");
                }
            }
            InstructionData::Brif { .. } => {
                let dests: Vec<BlockCall> = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .to_vec();
                let d0 = dests[0].block(&func.dfg.value_lists);
                let d1 = dests[1].block(&func.dfg.value_lists);
                if d0 == h || d1 == h {
                    latch = cur;
                    // Conditional-backedge candidate: the latch's other
                    // arm leaves the body. A pos-0 side exit (the top
                    // test) makes this the rotated `while count && data`
                    // shape — `run_loop` arbitrates; without one it is
                    // the ordinary do-while (latch test = count test).
                    let (hb, eb, epos) = if d0 == h {
                        (0, 1, 1)
                    } else {
                        (1, 0, 0)
                    };
                    if !body.contains(&dests[eb].block(&func.dfg.value_lists)) {
                        latch_exit = Some(SideExit {
                            pos: chain.len() - 1,
                            cont_bc: dests[hb],
                            exit_bc: dests[eb],
                            epos,
                            cone: ExitCone {
                                seblk: dests[eb].block(&func.dfg.value_lists),
                                lvals: Vec::new(),
                                corder: Vec::new(),
                                cmap: FxHashMap::default(),
                                clone_root: None,
                            },
                        });
                    }
                    break;
                }
                let (cont_bc, exit_bc, epos) = if body.contains(&d0) && !body.contains(&d1) {
                    (dests[0], dests[1], 1)
                } else if body.contains(&d1) && !body.contains(&d0) {
                    (dests[1], dests[0], 0)
                } else {
                    wbail!(name, h, "nonlinear chain");
                };
                let nb = cont_bc.block(&func.dfg.value_lists);
                if chain.contains(&nb) {
                    wbail!(name, h, "nonlinear chain");
                }
                mid_exits.push(SideExit {
                    pos: chain.len() - 1,
                    cont_bc,
                    exit_bc,
                    epos,
                    cone: ExitCone {
                        seblk: exit_bc.block(&func.dfg.value_lists),
                        lvals: Vec::new(),
                        corder: Vec::new(),
                        cmap: FxHashMap::default(),
                        clone_root: None,
                    },
                });
                chain.push(nb);
                if chain.len() > MAX_CHAIN {
                    wbail!(name, h, "chain too long");
                }
            }
            _ => wbail!(name, h, "unhandled terminator"),
        }
    }
    if body.len() != chain.len() {
        wbail!(name, h, "extra body blocks");
    }
    Some(Walk {
        body,
        chain,
        mid_exits,
        latch,
        rotated,
        latch_exit,
    })
}

/// The counting-test probe shared by the do-while latch read and the
/// rotated top-test read: `test_i` must be a `brif` on an icmp whose
/// `texit_bc` edge leaves the body, and the normalized continue cond
/// must satisfy `find_count` over `back_bc`'s rebinding args. `None` on
/// any mismatch — callers arbitrate between the rotated and do-while
/// readings without diagnostics.
fn probe_count(
    func: &Function,
    body: &FxHashSet<Block>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    test_i: Inst,
    texit_bc: BlockCall,
    tcpos: usize,
    back_bc: BlockCall,
) -> Option<(Cnt, Vec<Value>, Vec<Value>)> {
    if body.contains(&texit_bc.block(&func.dfg.value_lists)) {
        return None;
    }
    let InstructionData::Brif { arg: c, .. } = func.dfg.insts[test_i] else {
        return None;
    };
    let ci = func.dfg.resolved_value_def(c).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [x, y],
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    let cond = if tcpos == 0 { cond } else { cond.complement() };
    let hparams = func.dfg.block_params(h).to_vec();
    let cont_args: Vec<Value> = back_bc
        .args(&func.dfg.value_lists)
        .filter_map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect();
    if cont_args.len() != hparams.len() {
        return None;
    }
    let cnt = find_count(func, h, body, cfg, dt, x, y, cond, &hparams, &cont_args)?;
    Some((cnt, hparams, cont_args))
}

/// The counted continue-test search: `a cc bound` where `a` is
/// `param + d`, `param` stepping `+s` along the backedge (`cont_args`),
/// `bound` loop-invariant. Shared by the latch test (do-while), h's top
/// brif (rotated), and mid-chain exits being sunk to the latch.
fn find_count(
    func: &Function,
    h: Block,
    body: &FxHashSet<Block>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    x: Value,
    y: Value,
    cond: IntCC,
    hparams: &[Value],
    cont_args: &[Value],
) -> Option<Cnt> {
    for (a, b, cc) in [(x, y, cond), (y, x, cond.swap_args())] {
        let (le, signed, eq) = match cc {
            IntCC::UnsignedLessThan => (false, false, false),
            IntCC::UnsignedLessThanOrEqual => (true, false, false),
            IntCC::SignedLessThan => (false, true, false),
            IntCC::SignedLessThanOrEqual => (true, true, false),
            // `p != bound` continue: same monotone-counter counting as
            // `latch_count`'s eq form — the strict unsigned guard in
            // `guard` keeps mid-group `== bound` exits impossible.
            IntCC::NotEqual => (false, false, true),
            _ => continue,
        };
        let (pidx, d, base) = match affine_param(func, h, a) {
            Some((pidx, d)) => (pidx, d, None),
            None if eq && pliron_cfg::env_is("PLIRON_PUNROLL_BASEINV", "1") => {
                let Some((pidx, d, bv)) = affine_with_inv(func, cfg, dt, h, body, a) else {
                    continue;
                };
                (pidx, d, Some(bv))
            }
            None => continue,
        };
        let pty = func.dfg.value_type(hparams[pidx]);
        if !pty.is_int() || pty.bits() < 16 || pty.bits() > 64 {
            continue;
        }
        // Step: p's backedge value must be `p + s`, s a positive const.
        let Some(bi) = func.dfg.value_def(cont_args[pidx]).inst() else {
            continue;
        };
        let mut step = None;
        if let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = func.dfg.insts[bi]
        {
            for (px, sc) in [(args[0], args[1]), (args[1], args[0])] {
                if param_idx(func, h, px) == Some(pidx)
                    && let Some(s) = iconst(func, sc)
                    && s > 0
                {
                    step = Some(s);
                }
            }
        }
        let Some(step) = step else { continue };
        // Bound must be loop-invariant: defined outside the body, or a header
        // param passed back unchanged (usable at hu as hu's own param).
        let b = func.dfg.resolve_aliases(b);
        let mut bpidx = None;
        if let Some(bi) = func.dfg.value_def(b).inst() {
            let Some(bb) = func.layout.inst_block(bi) else {
                continue;
            };
            if body.contains(&bb) {
                continue;
            }
            // Its def must dominate every entry edge into the loop.
            if !cfg
                .pred_iter(h)
                .filter(|p| !body.contains(&p.block))
                .all(|p| dt.try_dominates(bi, p.inst, &func.layout))
            {
                continue;
            }
        } else {
            match func.dfg.value_def(b) {
                // Bound is a header param passed back unchanged on the
                // backedge (usable at hu as hu's own param).
                cranelift_codegen::ir::ValueDef::Param(bb, q) if bb == h && cont_args[q] == b => {
                    bpidx = Some(q);
                }
                // A param of any other block dominating h — e.g. a slice
                // `len` arriving as an entry-block param — is likewise
                // loop-invariant and usable at hu. (An in-body block can
                // never dominate the header, so loop-carried values are
                // still rejected.)
                cranelift_codegen::ir::ValueDef::Param(bb, _)
                    if bb != h && dt.try_dominates(bb, h, &func.layout) => {}
                _ => continue,
            }
        }
        return Some(Cnt {
            pidx,
            d,
            step,
            bound: b,
            bpidx,
            le,
            signed,
            eq,
            base,
        });
    }
    None
}

/// Canonicalize a mid-chain counting exit into the latch — `bcheck`/
/// `sameargs` leave a `brif const -> h` dead latch behind the real trip
/// test sitting mid-chain (`h: check; body; brif iv<n -> next | exit;
/// next: iv'; brif 1 -> h | cold`). Moving the test to the latch gives
/// jam and unroll the canonical do-while shape:
///
/// ```text
/// chain[p]:   jump chain[p+1](cont args)          (exit edge drops)
/// latch:      brif test -> h(back args) | exit(exit args)
/// ```
///
/// Only applies when the latch's taken edge is provably `h` (const cond)
/// — its other edge is dead and safe to drop — and the trailing blocks
/// are speculatable (they now run on the iteration the test fails).
fn sink_test(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: cranelift_codegen::loop_analysis::Loop,
    h: Block,
    name: &str,
) -> bool {
    let Some(w) = walk(func, cfg, dt, la, lp, h, name) else {
        return false;
    };
    if w.rotated {
        return false;
    }
    let lt = func.layout.last_inst(w.latch).unwrap();
    let InstructionData::Brif { arg: c_l, .. } = func.dfg.insts[lt] else {
        return false;
    };
    let Some(k) = iconst(func, c_l) else {
        return false;
    };
    let ldests: Vec<BlockCall> = func.dfg.insts[lt]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .to_vec();
    // `brif k` takes dests[0] when k != 0.
    let taken = if k != 0 { 0 } else { 1 };
    if ldests[taken].block(&func.dfg.value_lists) != h {
        return false;
    }
    let back_bc = ldests[taken];
    let hparams = func.dfg.block_params(h).to_vec();
    let cont_args: Vec<Value> = back_bc
        .args(&func.dfg.value_lists)
        .filter_map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect();
    if cont_args.len() != hparams.len() {
        return false;
    }
    for e in &w.mid_exits {
        let te = func.layout.last_inst(w.chain[e.pos]).unwrap();
        let InstructionData::Brif { arg: c, .. } = func.dfg.insts[te] else {
            continue;
        };
        let Some(ci) = func.dfg.resolved_value_def(c).inst() else {
            continue;
        };
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args: [x, y],
        } = func.dfg.insts[ci]
        else {
            continue;
        };
        // Normalize cond to "true -> continue" (cont sits at 1 - epos).
        let cond = if e.epos == 1 { cond } else { cond.complement() };
        if find_count(func, h, &w.body, cfg, dt, x, y, cond, &hparams, &cont_args).is_none() {
            continue;
        }
        // The trailing chain must be speculatable — it now executes on
        // the iteration the test fails.
        let ok = w.chain[e.pos + 1..].iter().all(|&b| {
            func.layout.block_insts(b).all(|i| {
                let op = func.dfg.insts[i].opcode();
                op.is_terminator()
                    || !(op.can_load()
                        || op.can_store()
                        || op.can_trap()
                        || op.other_side_effects())
            })
        });
        if !ok {
            return false;
        }
        // Splice: chain[e.pos]'s brif becomes a jump over its cont edge;
        // the latch re-tests `c` — continue to h on the same polarity the
        // mid-exit used, exit on the moved exit edge.
        let cargs: Vec<BlockArg> = e.cont_bc.args(&func.dfg.value_lists).collect();
        let cblk = e.cont_bc.block(&func.dfg.value_lists);
        func.replace(te).jump(cblk, &cargs);
        let eargs: Vec<BlockArg> = e.exit_bc.args(&func.dfg.value_lists).collect();
        let eblk = e.exit_bc.block(&func.dfg.value_lists);
        let bargs: Vec<BlockArg> = back_bc.args(&func.dfg.value_lists).collect();
        if e.epos == 0 {
            func.replace(lt).brif(c, eblk, &eargs, h, &bargs);
        } else {
            func.replace(lt).brif(c, h, &bargs, eblk, &eargs);
        }
        if debug() {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::punroll", "punroll {name} block{}: sunk mid-chain test", h.as_u32())
            };
        }
        return true;
    }
    false
}

/// Analyze `seblk`'s dominance cone for the shared exit-clone
/// treatment: collect the loop values it references and the cone's
/// blocks. `Err(why)` when the cone is unclonable or over budget;
/// `Ok` with empty `lvals` when the cone is clean (edges retarget the
/// original block — no clone needed).
fn analyze_exit_cone(
    func: &Function,
    body: &FxHashSet<Block>,
    dt: &DominatorTree,
    lvals: &FxHashSet<Value>,
    seblk: Block,
    clone_insts: &mut usize,
) -> Result<ExitCone, &'static str> {
    let mut cone = ExitCone {
        seblk,
        lvals: Vec::new(),
        corder: Vec::new(),
        cmap: FxHashMap::default(),
        clone_root: None,
    };
    let scone: Vec<Block> = func
        .layout
        .blocks()
        .filter(|&b| !body.contains(&b) && dt.is_reachable(b) && dt.block_dominates(seblk, b))
        .collect();
    let mut lset: FxHashSet<Value> = FxHashSet::default();
    let mut elvals: Vec<Value> = Vec::new();
    let mut sconebad = false;
    let mut reenters = false;
    let mut sinsts = 0usize;
    for &cb in &scone {
        for i in func.layout.block_insts(cb) {
            sinsts += 1;
            for v in func.dfg.inst_values(i) {
                let v = func.dfg.resolve_aliases(v);
                if lvals.contains(&v) && lset.insert(v) {
                    elvals.push(v);
                }
            }
            let op = func.dfg.insts[i].opcode();
            if matches!(
                op,
                Opcode::TryCall | Opcode::TryCallIndirect | Opcode::BrTable
            ) {
                sconebad = true;
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        let v = func.dfg.resolve_aliases(v);
                        if lvals.contains(&v) && lset.insert(v) {
                            elvals.push(v);
                        }
                    }
                }
                if body.contains(&bc.block(&func.dfg.value_lists)) {
                    reenters = true;
                }
            }
        }
    }
    if elvals.is_empty() {
        return Ok(cone);
    }
    // Re-entry matters only once the cone is cloned: an uncloned cone's
    // edges still reach the rolled loop through its normal entries.
    if reenters {
        return Err("exit cone re-enters loop");
    }
    if sconebad || scone.len() > 8 || sinsts > 48 {
        return Err("side-exit cone too big");
    }
    *clone_insts += sinsts;
    if *clone_insts > 96 {
        return Err("side-exit clone budget");
    }
    cone.lvals = elvals;
    cone.corder = scone;
    Ok(cone)
}

/// Emit the shared cone clone for every exit that needs one, deduped by
/// `seblk` (equal cones share a clone). The clone root takes the cone's
/// loop values as appended params so each copy's exit edge carries its
/// own bindings. Contents are emitted immediately — the clone's value
/// map is self-contained (loop values arrive only through the root
/// params).
fn emit_exit_cones(func: &mut Function, h: Block, exits: &mut [&mut ExitCone]) {
    let mut seen_se: FxHashMap<Block, usize> = FxHashMap::default();
    for ei in 0..exits.len() {
        if exits[ei].lvals.is_empty() {
            continue;
        }
        if let Some(&first) = seen_se.get(&exits[ei].seblk) {
            let (lvals, corder, cmap, root) = {
                let f = &exits[first];
                (
                    f.lvals.clone(),
                    f.corder.clone(),
                    f.cmap.clone(),
                    f.clone_root,
                )
            };
            let e = &mut exits[ei];
            e.lvals = lvals;
            e.corder = corder;
            e.cmap = cmap;
            e.clone_root = root;
            continue;
        }
        seen_se.insert(exits[ei].seblk, ei);
        let e = &mut exits[ei];
        let cset: FxHashSet<Block> = e.corder.iter().copied().collect();
        e.corder = cone_rpo(func, e.seblk, &cset);
        let cold = func.layout.is_cold(e.seblk);
        for (bi, &b) in e.corder.clone().iter().enumerate() {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            if bi == 0 {
                // RPO root == seblk: appended params carry the loop
                // values this copy's exit edge binds.
                for &lv in &e.lvals {
                    let ty = func.dfg.value_type(lv);
                    func.dfg.append_block_param(nb, ty);
                }
            }
            func.layout.insert_block(nb, h);
            if cold && func.layout.is_cold(b) {
                func.layout.set_cold(nb);
            }
            e.cmap.insert(b, nb);
        }
        e.clone_root = Some(e.cmap[&e.seblk]);
        let root = e.clone_root.unwrap();
        let orig_arity = func.dfg.block_params(e.seblk).len();
        let mut xmap: FxHashMap<Value, Value> = FxHashMap::default();
        for (i, &lv) in e.lvals.iter().enumerate() {
            xmap.insert(lv, func.dfg.block_params(root)[orig_arity + i]);
        }
        emit_cone_clone(func, &e.corder, &e.cmap, &mut xmap);
    }
}

/// Outside uses of body values must stay inside each exit's own cone.
/// An unrolled copy's exit clone binds the loop values used inside it,
/// but its forward edges land on original blocks: from there the peeled
/// path travels un-cloned code. Any ambient use of a body value
/// reachable from an exit target without re-entering the body must
/// therefore be dominated by that target — otherwise a peeled copy can
/// reach the use without the defining inst ever running (most often an
/// alias or live-out value pointing back into the body).
fn exit_continuations_ok(
    func: &Function,
    body: &FxHashSet<Block>,
    dt: &DominatorTree,
    lvals: &FxHashSet<Value>,
    targets: &[Block],
) -> bool {
    let ambient = |func: &Function, b: Block| -> bool {
        for i in func.layout.block_insts(b) {
            if func
                .dfg
                .inst_values(i)
                .any(|v| lvals.contains(&func.dfg.resolve_aliases(v)))
            {
                return true;
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc.args(&func.dfg.value_lists).any(|a| {
                    matches!(a, BlockArg::Value(v) if lvals.contains(&func.dfg.resolve_aliases(v)))
                }) {
                    return true;
                }
            }
        }
        false
    };
    for &tgt in targets {
        let mut seen: FxHashSet<Block> = FxHashSet::default();
        let mut stack = vec![tgt];
        while let Some(b) = stack.pop() {
            if body.contains(&b) || !seen.insert(b) || !dt.is_reachable(b) {
                continue;
            }
            if seen.len() > 512 {
                return false; // exit continuation too big
            }
            if !dt.block_dominates(tgt, b) && ambient(func, b) {
                return false; // body value used outside exit cones
            }
            for i in func.layout.block_insts(b) {
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    stack.push(bc.block(&func.dfg.value_lists));
                }
            }
        }
    }
    true
}

/// Emit the unrolled-loop guard at `hu`: iteration budget `bound - a0`
/// must cover copies 0..K-2's entry tests (i.e. `a_{K-2} cc bound`),
/// evaluated wide so it can't wrap. Branches to `uf` (unrolled body) on
/// success and `h` (scalar remainder) otherwise.
///
/// For unsigned counters the whole budget test folds to one compare:
/// `a0 < bound && bound - a0 > L` ⟺ `a0 < bound - min(bound, L)` where
/// `L = (K-2)*step` (`L-1` for `<=` latches — `a0 <= bound - L` ⟺
/// `a0 < bound - (L-1)`). `stop` is loop-invariant, so it arrives as a
/// trailing `hu` param materialized on each entry edge — matching the
/// `cmp; jb` guard LLVM emits against a precomputed bound.
fn emit_trip_guard(
    func: &mut Function,
    hu: Block,
    uf: Block,
    h: Block,
    cnt: &Cnt,
    ity: Type,
    wty: Type,
    k: i64,
    stop: Option<Value>,
) {
    let huparams = func.dfg.block_params(hu).to_vec();
    let mut pos = FuncCursor::new(func).at_bottom(hu);
    let boundv = match cnt.bpidx {
        Some(q) => huparams[q],
        None => cnt.bound,
    };
    let a0 = match cnt.base {
        Some(b) => pos.ins().iadd(huparams[cnt.pidx], b),
        None => huparams[cnt.pidx],
    };
    let a0 = if cnt.d == 0 {
        a0
    } else {
        let dc = pos.ins().iconst(ity, cnt.d);
        pos.ins().iadd(a0, dc)
    };
    // Exit-on-eq latches reduce to the strict unsigned test: a monotone
    // counter below the bound can't equal it.
    let (le, signed) = if cnt.eq {
        (false, false)
    } else {
        (cnt.le, cnt.signed)
    };
    // The `stop` param rides the backedge unchanged; the uf/h edges get
    // only the original params.
    let args: Vec<BlockArg> = huparams[..huparams.len() - stop.is_some() as usize]
        .iter()
        .map(|&v| v.into())
        .collect();
    if !signed && let Some(sv) = stop {
        let ok = pos.ins().icmp(IntCC::UnsignedLessThan, a0, sv);
        pos.ins().brif(ok, uf, &args, h, &args);
        return;
    }
    let cc = match (signed, le) {
        (true, true) => IntCC::SignedLessThanOrEqual,
        (true, false) => IntCC::SignedLessThan,
        (false, true) => IntCC::UnsignedLessThanOrEqual,
        (false, false) => IntCC::UnsignedLessThan,
    };
    let ok1 = pos.ins().icmp(cc, a0, boundv);
    let (a0w, bw) = if wty != ity && signed {
        (pos.ins().sextend(wty, a0), pos.ins().sextend(wty, boundv))
    } else if wty != ity {
        (pos.ins().uextend(wty, a0), pos.ins().uextend(wty, boundv))
    } else {
        (a0, boundv)
    };
    let rem = pos.ins().isub(bw, a0w);
    let lim = pos.ins().iconst(wty, (k - 2) * cnt.step);
    let ok2 = pos.ins().icmp(
        if le {
            IntCC::UnsignedGreaterThanOrEqual
        } else {
            IntCC::UnsignedGreaterThan
        },
        rem,
        lim,
    );
    let ok = pos.ins().band(ok1, ok2);
    pos.ins().brif(ok, uf, &args, h, &args);
}

/// Redirect every outside-the-loop entry edge from `h` to `hu`. When the
/// guard uses a `stop` param, the edge gains `bound - umin(bound, C)`
/// materialized ahead of the branch — loop-invariant, so the unrolled
/// header tests it once per group instead of re-deriving the budget.
fn redirect_entries(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    body: &FxHashSet<Block>,
    h: Block,
    hu: Block,
    stop: Option<(&Cnt, i64, Type)>,
) {
    let entries: Vec<(Block, Inst)> = cfg
        .pred_iter(h)
        .filter(|p| !body.contains(&p.block))
        .map(|p| (p.block, p.inst))
        .collect();
    for (_pb, pi) in entries {
        let dfg = &mut func.dfg;
        let ndest = dfg.insts[pi]
            .branch_destination(&dfg.jump_tables, &dfg.exception_tables)
            .len();
        for slot in 0..ndest {
            let retarget = func.dfg.insts[pi]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[slot]
                .block(&func.dfg.value_lists)
                == h;
            if !retarget {
                continue;
            }
            let mut args: Vec<BlockArg> = func.dfg.insts[pi]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[slot]
                .args(&func.dfg.value_lists)
                .collect();
            if let Some((cnt, k, ity)) = stop {
                // `bound`'s def dominates `h`, so it dominates every entry
                // pred — materializing here is always legal.
                let bv = match cnt.bpidx {
                    Some(q) => match args.get(q) {
                        Some(BlockArg::Value(v)) => func.dfg.resolve_aliases(*v),
                        // Edge doesn't bind bound-param q (a stale or
                        // narrowed edge). `h` still exists and handles
                        // entries the group guard didn't cover, so
                        // leaving this one pointed at `h` stays correct.
                        _ => continue,
                    },
                    None => func.dfg.resolve_aliases(cnt.bound),
                };
                // `<=` latches need `a0 <= bound - L` ⟺ `a0 < bound - (L-1)`.
                let c = (k - 2) * cnt.step - (cnt.le && !cnt.eq) as i64;
                let sv = {
                    let mut pos = FuncCursor::new(&mut *func).at_inst(pi);
                    let cc = pos.ins().iconst(ity, c);
                    let mn = pos.ins().umin(bv, cc);
                    pos.ins().isub(bv, mn)
                };
                args.push(sv.into());
            }
            let dfg = &mut func.dfg;
            let bc = &mut dfg.insts[pi]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[slot];
            *bc = BlockCall::new(hu, args.iter().copied(), &mut dfg.value_lists);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: cranelift_codegen::loop_analysis::Loop,
    h: Block,
    name: &str,
    trip: Option<u64>,
    wasm: bool,
) -> Option<()> {
    macro_rules! bail {
        ($why:expr) => {{
            if debug() {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "punroll {name} block{}: {}", h.as_u32(), $why) };
            }
            return None;
        }};
    }
    let Walk {
        chain,
        mut mid_exits,
        latch,
        rotated,
        mut latch_exit,
        body,
    } = walk(func, cfg, dt, la, lp, h, name)?;
    // `PLIRON_PUNROLL_VEC=1`: allow unrolling loops that touch vector
    // values. The `loop_uses_vectors` rationale assumes vector work is
    // already vf-wide in the element domain — but a streaming-store loop
    // (cubecl memory_write: 2x256b stores/iter) still amortizes its loop
    // overhead exactly like LLVM's 4x unroll of the same loop.
    let vec_loop = loop_uses_vectors(func, &chain);
    // `PLIRON_PUNROLL_COUNTED_VEC`: `=1` float-lane loops, `=2` any.
    let cvec = match counted_vec_mode() {
        1 => vec_loop && loop_uses_float_vectors(func, &chain),
        2 => vec_loop,
        _ => false,
    };
    if vec_loop
        && !vec_on()
        && !cvec
        && !(fill_on() && pure_fill(func, &body, &chain))
    {
        bail!("vector-typed loop");
    }
    if !vec_loop && no_vecepi_on() && is_vec_epilogue(func, cfg, la, lp, h) {
        bail!("vector loop scalar epilogue");
    }
    let n_insts = body_insts(func, &chain);
    let rot_ok = pliron_cfg::env_is("PLIRON_PUNROLL_ROT", "1")
        && chain.len() <= 2
        && mid_exits.len() <= usize::from(rotated)
        && n_insts <= 96
        && rot_params(func, h, latch) >= 4;
    let Some(k) = unroll_width(n_insts).or(rot_ok.then_some(UNROLL_BIG)) else {
        bail!("body too big");
    };
    let Some(k) = cap_unroll(k, trip) else {
        bail!("measured trip below 2");
    };
    if !body_insts_clonable(func, &chain) {
        bail!("unclonable inst");
    }

    // Rotated: h's `brif test -> body | exit` is the counting test — pop
    // it out of `mid_exits` (it plays the do-while latch's role, not a
    // side exit's). The chain's `jump h` is the backedge: its args re-bind
    // h's params for the next iteration, exactly like the do-while
    // latch's `cont` edge. A conditional backedge (`brif -> h | exit`,
    // `latch_exit` set) with a pos-0 side exit is the same rotated shape
    // — promote it provisionally: if the pos-0 test is not affine-counted
    // the loop demotes back to do-while (latch test = count test).
    let mut rotated = rotated;
    let promoted = !rotated
        && latch_exit.is_some()
        && mid_exits.first().map(|e| e.pos) == Some(0);
    if promoted {
        rotated = true;
    }
    let mut top_test = if rotated {
        if mid_exits.first().map(|e| e.pos) != Some(0) {
            bail!("rotated loop without top test");
        }
        Some(mid_exits.remove(0))
    } else {
        None
    };

    let lt = func.layout.last_inst(latch).unwrap();
    // `test_i`/`texit_bc`/`tcpos`: the counting-test brif and its edges —
    // the latch brif for do-while loops, h's own brif for rotated ones
    // (tcpos = position of the continue dest). `back_bc`: the call whose
    // args re-bind h's params on the backedge — the latch `cont` edge, the
    // condback latch's h edge, or the rotated `jump h` call.
    let mut demoted = false;
    let (texit_bc, tcpos, back_bc, cnt, hparams) = loop {
        let (ti, te, tp, bb) = if rotated {
            let tt = top_test.as_ref().unwrap();
            (
                func.layout.last_inst(h).unwrap(),
                tt.exit_bc,
                1 - tt.epos,
                match latch_exit.as_ref() {
                    Some(e) => e.cont_bc,
                    None => func.dfg.insts[lt].branch_destination(
                        &func.dfg.jump_tables,
                        &func.dfg.exception_tables,
                    )[0],
                },
            )
        } else {
            let dests: Vec<BlockCall> = func.dfg.insts[lt]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            let Some(cpos) = dests
                .iter()
                .position(|bc| bc.block(&func.dfg.value_lists) == h)
            else {
                bail!("no backedge dest");
            };
            (lt, dests[1 - cpos], cpos, dests[cpos])
        };
        match probe_count(func, &body, cfg, dt, h, ti, te, tp, bb) {
            Some((cnt, hparams, _)) => break (te, tp, bb, cnt, hparams),
            None if promoted && !demoted => {
                mid_exits.insert(0, top_test.take().unwrap());
                rotated = false;
                latch_exit = None;
                demoted = true;
            }
            None => bail!("no counting test"),
        }
    };
    // A proved small exact trip is a full peel, not a runtime unroll:
    // unrolling first puts the whole bounded trip behind a group guard
    // that only the maximum-length iteration enters and leaves the common
    // shorter trips in the rolled residual (arrayvec's `0..x%9` pushes).
    // Ask `run` for the peel while the original rotated shape and its
    // constant entry IV are still intact.
    if exactfull_trip(func, cfg, dt, h, &cnt, n_insts).is_some()
        && !PEELED.with(|s| s.borrow().contains(&h))
    {
        WANT_PEEL.with(|c| c.set(true));
        bail!("peel exact small trip");
    }
    let exit_bc = texit_bc;
    // `PLIRON_PUNROLL_DWLATCH=1` (default off): in a do-while (not
    // rotated) the latch's conditional backedge is the counting test
    // itself, which the group guard covers for copies 0..K-2. `walk`
    // still records it as `latch_exit`, and the copy emission then keeps
    // it in every copy as if it were a data test: `contains_rng`'s
    // `filter().count()` paid the guard plus a compare and branch per
    // element. Dropping it gives the fused shape: one test per group.
    if !rotated && latch_exit.is_some() && dw_latch_on() {
        latch_exit = None;
    }
    // A plain counted loop (no retained exit) of unknown length: with
    // neither a measured trip count nor a constant one of at least two
    // groups it stays rolled (`PLIRON_PUNROLL_COUNTED=1` unrolls it as
    // before). The group guard is paid on every entry and only loops
    // that run long earn it back; LLVM's generic aarch64 and x86-64
    // builds do not runtime-unroll these either. Exact counts with the
    // rule: rust-protobuf -0.48M (prost's `encode` loops over a
    // message's few fields), rust-html-rewriter -0.38M, pulldown-cmark
    // and rust-json 0, regex +0.08M.
    // `PLIRON_PUNROLL_COUNTED_WASM=K` (wasm only, default off): such a
    // loop unrolls K wide instead of staying rolled. LLVM's wasm32 build
    // does interleave these by 2 (`contains_rng`'s `filter().count()`:
    // two elements per counted test, against our one test per element).
    let wk = if wasm { counted_wasm_k() } else { 0 };
    let mut k = k;
    if !rotated && mid_exits.is_empty() && trip.is_none() && !counted_on() {
        let known = (|| {
            if cnt.base.is_some() {
                return None;
            }
            let iv0 = crate::loopidiom::entry_arg(func, cfg, dt, h, cnt.pidx)?;
            if cnt.step <= 0 {
                return None;
            }
            if let (Some(a), Some(b)) = (iconst(func, iv0), iconst(func, cnt.bound)) {
                return Some(b.wrapping_sub(a).wrapping_sub(cnt.d) / cnt.step);
            }
            // Same-stack-slot / same-base constant-offset pointer range
            // (e.g. `for m in &[T; 40]`, `stack_addr ss + 0 .. stack_addr ss + 624`).
            if rot_ok {
                enum Root {
                    Slot(StackSlot),
                    Val(Value),
                }
                let base_off = |v: Value| -> (Root, i64) {
                    let mut cur = func.dfg.resolve_aliases(v);
                    let mut off = 0i64;
                    for _ in 0..8 {
                        let inst = match func.dfg.value_def(cur) {
                            cranelift_codegen::ir::ValueDef::Result(i, _) => i,
                            cranelift_codegen::ir::ValueDef::Param(pb, pi) => {
                                let mut preds = cfg.pred_iter(pb);
                                let Some(p0) = preds.next() else { break };
                                if preds.next().is_some() {
                                    break;
                                }
                                let Some(arg) = func.dfg.insts[p0.inst]
                                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                                    .iter()
                                    .find(|bc| bc.block(&func.dfg.value_lists) == pb)
                                    .and_then(|bc| bc.args(&func.dfg.value_lists).nth(pi))
                                    .and_then(|ba| ba.as_value())
                                else {
                                    break;
                                };
                                cur = func.dfg.resolve_aliases(arg);
                                continue;
                            }
                            _ => break,
                        };
                        match func.dfg.insts[inst] {
                            InstructionData::StackAddr {
                                opcode: Opcode::StackAddr,
                                stack_slot,
                                offset,
                            } => {
                                return (
                                    Root::Slot(stack_slot),
                                    off.wrapping_add(i64::from(i32::from(offset))),
                                );
                            }
                            InstructionData::Binary {
                                opcode: Opcode::Iadd,
                                args: [x, y],
                            } => {
                                if let Some(c) = iconst(func, y) {
                                    off = off.wrapping_add(c);
                                    cur = func.dfg.resolve_aliases(x);
                                    continue;
                                }
                                if let Some(c) = iconst(func, x) {
                                    off = off.wrapping_add(c);
                                    cur = func.dfg.resolve_aliases(y);
                                    continue;
                                }
                                break;
                            }
                            _ => break,
                        }
                    }
                    (Root::Val(cur), off)
                };
                let (ra, oa) = base_off(iv0);
                let (rb, ob) = base_off(cnt.bound);
                let same = match (ra, rb) {
                    (Root::Slot(s1), Root::Slot(s2)) => s1 == s2,
                    (Root::Val(v1), Root::Val(v2)) => v1 == v2,
                    _ => false,
                };
                if same {
                    let span = ob.wrapping_sub(oa);
                    let diff = span.wrapping_sub(cnt.d);
                    if span > 0 && diff >= 0 {
                        // Do-while (`!rotated`): `diff / step` backedges = `+ 1` total trips.
                        return Some(diff / cnt.step + 1);
                    }
                }
            }
            None
        })();
        if known.is_none_or(|t| t < 2 * k) {
            let fill = fill_on() && pure_fill(func, &body, &chain);
            let carry = counted_carry_on() && has_carry_step(func, h, latch, &chain);
            if wk < 2 && !fill && !cvec && !carry {
                bail!("counted loop of unknown length");
            }
            if wk >= 2 {
            // `PLIRON_PUNROLL_COUNTED_WASM_NOSTORE=1`: only loops that store
            // nothing (reductions and scans: `contains_rng`'s count,
            // `matmul`'s dot product). The bignum loops of dragon's
            // `format_exact` store a limb per iteration over a few limbs,
            // and `strwork` lost time when they unrolled.
            if nostore_on()
                && chain.iter().any(|&b| {
                    func.layout.block_insts(b).any(|i| func.dfg.insts[i].opcode().can_store())
                })
            {
                bail!("counted loop of unknown length that stores");
            }
            // `PLIRON_PUNROLL_COUNTED_WASM_FNMAX=N`: only in functions of at
            // most N instructions. Dragon's `format_exact` (thousands of
            // instructions, a dozen loops over a few bignum limbs) is what
            // `strwork` runs; its loops unrolled cost `strwork` 2-4 points,
            // peeled first or not, while the kernels' own loops sit in
            // small functions.
            let ni = func.dfg.num_insts();
            if pliron_cfg::tracing_on() && debug() {
                tracing::debug!(target: "pliron::punroll", "counted-wasm {name} block{}: {ni} insts", h.as_u32());
            }
            if counted_wasm_fnmax().is_some_and(|m| ni > m) {
                bail!("counted loop of unknown length in a big function");
            }
            // `PLIRON_PUNROLL_COUNTED_WASM_FNMIN=N` (opt-in): nor in
            // functions of fewer than N laid-out instructions. A small
            // leaf is a callee V8 inlines only up to 500 body bytes: the
            // unrolled bignum `add`/`sub` (596/586 bytes, rolled 213/193,
            // LLVM's 358/331) stay calls, 1.6x LLVM's time on a loop of
            // `Big32x40` subtractions, 0.94x rolled.
            if let Some(m) = counted_wasm_fnmin() {
                let laid: usize = func.layout.blocks().map(|b| func.layout.block_insts(b).count()).sum();
                if laid < m {
                    bail!("counted loop of unknown length in a small function");
                }
            }
            // `PLIRON_PUNROLL_PEELFIRST=1`: short trips keep the peel the
            // rolled loop would have had (`run` peels, then unrolls what
            // is left on the rescan).
            if peelfirst_on() && !PEELED.with(|s| s.borrow().contains(&h)) {
                WANT_PEEL.with(|c| c.set(true));
                bail!("peel first");
            }
            k = k.min(wk);
            }
        }
    }
    let mut k = match guard_cap(func, cfg, dt, h, &cnt, k, trip) {
        Ok(k) => k,
        Err(m) => bail!(format!("trip <= {m}")),
    };
    // A retained exit rides every copy — its test is per-copy work the
    // unroll cannot amortize, so the shared latch test is the only
    // saving. `PLIRON_PUNROLL_KEXIT=N` bounds the copied branch sites
    // (0/unset: no bound): montgomery's decrement/store loops regressed
    // ~5% at k=8 with one mid-exit each.
    let kept = mid_exits.len() + latch_exit.is_some() as usize;
    // (A do-while's `latch_exit` is its counting test, not a data exit.)
    if trip.is_none()
        && !search_on()
        && mid_exits
            .iter()
            .chain(latch_exit.iter().filter(|_| rotated))
            .any(|e| warm_exit(func, e.cone.seblk))
    {
        bail!("search loop: data exit to warm code");
    }
    if kept > 0
        && let Some(budget) = crate::env_get("PLIRON_PUNROLL_KEXIT")
            .or_else(|| wasm.then(|| crate::env_get("PLIRON_PUNROLL_KEXIT_WASM")).flatten())
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&b| b > 0)
    {
        k = (k as usize).min(budget / (kept + 1)).max(1) as i64;
        if k < 2 {
            bail!("kept-exit budget below 2");
        }
    }

    let ity = func.dfg.value_type(hparams[cnt.pidx]);
    // `bound - a0` must not wrap: <=32-bit counters widen to i64 (signed or
    // unsigned per cc); an i64 counter is kept narrow — a real loop can't
    // span >2^63 iterations.
    let wty = if ity.bits() <= 32 { types::I64 } else { ity };

    // Loop values may be referenced directly by code past the exit edge —
    // SSA defs that dominated those blocks via the loop's single exit edge.
    // Any such use lies in eblk's dominance cone. If the cone uses loop
    // values, the unrolled loop's exit clones the whole cone so the uses
    // bind to the last copy's defs. All bail checks precede emission.
    let mut lvals: FxHashSet<Value> = FxHashSet::default();
    for &p in &hparams {
        lvals.insert(p);
    }
    for &b in &chain {
        lvals.extend(func.dfg.block_params(b).iter().copied());
        for i in func.layout.block_insts(b) {
            lvals.extend(func.dfg.inst_results(i).iter().copied());
        }
    }
    let eblk = exit_bc.block(&func.dfg.value_lists);
    let cone: Vec<Block> = func
        .layout
        .blocks()
        .filter(|&b| !body.contains(&b) && dt.is_reachable(b) && dt.block_dominates(eblk, b))
        .collect();
    let mut needs_cone = false;
    let mut cone_bad = false;
    let mut reenters = false;
    let mut cone_insts = 0;
    for &cb in &cone {
        for i in func.layout.block_insts(cb) {
            cone_insts += 1;
            if func
                .dfg
                .inst_values(i)
                .any(|v| lvals.contains(&func.dfg.resolve_aliases(v)))
            {
                needs_cone = true;
            }
            let op = func.dfg.insts[i].opcode();
            if matches!(
                op,
                Opcode::TryCall | Opcode::TryCallIndirect | Opcode::BrTable
            ) {
                cone_bad = true;
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc.args(&func.dfg.value_lists).any(|a| {
                    matches!(a, BlockArg::Value(v) if lvals.contains(&func.dfg.resolve_aliases(v)))
                }) {
                    needs_cone = true;
                }
                if body.contains(&bc.block(&func.dfg.value_lists)) {
                    reenters = true;
                }
            }
        }
    }
    // A cone block re-entering the body is only unsafe once the cone is
    // cloned — its edge would bind this copy's values into the rolled
    // loop instead of the fresh entry args. With no clone, the edge
    // still reaches `h` unchanged. Nested inner loops hit this every
    // time: the exit's cone contains the next outer iteration's re-entry
    // wedge into `h`.
    if needs_cone && reenters {
        bail!("exit cone re-enters loop");
    }
    if needs_cone && (cone_bad || cone_insts > 128) {
        bail!("exit cone too big");
    }

    // Side exits: the continue edge binds the next chain block's params; the
    // exit edge either retargets the original target (when its dominance
    // cone never references a loop value — edge args are remapped freely) or
    // a per-exit cone clone whose root takes the used loop values as extra
    // params, letting every copy share one clone (LLVM's shape: one cold
    // panic block fed by all unrolled bounds checks). Bounds keep cold
    // panic cones small: <=8 exits, <=8 blocks / 48 insts per cone, <=96
    // cloned insts total.
    if mid_exits.len() + latch_exit.is_some() as usize > 8 {
        bail!("too many side exits");
    }
    let mut clone_insts = 0usize;
    for e in mid_exits.iter_mut().chain(latch_exit.iter_mut()) {
        for bc in [e.cont_bc, e.exit_bc] {
            if bc
                .args(&func.dfg.value_lists)
                .any(|a| !matches!(a, BlockArg::Value(_)))
            {
                bail!("side-exit edge has non-value arg");
            }
        }
        match analyze_exit_cone(func, &body, dt, &lvals, e.cone.seblk, &mut clone_insts) {
            Ok(cone) => e.cone = cone,
            Err(why) => bail!(why),
        }
    }
    // `unroll_width` prices only the body, but each retained exit also
    // emits a shared cone clone — code the unroll itself would never
    // have added (utf8_valid_up_to grew 68→129 blocks cloning ~8 cold
    // panic cones behind a k=4 body). Bound the clones by what the
    // unrolled copies add: past that, the exits outweigh the unroll.
    if clone_insts > n_insts * (k as usize).saturating_sub(1) {
        bail!("exit cones outweigh the unroll");
    }

    {
        let targets: Vec<Block> = std::iter::once(eblk)
            .chain(mid_exits.iter().map(|e| e.cone.seblk))
            .chain(latch_exit.iter().map(|e| e.cone.seblk))
            .collect();
        if !exit_continuations_ok(func, &body, dt, &lvals, &targets) {
            bail!("body value used outside exit cones");
        }
    }

    // hu (unrolled header/guard) plus ONE fused block holding all K copies
    // of the chain, placed just before h so the scalar remainder keeps its
    // position. Chaining copies through jumps (one block per copy) lets the
    // compile-time egraph park every pure combine — e.g. an ordered `fadd`
    // reduction chain — in the last block, splitting each producing `load`
    // from its consumer across a block boundary and defeating the backend's
    // load-sinking (`addss (mem), %xmm` never forms). A single straight-line
    // block keeps each load adjacent to its user.
    let hu = func.dfg.make_block();
    for &p in &hparams {
        let ty = func.dfg.value_type(p);
        func.dfg.append_block_param(hu, ty);
    }
    // Unsigned counters fold the trip guard to `a0 < stop` — a
    // loop-invariant bound carried as a trailing param (see
    // emit_trip_guard). Signed counters keep the two-icmp budget test:
    // their wraparound doesn't survive the fold.
    let stop = (!cnt.signed && crate::pass_enabled("PLIRON_PRSTOP"))
        .then(|| func.dfg.append_block_param(hu, ity));
    func.layout.insert_block(hu, h);
    // Segments: `usegs[kk][j]` is segment j of copy kk. A mid-chain side
    // exit ends a segment (the brif needs a real target); otherwise copies
    // stay in ONE block so load/consumer adjacency survives the egraph
    // (see above). With no side exits, `usegs` is a single fused block —
    // the pre-side-exit shape.
    let nseg = mid_exits.len() + 1;
    let mut usegs: Vec<Vec<Block>> = Vec::with_capacity(k as usize);
    for kk in 0..k as usize {
        // Rotated: the last copy keeps the top test — its chain[0] ends in
        // the test brif, so it needs one extra segment over the mid-exit
        // count. Earlier copies drop the test and stay fused. A
        // conditional backedge also forces a block per copy: the latch
        // brif's continue edge needs a real target.
        let extra = (rotated && kk + 1 == k as usize) as usize;
        if mid_exits.is_empty() && latch_exit.is_none() && kk > 0 && extra == 0 {
            usegs.push(Vec::new());
            continue;
        }
        let mut row = Vec::with_capacity(nseg + extra);
        for _ in 0..nseg + extra {
            let nb = func.dfg.make_block();
            func.layout.insert_block(nb, h);
            row.push(nb);
        }
        usegs.push(row);
    }
    let uf = usegs[0][0];
    for &p in func.dfg.block_params(chain[0]).to_vec().iter() {
        let ty = func.dfg.value_type(p);
        func.dfg.append_block_param(uf, ty);
    }
    let ufparams = func.dfg.block_params(uf).to_vec();

    emit_trip_guard(func, hu, uf, h, &cnt, ity, wty, k, stop);

    // When the exit cone references loop values, the unrolled loop's exit
    // clones the whole cone. Create the clone blocks now (the last copy's
    // terminator targets cmap[eblk]); their insts are emitted once the last
    // copy's value map exists. `order` is RPO over the cone from eblk.
    let mut cmap: FxHashMap<Block, Block> = FxHashMap::default();
    let mut corder: Vec<Block> = Vec::new();
    if needs_cone {
        let cset: FxHashSet<Block> = cone.iter().copied().collect();
        corder = cone_rpo(func, eblk, &cset);
        for &b in &corder {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            func.layout.insert_block(nb, h);
            cmap.insert(b, nb);
        }
    }
    let eu = cmap.get(&eblk).copied().unwrap_or(eblk);

    // Side-exit cone clones: one clone per exit (deduped by target), the
    // clone root taking the cone's loop values as appended params so each
    // copy's `brif` carries that copy's bindings on the edge.
    emit_exit_cones(
        func,
        h,
        &mut mid_exits
            .iter_mut()
            .chain(latch_exit.iter_mut())
            .map(|e| &mut e.cone)
            .collect::<Vec<_>>(),
    );

    // Clone K copies of the chain into the single fused block. Block params
    // bind through `carry`: copy kk>0's header params come from copy kk-1's
    // latch `cont` args, mid-chain params from the preceding block's jump
    // args — all keyed by the source param value, no blocks needed.
    let nobmap: FxHashMap<Block, Block> = FxHashMap::default();
    let mpos: FxHashMap<usize, usize> = mid_exits
        .iter()
        .enumerate()
        .map(|(ei, e)| (e.pos, ei))
        .collect();
    let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
    let mut carry: FxHashMap<Value, Value> = FxHashMap::default();
    let mut curseg = uf;
    for kk in 0..k as usize {
        let mut seg_i = 0usize;
        for (i, &b) in chain.iter().enumerate() {
            for (j, &sp) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                let nv = if kk == 0 && i == 0 {
                    ufparams[j]
                } else {
                    carry[&sp]
                };
                vmap.insert(sp, nv);
            }
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for &ii in &insts[..insts.len() - 1] {
                let src = func.dfg.insts[ii];
                let data = {
                    let mut m = Vm {
                        func,
                        vmap: &vmap,
                        bmap: &nobmap,
                    };
                    src.map(&mut m)
                };
                let ni = func.dfg.make_inst(data);
                let ctv = func.dfg.ctrl_typevar(ii);
                func.set_srcloc(ni, func.srcloc(ii));
                func.dfg.make_inst_results(ni, ctv);
                func.layout.append_inst(ni, curseg);
                for (&o, &nv) in func
                    .dfg
                    .inst_results(ii)
                    .iter()
                    .zip(func.dfg.inst_results(ni).iter())
                {
                    vmap.insert(func.dfg.resolve_aliases(o), nv);
                }
            }
            let t = *insts.last().unwrap();
            let tdata = func.dfg.insts[t];
            let mv = |func: &Function, a: BlockArg| -> BlockArg {
                match a {
                    BlockArg::Value(v) => {
                        let v = func.dfg.resolve_aliases(v);
                        BlockArg::Value(*vmap.get(&v).unwrap_or(&v))
                    }
                    a => a,
                }
            };
            let mvv = |func: &Function, a: BlockArg| -> Value {
                match mv(func, a) {
                    BlockArg::Value(v) => v,
                    _ => unreachable!("punroll: non-value branch arg"),
                }
            };
            match tdata {
                InstructionData::Jump { .. } if i + 1 < chain.len() => {
                    // Fallthrough: bind the next chain block's params from
                    // this jump's args.
                    let bc = tdata
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[0];
                    let sps = func.dfg.block_params(chain[i + 1]).to_vec();
                    for (j, a) in bc.args(&func.dfg.value_lists).enumerate() {
                        carry.insert(sps[j], mvv(func, a));
                    }
                }
                InstructionData::Jump { .. } => {
                    // Rotated backedge (`jump h`): copies 0..K-2 bind
                    // chain[0]'s params for the next copy and move to its
                    // first segment when it has one (empty row ⇒ fused
                    // fallthrough). The last copy becomes `jump hu` —
                    // back to the guard, like the do-while `brif -> hu`.
                    let bc = tdata
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[0];
                    if kk + 1 < k as usize {
                        let sps = func.dfg.block_params(chain[0]).to_vec();
                        for (j, a) in bc.args(&func.dfg.value_lists).enumerate() {
                            carry.insert(sps[j], mvv(func, a));
                        }
                        if !usegs[kk + 1].is_empty() {
                            let mut pos = FuncCursor::new(func).at_bottom(curseg);
                            pos.ins().jump(usegs[kk + 1][0], &[]);
                            curseg = usegs[kk + 1][0];
                        }
                    } else {
                        let mut cont: Vec<BlockArg> = bc
                            .args(&func.dfg.value_lists)
                            .map(|a| mv(func, a))
                            .collect();
                        if let Some(sv) = stop {
                            cont.push(sv.into());
                        }
                        let mut pos = FuncCursor::new(func).at_bottom(curseg);
                        pos.ins().jump(hu, &cont);
                    }
                }
                InstructionData::Brif { arg: c, .. } if rotated && i == 0 => {
                    // The top test. Copies 0..K-2's entry tests are
                    // implied by the guard: drop the brif and fall into
                    // the body, binding chain[1]'s params from the cont
                    // edge. The last copy keeps the test — its continue
                    // edge opens a fresh segment holding its own body —
                    // and exits on the original exit edge (clone `eu`
                    // when the exit cone references loop values).
                    let tt = top_test.as_ref().unwrap();
                    let c = func.dfg.resolve_aliases(c);
                    let carg = *vmap.get(&c).unwrap_or(&c);
                    let sps = func.dfg.block_params(chain[1]).to_vec();
                    for (j, a) in tt.cont_bc.args(&func.dfg.value_lists).enumerate() {
                        carry.insert(sps[j], mvv(func, a));
                    }
                    if kk + 1 == k as usize {
                        let eargs: Vec<BlockArg> = tt
                            .exit_bc
                            .args(&func.dfg.value_lists)
                            .map(|a| mv(func, a))
                            .collect();
                        let nxt = usegs[kk][seg_i + 1];
                        let mut pos = FuncCursor::new(func).at_bottom(curseg);
                        if tt.epos == 0 {
                            pos.ins().brif(carg, eu, &eargs, nxt, &[]);
                        } else {
                            pos.ins().brif(carg, nxt, &[], eu, &eargs);
                        }
                        curseg = nxt;
                        seg_i += 1;
                    }
                }
                InstructionData::Brif { arg: c, .. } if mpos.contains_key(&i) => {
                    // Mid-chain side exit: the test is data-dependent, so
                    // every copy keeps it (the guard only covers the latch's
                    // counting test). The continue edge falls into the copy's
                    // next segment; the exit edge targets the shared cone
                    // clone (loop values ride on its appended params) or the
                    // original block when the cone needs no loop values.
                    let e = &mid_exits[mpos[&i]];
                    let c = func.dfg.resolve_aliases(c);
                    let carg = *vmap.get(&c).unwrap_or(&c);
                    let sps = func.dfg.block_params(chain[i + 1]).to_vec();
                    for (j, a) in e.cont_bc.args(&func.dfg.value_lists).enumerate() {
                        carry.insert(sps[j], mvv(func, a));
                    }
                    let mut eargs: Vec<BlockArg> = e
                        .exit_bc
                        .args(&func.dfg.value_lists)
                        .map(|a| mv(func, a))
                        .collect();
                    if e.cone.clone_root.is_some() {
                        for &lv in &e.cone.lvals {
                            let lv = func.dfg.resolve_aliases(lv);
                            eargs.push(BlockArg::Value(*vmap.get(&lv).unwrap_or(&lv)));
                        }
                    }
                    let nxt = usegs[kk][seg_i + 1];
                    let etgt = e.cone.clone_root.unwrap_or(e.cone.seblk);
                    let mut pos = FuncCursor::new(func).at_bottom(curseg);
                    if e.epos == 0 {
                        pos.ins().brif(carg, etgt, &eargs, nxt, &[]);
                    } else {
                        pos.ins().brif(carg, nxt, &[], etgt, &eargs);
                    }
                    curseg = nxt;
                    seg_i += 1;
                }
                InstructionData::Brif { arg: c, .. }
                    if latch_exit.is_some() && i + 1 == chain.len() =>
                {
                    // Conditional backedge (`brif -> h | exit`): like a
                    // mid-chain side exit — the data test is kept per
                    // copy — but its continue edge is the backedge: it
                    // binds chain[0]'s params for the next copy (0..K-2,
                    // fresh segment) or becomes `hu`'s edge on the last
                    // copy. The exit edge targets the shared cone clone.
                    let e = latch_exit.as_ref().unwrap();
                    let c = func.dfg.resolve_aliases(c);
                    let carg = *vmap.get(&c).unwrap_or(&c);
                    let mut eargs: Vec<BlockArg> = e
                        .exit_bc
                        .args(&func.dfg.value_lists)
                        .map(|a| mv(func, a))
                        .collect();
                    if e.cone.clone_root.is_some() {
                        for &lv in &e.cone.lvals {
                            let lv = func.dfg.resolve_aliases(lv);
                            eargs.push(BlockArg::Value(*vmap.get(&lv).unwrap_or(&lv)));
                        }
                    }
                    let etgt = e.cone.clone_root.unwrap_or(e.cone.seblk);
                    let epos = e.epos;
                    if kk + 1 < k as usize {
                        let sps = func.dfg.block_params(chain[0]).to_vec();
                        for (j, a) in e.cont_bc.args(&func.dfg.value_lists).enumerate() {
                            carry.insert(sps[j], mvv(func, a));
                        }
                        let nxt = usegs[kk + 1][0];
                        let mut pos = FuncCursor::new(func).at_bottom(curseg);
                        if epos == 0 {
                            pos.ins().brif(carg, etgt, &eargs, nxt, &[]);
                        } else {
                            pos.ins().brif(carg, nxt, &[], etgt, &eargs);
                        }
                        curseg = nxt;
                    } else {
                        let mut cont: Vec<BlockArg> = e
                            .cont_bc
                            .args(&func.dfg.value_lists)
                            .map(|a| mv(func, a))
                            .collect();
                        if let Some(sv) = stop {
                            cont.push(sv.into());
                        }
                        let mut pos = FuncCursor::new(func).at_bottom(curseg);
                        if epos == 0 {
                            pos.ins().brif(carg, etgt, &eargs, hu, &cont);
                        } else {
                            pos.ins().brif(carg, hu, &cont, etgt, &eargs);
                        }
                    }
                }
                InstructionData::Brif { arg: c, .. } => {
                    let c = func.dfg.resolve_aliases(c);
                    let carg = *vmap.get(&c).unwrap_or(&c);
                    if kk + 1 < k as usize {
                        // Iteration kk+1's entry test is implied by the
                        // guard; thread `cont` args into the next copy's
                        // header params and continue. With side exits the
                        // next copy is a new segment and needs a jump; in
                        // the fused-block shape the fallthrough suffices.
                        let sps = func.dfg.block_params(chain[0]).to_vec();
                        for (j, a) in back_bc.args(&func.dfg.value_lists).enumerate() {
                            carry.insert(sps[j], mvv(func, a));
                        }
                        if !mid_exits.is_empty() {
                            let mut pos = FuncCursor::new(func).at_bottom(curseg);
                            pos.ins().jump(usegs[kk + 1][0], &[]);
                            curseg = usegs[kk + 1][0];
                        }
                    } else {
                        let mut cont: Vec<BlockArg> = back_bc
                            .args(&func.dfg.value_lists)
                            .map(|a| mv(func, a))
                            .collect();
                        let exit: Vec<BlockArg> = exit_bc
                            .args(&func.dfg.value_lists)
                            .map(|a| mv(func, a))
                            .collect();
                        if let Some(sv) = stop {
                            cont.push(sv.into());
                        }
                        let mut pos = FuncCursor::new(func).at_bottom(curseg);
                        if tcpos == 0 {
                            pos.ins().brif(carg, hu, &cont, eu, &exit);
                        } else {
                            pos.ins().brif(carg, eu, &exit, hu, &cont);
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }
    let mut lastmap: FxHashMap<Value, Value> = vmap;

    // Emit the cloned exit cone, if needed: verbatim copies seen through the
    // last unrolled copy's value map (loop-external values pass through
    // unchanged; cone-internal edges retarget via cmap).
    if needs_cone {
        emit_cone_clone(func, &corder, &cmap, &mut lastmap);
    }

    redirect_entries(func, cfg, &body, h, hu, stop.map(|_| (&cnt, k, ity)));
    Some(())
}

/// Loops already doing vector work (loopvec output, SIMD intrinsics) are
/// vf*UNROLL-wide in the element domain; cloning the body again pays a
/// fresh group guard per K*vf*UNROLL elements for no benefit and pessi-
/// mizes addressing (post-index forms get cloned into reg+imm offsets).
/// `PLIRON_PUNROLL_VEC=1` lifts the `loop_uses_vectors` bail — see the
/// call site comment.
/// `PLIRON_PUNROLL_COUNTED_VEC=1` (opt-in): a counted loop of unknown
/// length unrolls when it works on vectors of floats
/// (`PLIRON_PUNROLL_COUNTED` for those alone, which also passes them
/// through the vector-typed rule). A float vector body does a lane
/// group's arithmetic per trip, so the guard is paid back after fewer
/// trips than a scalar loop's; LLVM interleaves its vectorized loops 4
/// wide. appbench-ext's `for v in &mut buf { v.re *= s; v.im *= s }` over
/// `Complex<f64>` (one `mulpd` a trip after `slp`): 6 x86-64 instructions
/// an element, LLVM's 3.75; fft_f64 -3.23% exact instructions. `=2`
/// takes integer vector loops too (measured, a loss: fixedbitset's
/// `union_with`/`intersect_with`, which `loopvec` vectorized, run a few
/// trips on petgraph's small sets, petgraph_alloc +2.68%).
/// `PLIRON_PUNROLL_COUNTED_VEC_X64` (default `1` since 2026-12-22, `=0`
/// off) is the value read on x86-64, where it was measured, when
/// `PLIRON_PUNROLL_COUNTED_VEC` is unset.
fn counted_vec_mode() -> u8 {
    static M: pliron_cfg::EnvMemo<Option<u8>> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_PUNROLL_COUNTED_VEC").and_then(|v| v.parse().ok())
    });
    static X64: pliron_cfg::EnvMemo<u8> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_PUNROLL_COUNTED_VEC_X64").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    (*M).unwrap_or_else(|| if TARGET_X64.with(|c| c.get()) { *X64 } else { 0 })
}

thread_local! {
    /// The function being optimized is for x86-64 (`set_target_x64`).
    static TARGET_X64: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The pipeline says whether the function is for x86-64 before `run`.
pub fn set_target_x64(on: bool) {
    TARGET_X64.with(|c| c.set(on));
}

/// [`loop_uses_vectors`], for vectors with float lanes.
fn loop_uses_float_vectors(func: &Function, blocks: &[Block]) -> bool {
    let fv = |v: Value| {
        let t = func.dfg.value_type(v);
        t.is_vector() && t.lane_type().is_float()
    };
    blocks.iter().any(|&b| {
        func.dfg.block_params(b).iter().any(|&v| fv(v))
            || func.layout.block_insts(b).any(|i| {
                func.dfg.inst_args(i).iter().chain(func.dfg.inst_results(i)).any(|&v| fv(v))
            })
    })
}

fn vec_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_get("PLIRON_PUNROLL_VEC").is_some_and(|v| v != "0"));
    *ON
}

fn no_vecepi_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_PUNROLL_NO_VECEPI", "1"));
    *ON
}

fn block_uses_vectors(func: &Function, b: Block) -> bool {
    func.layout.block_insts(b).any(|i| {
        func.dfg
            .inst_results(i)
            .iter()
            .any(|&v| func.dfg.value_type(v).is_vector())
            || func
                .dfg
                .inst_args(i)
                .iter()
                .any(|&v| func.dfg.value_type(v).is_vector())
    })
}

/// Scalar epilogue / remainder tail of a `loopvec` vector loop: a non-latch
/// predecessor `pred` of `h` either carries vector ops itself (the reduction
/// fold in `ve`) or is reached from a block/loop carrying vector ops (`vh ->
/// ve -> h` for store loops, `vb -> resume -> h` for early-exit scans). Such
/// tails execute `< VF*UNROLL` iterations (0 on aligned lengths), so
/// unrolling them 4x/8x in `punroll` is pure code-size bloat.
fn is_vec_epilogue(
    func: &Function,
    cfg: &ControlFlowGraph,
    la: &LoopAnalysis,
    lp: Loop,
    h: Block,
) -> bool {
    for pred in cfg.pred_iter(h) {
        let pb = pred.block;
        if la.is_in_loop(pb, lp) {
            continue;
        }
        if la.innermost_loop(pb).is_some() && block_uses_vectors(func, pb) {
            return true;
        }
        let pb_vec = block_uses_vectors(func, pb);
        for pp in cfg.pred_iter(pb) {
            let ppb = pp.block;
            if la.is_in_loop(ppb, lp) || la.innermost_loop(ppb).is_none() {
                continue;
            }
            if pb_vec || block_uses_vectors(func, ppb) {
                return true;
            }
            if cfg
                .succ_iter(ppb)
                .any(|sb| sb != pb && !la.is_in_loop(sb, lp) && block_uses_vectors(func, sb))
            {
                return true;
            }
        }
    }
    false
}

fn loop_uses_vectors(func: &Function, blocks: &[Block]) -> bool {
    blocks.iter().any(|&b| {
        func.dfg
            .block_params(b)
            .iter()
            .any(|&v| func.dfg.value_type(v).is_vector())
            || func.layout.block_insts(b).any(|i| {
                func.dfg
                    .inst_args(i)
                    .iter()
                    .chain(func.dfg.inst_results(i))
                    .any(|&v| func.dfg.value_type(v).is_vector())
            })
    })
}

/// Count header block parameters whose backedge argument on `latch -> h` is a
/// *different* header block parameter (pure register-rotation / shift-register
/// copies across iterations, e.g. SHA/ChaCha/filter round loops).
fn rot_params(func: &Function, h: Block, latch: Block) -> usize {
    let hps = func.dfg.block_params(h);
    if hps.len() < 4 {
        return 0;
    }
    let Some(lt) = func.layout.last_inst(latch) else {
        return 0;
    };
    let Some(bc) = func.dfg.insts[lt]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .find(|bc| bc.block(&func.dfg.value_lists) == h)
    else {
        return 0;
    };
    bc.args(&func.dfg.value_lists)
        .enumerate()
        .filter(|&(j, a)| {
            let BlockArg::Value(v) = a else {
                return false;
            };
            let vr = func.dfg.resolve_aliases(v);
            hps.iter().enumerate().any(|(m, &hp)| m != j && hp == vr)
        })
        .count()
}

/// Non-terminator body size for unroll sizing. Calls dominate a body —
/// a `call`+`ret` pair costs far more than the few loop-closing insts
/// an unroll saves — so bodies containing a call size themselves out.
fn body_insts(func: &Function, blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|&b| {
            func.layout.block_insts(b).fold(0, |n, i| {
                let op = func.dfg.insts[i].opcode();
                n + if op.is_terminator() {
                    0
                } else if op.is_call() {
                    1000
                } else {
                    1
                }
            })
        })
        .sum()
}

/// Copy count for a body of `n_insts` non-terminator instructions. 16 is
/// the small-body cut for a full 8x unroll; it also covers the
/// load+check+store RMW shape bcheck clones leave (`movz; addl (mem)`
/// bodies where stock still unrolls 8). `None` when the body is too big.
fn unroll_width(n_insts: usize) -> Option<i64> {
    if n_insts <= 16 {
        Some(UNROLL)
    } else if n_insts <= MAX_BODY {
        Some(UNROLL_BIG)
    } else {
        None
    }
}

/// Non-terminator insts must be plain (no branches/calls-with-edges/etc.).
fn body_insts_clonable(func: &Function, blocks: &[Block]) -> bool {
    blocks.iter().all(|&b| {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        insts[..insts.len() - 1].iter().all(|&i| {
            let op = func.dfg.insts[i].opcode();
            !(op.is_terminator()
                || op.is_branch()
                || matches!(op, Opcode::TryCall | Opcode::TryCallIndirect))
        })
    })
}

// ---------------------------------------------------------------------------
// Region unrolling: multi-block bodies
// ---------------------------------------------------------------------------

/// Body-block count cap for `run_region` — each copy clones every block,
/// so regions stay small.
const MAX_REGION_BLOCKS: usize = 8;

/// A body block whose terminator has one edge to `h` — the backedge.
/// `counting` when its test is the trip-count exit (droppable under the
/// guard in interior copies); a non-counting latch is a conditional
/// `break` kept verbatim in every copy, its h-edge retargeted to the
/// next copy's header clone (or `hu` in the last).
struct Latch {
    blk: Block,
    /// Backedge call (to `h`); its args re-bind `h`'s params.
    back_bc: BlockCall,
    /// Slot (0/1) of the h-dest in the `brif` (the other dest is an
    /// out-of-body exit, remapped through `exits` at emission).
    cpos: usize,
    counting: bool,
}

/// `v` as `hparam + off` for the region walk: `h` params resolve to
/// their own index; `iadd` by a constant shifts the offset; a param of
/// an in-body block resolves to whatever its forward pred edges bind
/// (all must agree — a real merge can't be affine). Fuel caps the
/// recursion against degenerate param cycles.
pub(crate) fn resolve_affine(
    func: &Function,
    cfg: &ControlFlowGraph,
    h: Block,
    body: &FxHashSet<Block>,
    v: Value,
    fuel: usize,
) -> Option<(usize, i64)> {
    if fuel == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    if let Some(i) = param_idx(func, h, v) {
        return Some((i, 0));
    }
    match func.dfg.value_def(v) {
        cranelift_codegen::ir::ValueDef::Param(b, j) if body.contains(&b) => {
            // Only `h` has out-of-body preds; a body block with one would
            // be a second entry — not an affine value regardless.
            let mut merged = None;
            for p in cfg.pred_iter(b) {
                if !body.contains(&p.block) {
                    return None;
                }
                for bc in func.dfg.insts[p.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != b {
                        continue;
                    }
                    let BlockArg::Value(a) = bc.args(&func.dfg.value_lists).nth(j)? else {
                        return None;
                    };
                    let r = resolve_affine(func, cfg, h, body, a, fuel - 1)?;
                    if merged.is_some_and(|m| m != r) {
                        return None;
                    }
                    merged = Some(r);
                }
            }
            merged
        }
        _ => {
            let ii = func.dfg.value_def(v).inst()?;
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[ii]
            else {
                return None;
            };
            for (x, c) in [(args[0], args[1]), (args[1], args[0])] {
                if let Some(k) = iconst(func, c)
                    && let Some((p, d)) = resolve_affine(func, cfg, h, body, x, fuel - 1)
                {
                    return Some((p, d.wrapping_add(k)));
                }
            }
            None
        }
    }
}

/// `v` resolved through in-body single-valued joins: a param of an
/// in-body block whose every incoming edge binds the *same* value
/// resolves to that value (recursively). This is the shape the
/// multi-latch merge (`PLIRON_LOOPROT_MERGE`) leaves for the slots the
/// arms carry unchanged: the merged latch forwards its own params to
/// `h`, so a loop-invariant bound the unmerged latches read as `h`'s
/// param reaches the merged latch's test as the join's param instead —
/// fed the same `h` param on every arm edge. Exact-value identity is
/// value-correct (not just invariance): whatever the edges bind, the
/// param equals it at runtime. Divergent edges (a genuinely carried
/// slot) fail the resolution. Fuel caps degenerate param cycles.
fn resolve_join_value(
    func: &Function,
    cfg: &ControlFlowGraph,
    h: Block,
    body: &FxHashSet<Block>,
    v: Value,
    fuel: usize,
) -> Option<Value> {
    let mut v = func.dfg.resolve_aliases(v);
    let mut fuel = fuel;
    while let cranelift_codegen::ir::ValueDef::Param(b, j) = func.dfg.value_def(v) {
        // `h` params are terminals (the invariant check reads them
        // slot-wise); out-of-body params are terminals too.
        if b == h || !body.contains(&b) {
            return Some(v);
        }
        if fuel == 0 {
            return None;
        }
        fuel -= 1;
        let mut merged = None;
        for p in cfg.pred_iter(b) {
            if !body.contains(&p.block) {
                // A second entry — the param is not a single value.
                return None;
            }
            for bc in func.dfg.insts[p.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc.block(&func.dfg.value_lists) != b {
                    continue;
                }
                let BlockArg::Value(a) = bc.args(&func.dfg.value_lists).nth(j)? else {
                    return None;
                };
                let a = func.dfg.resolve_aliases(a);
                if merged.is_some_and(|m| m != a) {
                    return None;
                }
                merged = Some(a);
            }
        }
        v = merged?;
    }
    Some(v)
}

/// `find_count`'s counterpart for region latches: `a cc bound` where `a`
/// resolves (through in-body params) to `hparam + d` stepping `+s` on
/// *every* backedge in `backedges`, `bound` loop-invariant. Also accepts
/// exit-on-`a == bound` (a `!=` continue test) — under a monotone
/// counter it drops to the same strict `< bound` guard.
pub(crate) fn latch_count(
    func: &Function,
    h: Block,
    body: &FxHashSet<Block>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    x: Value,
    y: Value,
    cond: IntCC,
    hparams: &[Value],
    backedges: &[BlockCall],
) -> Option<Cnt> {
    let try_one = |a: Value, b: Value, cc: IntCC| -> Option<Cnt> {
        let (le, signed, eq) = match cc {
            IntCC::UnsignedLessThan => (false, false, false),
            IntCC::UnsignedLessThanOrEqual => (true, false, false),
            IntCC::SignedLessThan => (false, true, false),
            IntCC::SignedLessThanOrEqual => (true, true, false),
            IntCC::NotEqual => (false, false, true),
            _ => return None,
        };
        let (pidx, d, base) = match resolve_affine(func, cfg, h, body, a, 16) {
            Some((pidx, d)) => (pidx, d, None),
            None if eq && pliron_cfg::env_is("PLIRON_PUNROLL_BASEINV", "1") => {
                let (pidx, d, bv) = affine_with_inv(func, cfg, dt, h, body, a)?;
                (pidx, d, Some(bv))
            }
            None => return None,
        };
        let pty = func.dfg.value_type(hparams[pidx]);
        if !pty.is_int() || pty.bits() < 16 || pty.bits() > 64 {
            return None;
        }
        // Step: the counter's backedge value must be `p + s` on *every*
        // latch, s the same positive const.
        let mut step = None;
        for bc in backedges {
            let BlockArg::Value(av) = bc.args(&func.dfg.value_lists).nth(pidx)? else {
                return None;
            };
            let (p, s) = resolve_affine(func, cfg, h, body, av, 16)?;
            if p != pidx || s <= 0 || step.is_some_and(|t| t != s) {
                return None;
            }
            step = Some(s);
        }
        let step = step?;
        // Bound must be loop-invariant: defined outside the body, or a
        // header param passed back unchanged on every backedge (usable
        // at hu as hu's own param). The merged latch's test reads the
        // join's pass-through params, so both the bound and the
        // backedge args are first resolved through single-valued joins
        // (`PLIRON_LOOPROT_MERGE`; without a merge the resolution is the
        // identity and this is the old check verbatim).
        // `PLIRON_PUNROLL_JOIN` (opt-in, measuring for default): the
        // through-join read; `=0`-style fallback is the pre-fix shape
        // where only raw values are examined.
        let join = pliron_cfg::env_is("PLIRON_PUNROLL_JOIN", "1");
        let rjv = |v: Value| -> Option<Value> {
            if join {
                resolve_join_value(func, cfg, h, body, v, 16)
            } else {
                Some(func.dfg.resolve_aliases(v))
            }
        };
        let b = rjv(b)?;
        let mut bpidx = None;
        if let Some(bi) = func.dfg.value_def(b).inst() {
            let bb = func.layout.inst_block(bi)?;
            if body.contains(&bb) {
                return None;
            }
            if !cfg
                .pred_iter(h)
                .filter(|p| !body.contains(&p.block))
                .all(|p| dt.try_dominates(bi, p.inst, &func.layout))
            {
                return None;
            }
        } else {
            let unchanged = |q: usize| {
                backedges.iter().all(|bc| {
                    matches!(
                        bc.args(&func.dfg.value_lists).nth(q),
                        Some(BlockArg::Value(v)) if rjv(v) == Some(b)
                    )
                })
            };
            match func.dfg.value_def(b) {
                cranelift_codegen::ir::ValueDef::Param(bb, q) if bb == h && unchanged(q) => {
                    bpidx = Some(q);
                }
                cranelift_codegen::ir::ValueDef::Param(bb, _)
                    if bb != h && dt.try_dominates(bb, h, &func.layout) => {}
                _ => return None,
            }
        }
        Some(Cnt {
            pidx,
            d,
            step,
            bound: b,
            bpidx,
            le,
            signed,
            eq,
            base,
        })
    };
    try_one(x, y, cond).or_else(|| try_one(y, x, cond.swap_args()))
}

/// Partial unrolling of a *multi-block* counted loop — the counterpart
/// of `run_loop` for bodies the linear chain can't walk (diamonds like
/// `h: brif sel -> armA | armB; arm*: ...; brif cnt -> h | exit`, where
/// each arm carries its own latch test).
///
/// Copy kk clones every body block once — real CFG, not the chain's
/// fused straight-line block, since the arm-select brif is
/// data-dependent and must stay a branch. Interior copies drop the
/// counting latch tests (guard-covered) and retarget their backedges to
/// the next copy's header clone; the last copy's latches branch to
/// `hu`/exit exactly like the chain path. Conditional (`break`) latches
/// keep their test in every copy — only the h-edge is retargeted. The
/// original loop is untouched and handles the tail.
fn run_region(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: cranelift_codegen::loop_analysis::Loop,
    h: Block,
    name: &str,
    trip: Option<u64>,
) -> Option<()> {
    macro_rules! bail {
        ($why:expr) => {{
            if debug() {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "punroll {name} block{}: {}", h.as_u32(), $why) };
            }
            return None;
        }};
    }
    // ---- shape ----
    if !dt.is_reachable(h) || func.layout.is_cold(h) {
        bail!("header unreachable/cold");
    }
    // Only for bodies `walk` can't linearize.
    if walk(func, cfg, dt, la, lp, h, name).is_some() {
        bail!("linear shape");
    }
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    if body.len() < 2 || body.len() > MAX_REGION_BLOCKS {
        bail!("region size");
    }
    if body.iter().any(|&b| func.layout.is_cold(b)) {
        bail!("cold body block");
    }
    // An inner loop's blocks sit outside `body` but re-enter it — an
    // edge to one would read as an exit and get cone-cloned.
    if la.loops().any(|c| la.loop_parent(c) == Some(lp)) {
        bail!("nested loop");
    }
    let rpo = cone_rpo(func, h, &body);
    if rpo.len() != body.len() {
        bail!("unreachable body block");
    }
    if loop_uses_vectors(func, &rpo) {
        bail!("vector-typed loop");
    }
    if !body_insts_clonable(func, &rpo) {
        bail!("unclonable inst");
    }
    // Every edge arg must be a plain value (the remap can't carry
    // other BlockArg kinds).
    for &b in &rpo {
        for i in func.layout.block_insts(b) {
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc
                    .args(&func.dfg.value_lists)
                    .any(|a| !matches!(a, BlockArg::Value(_)))
                {
                    bail!("edge arg not a value");
                }
            }
        }
    }

    // ---- classify edges: latches carry the backedges, everything else
    // leaving the body is an exit ----
    let mut latches: Vec<Latch> = Vec::new();
    let mut exit_blks: FxHashSet<Block> = FxHashSet::default();
    for &b in &rpo {
        let t = func.layout.last_inst(b).unwrap();
        let dests: Vec<BlockCall> = func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .to_vec();
        match func.dfg.insts[t] {
            InstructionData::Jump { .. } => {
                let d = dests[0].block(&func.dfg.value_lists);
                if d == h {
                    bail!("unconditional backedge");
                }
                if !body.contains(&d) {
                    exit_blks.insert(d);
                }
            }
            InstructionData::Brif { .. } => {
                let d0 = dests[0].block(&func.dfg.value_lists);
                let d1 = dests[1].block(&func.dfg.value_lists);
                match (d0 == h, d1 == h) {
                    (true, true) => bail!("degenerate backedge"),
                    (h0, h1) if h0 != h1 => {
                        let cpos = if h0 { 0 } else { 1 };
                        let other = dests[1 - cpos];
                        if body.contains(&other.block(&func.dfg.value_lists)) {
                            bail!("conditional continue");
                        }
                        latches.push(Latch {
                            blk: b,
                            back_bc: dests[cpos],
                            cpos,
                            counting: false,
                        });
                        exit_blks.insert(other.block(&func.dfg.value_lists));
                    }
                    _ => {
                        for d in [d0, d1] {
                            if !body.contains(&d) {
                                exit_blks.insert(d);
                            }
                        }
                    }
                }
            }
            _ => bail!("unhandled terminator"),
        }
    }
    if latches.is_empty() {
        bail!("no latch");
    }
    for l in &latches {
        if l.back_bc.args(&func.dfg.value_lists).count() != func.dfg.block_params(h).len() {
            bail!("backedge arity");
        }
    }

    // ---- counting analysis: at least one latch must be the counted
    // exit, and every counting latch must agree on the counter ----
    let hparams = func.dfg.block_params(h).to_vec();
    let backedges: Vec<BlockCall> = latches.iter().map(|l| l.back_bc).collect();
    let mut cnt: Option<Cnt> = None;
    for l in &mut latches {
        let t = func.layout.last_inst(l.blk).unwrap();
        let InstructionData::Brif { arg: c, .. } = func.dfg.insts[t] else {
            unreachable!()
        };
        let counting = (|| {
            let ci = func.dfg.resolved_value_def(c).inst()?;
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args: [x, y],
            } = func.dfg.insts[ci]
            else {
                return None;
            };
            let cond = if l.cpos == 0 { cond } else { cond.complement() };
            latch_count(func, h, &body, cfg, dt, x, y, cond, &hparams, &backedges)
        })();
        let Some(c) = counting else { continue };
        match &cnt {
            None => cnt = Some(c),
            Some(u)
                if u.pidx == c.pidx
                    && u.d == c.d
                    && u.step == c.step
                    && u.bound == c.bound
                    && u.le == c.le
                    && u.signed == c.signed
                    && u.eq == c.eq
                    && u.base == c.base => {}
            Some(_) => bail!("inconsistent counting tests"),
        }
        l.counting = true;
    }
    let Some(cnt) = cnt else {
        bail!("no counting latch");
    };
    if trip.is_none() && !search_on() {
        // Every edge out of the body except a counting latch's own
        // exit arm is a data exit kept in each copy.
        for &b in &rpo {
            let t = func.layout.last_inst(b).unwrap();
            if latches.iter().any(|l| l.blk == b && l.counting) {
                continue;
            }
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let d = bc.block(&func.dfg.value_lists);
                if !body.contains(&d) && warm_exit(func, d) {
                    bail!("search loop: data exit to warm code");
                }
            }
        }
    }

    // ---- exits: every out-of-body target gets the shared-cone
    // treatment, exactly like chain side exits ----
    let mut lvals: FxHashSet<Value> = FxHashSet::default();
    for &p in &hparams {
        lvals.insert(p);
    }
    for &b in &rpo {
        lvals.extend(func.dfg.block_params(b).iter().copied());
        for i in func.layout.block_insts(b) {
            lvals.extend(func.dfg.inst_results(i).iter().copied());
        }
    }
    let mut clone_insts = 0usize;
    let mut exits: Vec<ExitCone> = Vec::new();
    for &se in &exit_blks {
        match analyze_exit_cone(func, &body, dt, &lvals, se, &mut clone_insts) {
            Ok(cone) => exits.push(cone),
            Err(why) => bail!(why),
        }
    }
    let targets: Vec<Block> = exits.iter().map(|e| e.seblk).collect();
    if !exit_continuations_ok(func, &body, dt, &lvals, &targets) {
        bail!("body value used outside exit cones");
    }

    let n_insts = body_insts(func, &rpo);
    let Some(k) = unroll_width(n_insts) else {
        bail!("body too big");
    };
    let Some(k) = cap_unroll(k, trip) else {
        bail!("measured trip below 2");
    };
    let k = match guard_cap(func, cfg, dt, h, &cnt, k, trip) {
        Ok(k) => k,
        Err(m) => bail!(format!("trip <= {m}")),
    };
    let ity = func.dfg.value_type(hparams[cnt.pidx]);
    let wty = if ity.bits() <= 32 { types::I64 } else { ity };

    // ---- emit ----
    // `hu` guard, then K full body clones: copy kk's latch edges go to
    // copy kk+1's header clone, the last copy's to `hu`/the exit cones.
    // Clone blocks take their source's params — interior edges bind
    // them verbatim, so no carry threading is needed.
    let hu = func.dfg.make_block();
    for &p in &hparams {
        let ty = func.dfg.value_type(p);
        func.dfg.append_block_param(hu, ty);
    }
    let stop = (!cnt.signed && crate::pass_enabled("PLIRON_PRSTOP"))
        .then(|| func.dfg.append_block_param(hu, ity));
    func.layout.insert_block(hu, h);
    let mut cmaps: Vec<FxHashMap<Block, Block>> = Vec::with_capacity(k as usize);
    for _ in 0..k {
        let mut cm: FxHashMap<Block, Block> = FxHashMap::default();
        for &b in &rpo {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            func.layout.insert_block(nb, h);
            cm.insert(b, nb);
        }
        cmaps.push(cm);
    }
    emit_exit_cones(func, h, &mut exits.iter_mut().collect::<Vec<_>>());
    emit_trip_guard(func, hu, cmaps[0][&h], h, &cnt, ity, wty, k, stop);

    // `seblk` → its clone root (or itself when the cone needed no clone).
    let etgt = |d: Block| -> Block {
        exits
            .iter()
            .find(|e| e.seblk == d)
            .and_then(|e| e.clone_root)
            .unwrap_or(d)
    };
    let latch_at: FxHashMap<Block, &Latch> = latches.iter().map(|l| (l.blk, l)).collect();

    for kk in 0..k as usize {
        let cmap = &cmaps[kk];
        let last = kk + 1 == k as usize;
        let hv = if last { hu } else { cmaps[kk + 1][&h] };
        let mut xmap: FxHashMap<Value, Value> = FxHashMap::default();
        for &b in &rpo {
            let nb = cmap[&b];
            for (j, &sp) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                xmap.insert(sp, func.dfg.block_params(nb)[j]);
            }
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for &ii in &insts[..insts.len() - 1] {
                let src = func.dfg.insts[ii];
                let data = {
                    let mut m = Vm {
                        func,
                        vmap: &xmap,
                        bmap: cmap,
                    };
                    src.map(&mut m)
                };
                let ni = func.dfg.make_inst(data);
                let ctv = func.dfg.ctrl_typevar(ii);
                func.set_srcloc(ni, func.srcloc(ii));
                func.dfg.make_inst_results(ni, ctv);
                func.layout.append_inst(ni, nb);
                for (&o, &nv) in func
                    .dfg
                    .inst_results(ii)
                    .iter()
                    .zip(func.dfg.inst_results(ni).iter())
                {
                    xmap.insert(func.dfg.resolve_aliases(o), nv);
                }
            }
            // Terminator: remap each dest by class. `h` → next copy's
            // header clone (`hu` in the last), in-body → this copy's
            // clone, out-of-body → the exit clone root (with the cone's
            // `lvals` appended) or the original block.
            let mv = |func: &Function, a: BlockArg| -> BlockArg {
                match a {
                    BlockArg::Value(v) => {
                        let v = func.dfg.resolve_aliases(v);
                        BlockArg::Value(*xmap.get(&v).unwrap_or(&v))
                    }
                    a => a,
                }
            };
            let edge = |func: &Function, bc: BlockCall| -> (Block, Vec<BlockArg>) {
                let d = bc.block(&func.dfg.value_lists);
                let mut args: Vec<BlockArg> = bc
                    .args(&func.dfg.value_lists)
                    .map(|a| mv(func, a))
                    .collect();
                let t = if d == h {
                    hv
                } else if body.contains(&d) {
                    cmap[&d]
                } else {
                    let t = etgt(d);
                    if t != d {
                        let e = exits.iter().find(|e| e.seblk == d).unwrap();
                        for &lv in &e.lvals {
                            let lv = func.dfg.resolve_aliases(lv);
                            args.push(BlockArg::Value(*xmap.get(&lv).unwrap_or(&lv)));
                        }
                    }
                    t
                };
                // `hu` carries the invariant `stop` as a trailing param —
                // the backedge passes it through unchanged.
                if t == hu
                    && let Some(sv) = stop
                {
                    args.push(sv.into());
                }
                (t, args)
            };
            let t = *insts.last().unwrap();
            let tdata = func.dfg.insts[t];
            let dests: Vec<BlockCall> = tdata
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            match tdata {
                InstructionData::Jump { .. } => {
                    let (t, args) = edge(func, dests[0]);
                    FuncCursor::new(func).at_bottom(nb).ins().jump(t, &args);
                }
                InstructionData::Brif { arg: c, .. } => {
                    let c = func.dfg.resolve_aliases(c);
                    let carg = *xmap.get(&c).unwrap_or(&c);
                    let l = latch_at.get(&b);
                    if !last && l.is_some_and(|l| l.counting) {
                        // Interior copy: the guard implies continue —
                        // drop the test, jump the next copy's header.
                        let (t, args) = edge(func, dests[l.unwrap().cpos]);
                        FuncCursor::new(func).at_bottom(nb).ins().jump(t, &args);
                    } else {
                        let (t0, a0) = edge(func, dests[0]);
                        let (t1, a1) = edge(func, dests[1]);
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .brif(carg, t0, &a0, t1, &a1);
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    if debug() {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::punroll", "punroll {name} block{}: region unrolled k={k}", h.as_u32())
        };
    }
    redirect_entries(func, cfg, &body, h, hu, stop.map(|_| (&cnt, k, ity)));
    Some(())
}

// ---------------------------------------------------------------------------
// Loop peeling (PLIRON_PEEL)
// ---------------------------------------------------------------------------

/// How one copy binds an original loop value: `Val` is a concrete binding;
/// `Aff(base, off)` is `base + off` materialized lazily on use — affine
/// header params become `entry + k·step`, so pointer IVs fold into
/// addressing modes and counter IVs collapse to one `iadd` feeding the
/// trip test.
#[derive(Clone, Copy)]
enum Seed {
    Val(Value),
    Aff(Value, i64),
}

fn seed_of(func: &Function, smap: &FxHashMap<Value, Seed>, v: Value) -> Seed {
    let v = func.dfg.resolve_aliases(v);
    smap.get(&v).copied().unwrap_or(Seed::Val(v))
}

/// The concrete value for `v` in the current copy, emitting `iadd base, off`
/// into `nb` when `v` is in affine form (memoized through `smap`).
fn matv(func: &mut Function, nb: Block, smap: &mut FxHashMap<Value, Seed>, v: Value) -> Value {
    let v = func.dfg.resolve_aliases(v);
    match smap.get(&v).copied().unwrap_or(Seed::Val(v)) {
        Seed::Val(x) => x,
        Seed::Aff(b, 0) => b,
        Seed::Aff(b, o) => {
            let ty = func.dfg.value_type(v);
            let mut pos = FuncCursor::new(func).at_bottom(nb);
            let c = pos.ins().iconst(ty, o);
            let r = pos.ins().iadd(b, c);
            smap.insert(v, Seed::Val(r));
            r
        }
    }
}

/// The trip bound `trip_max` estimates for the loop's counting test and
/// the bound that is a fact (`trip_max_exact`), if there is one. The test
/// may be the latch (do-while) or a mid-chain arm of a rotated loop: in
/// Which chain block carries the exact counting exit when `peel_trip_cap`
/// proves an exact maximum trip count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExactSite {
    None,
    /// The latch block's own `brif` is the exact counting exit.
    Latch,
    /// `chain[pos]` (a mid-chain exit) is the exact counting exit.
    Mid(usize),
}

/// Counting-exit bounds for `peel_loop`: `(trip_cap, trip_exact, exact_site,
/// trip_min)`. Checks the latch `brif` first, then each mid-chain exit —
/// arrayvec's push loop rotation leaves `iv >= n` in the first body block
/// while the latch itself is the cold-capacity check. Copies are capped by
/// the first; only the exact counting exit itself may fold away the residual
/// loop on the last peeled copy.
fn peel_trip_cap(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    chain: &[Block],
    mid_exits: &[SideExit],
    latch: Block,
    body: &FxHashSet<Block>,
) -> Option<(Option<u64>, Option<u64>, ExactSite, u64)> {
    // The backedge's header arguments are the recurrence bindings no
    // matter which chain block carries the counting test.
    let lt = func.layout.last_inst(latch)?;
    let bcs: Vec<BlockCall> = func.dfg.insts[lt]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .to_vec();
    let back_bc = match func.dfg.insts[lt] {
        InstructionData::Jump { .. } => bcs[0],
        InstructionData::Brif { .. } => {
            let cp = bcs
                .iter()
                .position(|bc| bc.block(&func.dfg.value_lists) == h)?;
            bcs[cp]
        }
        _ => return None,
    };
    let hparams = func.dfg.block_params(h).to_vec();
    let cont_args: Vec<Value> = back_bc
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if cont_args.len() != hparams.len() {
        return None;
    }

    let count_at = |b: Block, cpos: usize| -> Option<Cnt> {
        let t = func.layout.last_inst(b)?;
        let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else { return None };
        let ci = func.dfg.resolved_value_def(arg).inst()?;
        let InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: [x, y] } = func.dfg.insts[ci] else {
            return None;
        };
        let cond = if cpos == 0 { cond } else { cond.complement() };
        find_count(func, h, body, cfg, dt, x, y, cond, &hparams, &cont_args)
    };

    let mut cnt = None;
    let mut site = ExactSite::None;
    if matches!(func.dfg.insts[lt], InstructionData::Brif { .. }) {
        let cpos = bcs
            .iter()
            .position(|bc| bc.block(&func.dfg.value_lists) == h)?;
        cnt = count_at(latch, cpos);
        if cnt.is_some() {
            site = ExactSite::Latch;
        }
    }
    if cnt.is_none() {
        for e in mid_exits {
            // `epos` is the out-of-body arm; the other arm continues the
            // chain, so complementing it gives the continue condition.
            if let Some(c) = count_at(chain[e.pos], 1 - e.epos) {
                cnt = Some(c);
                site = ExactSite::Mid(e.pos);
                break;
            }
        }
    }
    let cnt = cnt?;
    if cnt.base.is_some() {
        return None;
    }
    let iv0 = crate::loopidiom::entry_arg(func, cfg, dt, h, cnt.pidx)?;
    // Floor on trips: `bound`'s lower range minus the counter's upper
    // one (`p + d` starts at `iv0 + d`), `step` at a time. Unsigned
    // counts only — `Ranges` intervals are unsigned-exact. `0` = no
    // information. Computed even when `cap` overflows (an i64 bound
    // tops `trip_max` out): the floor is what `PLIRON_PEEL_GT` reads.
    let min = (!cnt.signed && cnt.step > 0)
        .then(|| {
            let mut rs = crate::ranges::Ranges::new(func, cfg);
            let (blo, _) = rng_at(&mut rs, func, dt, cnt.bound, h);
            let (_, shi) = rng_at(&mut rs, func, dt, iv0, h);
            let shi = shi.saturating_add(cnt.d.max(0) as u64);
            blo.saturating_sub(shi) / cnt.step as u64
        })
        .unwrap_or(0);
    let cap = crate::loopidiom::trip_max(func, cfg, dt, h, iv0, cnt.bound, cnt.step, cnt.le);
    let exact = exact_max_trips(func, cfg, dt, h, iv0, &cnt);
    Some((cap, exact, if exact.is_some() { site } else { ExactSite::None }, min))
}

/// `(ulo, uhi)` of `v` at block `h`: `Ranges::at`, decomposed one level
/// through `iadd`/`isub` — a peel bound arrives as `len - 0` and the
/// edge facts (`len >= 9` under the `len < 9` split) are about `len`,
/// not the `isub`.
fn rng_at(
    rs: &mut crate::ranges::Ranges,
    func: &Function,
    dt: &DominatorTree,
    v: Value,
    h: Block,
) -> (u64, u64) {
    let v = func.dfg.resolve_aliases(v);
    if let Some(i) = func.dfg.value_def(v).inst()
        && let InstructionData::Binary { opcode, args: [a, b] } = func.dfg.insts[i]
        && matches!(opcode, Opcode::Iadd | Opcode::Isub)
    {
        let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
        let ra = rs.at(func, dt, a, h);
        let rb = rs.at(func, dt, b, h);
        return match opcode {
            Opcode::Iadd => (ra.ulo.saturating_add(rb.ulo), ra.uhi.saturating_add(rb.uhi)),
            // `a - b` wraps below zero: an underflowing `uhi` is the
            // type max, not 0 — the floor estimate stays conservative.
            Opcode::Isub => (
                ra.ulo.saturating_sub(rb.uhi),
                ra.uhi.checked_sub(rb.ulo).unwrap_or(u64::MAX),
            ),
            _ => unreachable!(),
        };
    }
    let r = rs.at(func, dt, v, h);
    (r.ulo, r.uhi)
}

/// Loop peeling: emit K sequential clones of the chain ahead of the
/// residual loop — LLVM's bounded-trip unroll shape (`movzbl k(p)`, one
/// `cmp` per digit, straight-line through `parse` digit loops). Affine
/// header params are re-expressed as `entry + k·step` per copy rather than
/// threaded through block params, killing the IV-update chain; every test
/// is kept verbatim and the last copy's continue edge lands on the
/// original loop, so the peel is correct for ANY trip count — no bound
/// proof needed, trips > K simply flow into the residual. The cost is
/// pure code size, capped by the small-body budget.
/// `imul` / `umul_overflow` by the constant 10 — a decimal digit Horner.
fn chain_mul10(func: &Function, chain: &[Block]) -> bool {
    chain.iter().any(|&b| {
        func.layout.block_insts(b).any(|i| {
            let op = func.dfg.insts[i].opcode();
            if !matches!(
                op,
                Opcode::Imul | Opcode::UmulOverflow | Opcode::SmulOverflow
            ) {
                return false;
            }
            func.dfg.inst_args(i).iter().any(|&v| {
                let v = func.dfg.resolve_aliases(v);
                match func.dfg.value_def(v) {
                    cranelift_codegen::ir::ValueDef::Result(def, _) => {
                        matches!(
                            func.dfg.insts[def],
                            InstructionData::UnaryImm {
                                opcode: Opcode::Iconst,
                                imm,
                            } if imm.bits() == 10
                        )
                    }
                    _ => false,
                }
            })
        })
    })
}

fn run_peel(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    h: Block,
    name: &str,
    trip: Option<u64>,
    peel_digit: bool,
    wasm: bool,
) -> Option<()> {
    macro_rules! bail {
        ($why:expr) => {{
            if debug() {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "peel {name} block{}: {}", h.as_u32(), $why) };
            }
            return None;
        }};
    }
    if trip.is_some_and(|t| t < min_trip_peel()) {
        bail!("measured trip below the peel floor");
    }
    let Walk {
        chain,
        mid_exits,
        latch,
        body,
        rotated: _,
        latch_exit: _,
    } = walk(func, cfg, dt, la, lp, h, name)?;
    for &b in &chain {
        let vec_param = func
            .dfg
            .block_params(b)
            .iter()
            .any(|&v| func.dfg.value_type(v).is_vector());
        let vec_inst = func.layout.block_insts(b).any(|i| {
            func.dfg
                .inst_args(i)
                .iter()
                .chain(func.dfg.inst_results(i).iter())
                .any(|&v| func.dfg.value_type(v).is_vector())
        });
        if vec_param || vec_inst {
            bail!("vector-typed loop");
        }
    }
    let n_insts: usize = chain
        .iter()
        .map(|&b| func.layout.block_insts(b).count() - 1)
        .sum();
    // Copies past the loop's trip bound never run (`for i in 1..4` got
    // eight): peel at most that many, which unrolls it fully.
    let (trip_cap, trip_exact, exact_site, trip_min) =
        peel_trip_cap(func, cfg, dt, h, &chain, &mid_exits, latch, &body)
            .unwrap_or((None, None, ExactSite::None, 0));
    if debug() {
        tracing::debug!(target: "pliron::punroll", "peel {name} block{}: trip_cap {trip_cap:?} trip_exact {trip_exact:?} site {exact_site:?} trip_min {trip_min}", h.as_u32());
    }
    // `* 10` Horner: the ordinary caps (12 insts → k=4, 16 branch sites)
    // leave `from_str`'s digit loop half-unrolled plus a residual the
    // 8-digit word still executes.
    let mul10 = chain_mul10(func, &chain);
    // Native: multiplication by ten is not a trip bound, so unknown-trip
    // decimal-Horner loops stay rolled (`PLIRON_PEEL_MUL10=1` restores the
    // old speculative peel). The speculative copies cost 13,646 B of
    // appbench rlib .text (mostly winnow/toml integer instantiations) with
    // no measured native runtime win. Wasm keeps the old default: the
    // straight-line digit shape is a measured parse_only win there.
    let mul10_bound = mul10 && (wasm || pliron_cfg::env_is("PLIRON_PEEL_MUL10", "1"));
    // The latch often isn't the trip test (a digit-validity `brif` sits
    // there), so `trip_cap` is None and the 12-inst cap stops at 4.
    // Eight copies cover `from_str`'s short words; a proved smaller
    // cap below still shrinks `k`.
    let digit_full = peel_digit && mul10_bound && n_insts <= 40;
    // A proved exact small trip count changes the profitability calculus:
    // peeling the whole bound deletes the residual loop rather than adding
    // straight-line copies ahead of one. Keep the ordinary 12-inst cap
    // unless this opt-in is set; then a ≤8-trip loop whose chain fits the
    // ordinary maximum body size may peel all eight copies (arrayvec's
    // checked pushes, LLVM's cascade shape).
    let exact_full = exactfull_on()
        && trip_exact.is_some_and(|m| m >= 1 && m <= 8)
        && n_insts <= MAX_BODY;
    // `PLIRON_PEEL_BLIND=1` (opt-in): peel unknown-trip loops 4-8x ahead of a
    // residual loop. Measured: blind peeling adds +10-11% code size on syn,
    // kernels, and kernels-wasm (+4-5% on regex-syntax/regex-wasm) while
    // slowing Hashmap/Iterw/Sieve/Strwork; only bounded/exact-trip loops
    // (`arrayvec`) and PGO-measured loops earn peeling back by default.
    let blind_peel = pliron_cfg::env_is("PLIRON_PEEL_BLIND", "1");
    // An exact worst-case trip count is not by itself a peeling license:
    // decimal digits are bounded at 15 for i64, but most inputs leave a
    // residual loop and LLVM keeps the compact rolled form. Only a bound
    // small enough to plausibly delete that residual counts as evidence.
    // `PLIRON_PEEL_BIGEXACT=1` restores the old any-exact-bound license.
    let exact_bound = if pliron_cfg::env_is("PLIRON_PEEL_BIGEXACT", "1") {
        trip_exact.is_some()
    } else {
        trip_exact.is_some_and(|m| m <= 8)
    };
    let has_bound = digit_full
        || mul10_bound
        || exact_full
        || exact_bound
        || trip_cap.is_some_and(|m| m <= 8)
        || trip.is_some();
    if !blind_peel && !has_bound {
        bail!("unknown-trip loop (PLIRON_PEEL_BLIND=1)");
    }
    let kmax = if digit_full || exact_full {
        8
    } else if n_insts <= 12 {
        8usize
    } else if n_insts <= MAX_BODY {
        4
    } else {
        bail!("body too big");
    };
    // Every copy carries its exits verbatim: mid-chain exits plus the
    // latch test. Keep the peeled branch-site count bounded — past ~16
    // sites the straight-line copies predict worse than the rolled loop
    // they replace (measured on strwork's variable-length parse).
    let exits = mid_exits.len() + 1;
    let mut k = if digit_full {
        kmax
    } else {
        kmax.min(16 / exits.max(1)).max(1)
    };
    if let Some(m) = trip_cap {
        k = k.min(usize::try_from(m).unwrap_or(usize::MAX)).max(1);
    }
    // `trip_exact` is the provable maximum number of body executions: copies
    // past `m` can never run — emit at most `m`.
    if let Some(m) = trip_exact {
        k = k.min(usize::try_from(m).unwrap_or(usize::MAX)).max(1);
    }
    // Copies past the measured average mostly do not run either.
    if let Some(t) = trip {
        k = k.min(usize::try_from(t.saturating_add(1)).unwrap_or(usize::MAX)).max(1);
    }
    // `PLIRON_PEEL_GT` (opt-in): a loop that provably out-runs the peel
    // gives every copy a dead continue test and keeps its residual —
    // pure code size. LLVM rolls `from_str`'s checked (`len >= 9`)
    // digit loop for the same reason. Live env read so a unit test can
    // flip it.
    if pliron_cfg::env_live_is("PLIRON_PEEL_GT", "1")
        && trip_min > k as u64
    {
        bail!("min trip above peel width");
    }
    // Replacing the last copy's counting `brif` with an unconditional jump to
    // its exit is sound when `trip_exact` proved `k` covers every possible
    // iteration — fold only the exact counting exit itself (`ExactSite::Latch`
    // or `ExactSite::Mid(pos)`), never a separate latch exit.
    let full_site = if trip_exact.is_some_and(|m| (k as u64) >= m) {
        exact_site
    } else {
        ExactSite::None
    };
    for &b in &chain {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for &i in &insts[..insts.len() - 1] {
            let op = func.dfg.insts[i].opcode();
            // Calls are correct to clone but never worth it: a small linear
            // loop wrapping a call (e.g. a tail-recursion turned loop) gets
            // k call sites for near-zero gain.
            if op.is_terminator()
                || op.is_branch()
                || op.is_call()
                || matches!(op, Opcode::TryCall | Opcode::TryCallIndirect)
            {
                bail!("unclonable inst");
            }
        }
    }

    let hparams = func.dfg.block_params(h).to_vec();
    // The backedge call whose args re-bind h's params (do-while: the latch
    // brif's h dest; rotated: the chain's `jump h`), plus the brif latch's
    // exit edge for do-while loops.
    let lt = func.layout.last_inst(latch).unwrap();
    let bcs: Vec<BlockCall> = func.dfg.insts[lt]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .to_vec();
    let (back_bc, lexit) = match func.dfg.insts[lt] {
        InstructionData::Jump { .. } => (bcs[0], None),
        InstructionData::Brif { .. } => {
            let Some(cp) = bcs
                .iter()
                .position(|bc| bc.block(&func.dfg.value_lists) == h)
            else {
                bail!("no backedge dest")
            };
            (bcs[cp], Some(bcs[1 - cp]))
        }
        _ => bail!("bad latch"),
    };
    let cont_args: Vec<Value> = back_bc
        .args(&func.dfg.value_lists)
        .filter_map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect();
    if cont_args.len() != hparams.len() {
        bail!("backedge arity");
    }
    // Every edge arg in the chain must be a plain value.
    for &b in &chain {
        let t = func.layout.last_inst(b).unwrap();
        for bc in
            func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            if bc
                .args(&func.dfg.value_lists)
                .any(|a| !matches!(a, BlockArg::Value(_)))
            {
                bail!("non-value edge arg");
            }
        }
    }

    // Affine header params: backedge arg `p + s` (`isub` counts as -s) or
    // `p` itself (s = 0, invariant).
    let mut steps: Vec<Option<i64>> = Vec::with_capacity(hparams.len());
    for (j, &p) in hparams.iter().enumerate() {
        if !func.dfg.value_type(p).is_int() {
            steps.push(None);
            continue;
        }
        let a = func.dfg.resolve_aliases(cont_args[j]);
        if a == p {
            steps.push(Some(0));
            continue;
        }
        let s = func
            .dfg
            .value_def(a)
            .inst()
            .and_then(|i| match func.dfg.insts[i] {
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } => {
                    for (x, c) in [(args[0], args[1]), (args[1], args[0])] {
                        if func.dfg.resolve_aliases(x) == p {
                            return iconst(func, c);
                        }
                    }
                    None
                }
                InstructionData::Binary {
                    opcode: Opcode::Isub,
                    args,
                } => {
                    if func.dfg.resolve_aliases(args[0]) == p {
                        return iconst(func, args[1]).map(|c| c.wrapping_neg());
                    }
                    None
                }
                _ => None,
            });
        steps.push(s);
    }

    // Loop values ambiently used past an exit edge would bind wrongly from a
    // peeled copy: same check punroll applies — every non-dominated use of a
    // loop value reachable from an exit target disqualifies.
    let mut lvals: FxHashSet<Value> = hparams.iter().copied().collect();
    for &b in &chain {
        lvals.extend(func.dfg.block_params(b).iter().copied());
        for i in func.layout.block_insts(b) {
            lvals.extend(func.dfg.inst_results(i).iter().copied());
        }
    }
    {
        let ambient = |func: &Function, b: Block| -> bool {
            for i in func.layout.block_insts(b) {
                if func
                    .dfg
                    .inst_values(i)
                    .any(|v| lvals.contains(&func.dfg.resolve_aliases(v)))
                {
                    return true;
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.args(&func.dfg.value_lists).any(|a| {
                        matches!(a, BlockArg::Value(v) if lvals.contains(&func.dfg.resolve_aliases(v)))
                    }) {
                        return true;
                    }
                }
            }
            false
        };
        let mut tgts: Vec<Block> = mid_exits.iter().map(|e| e.cone.seblk).collect();
        if let Some(ebc) = lexit {
            tgts.push(ebc.block(&func.dfg.value_lists));
        }
        for tgt in tgts {
            let mut seen: FxHashSet<Block> = FxHashSet::default();
            let mut stack = vec![tgt];
            while let Some(b) = stack.pop() {
                if body.contains(&b) || !seen.insert(b) || !dt.is_reachable(b) {
                    continue;
                }
                if seen.len() > 512 {
                    bail!("exit continuation too big");
                }
                // Any lval operand in the exit region is unsalvageable:
                // peeled copies branch to `tgt` directly, so a loop value
                // could never dominate — and semantically it would bind the
                // residual iteration, not the peeled one. Edge args are
                // remapped at the peeled edge, so only bare uses disqualify.
                if ambient(func, b) {
                    bail!("body value used outside exit edges");
                }
                for i in func.layout.block_insts(b) {
                    for bc in func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    {
                        stack.push(bc.block(&func.dfg.value_lists));
                    }
                }
            }
        }
    }

    // `pe` takes h's params verbatim from every entry edge — it is the
    // uniform affine base (`entry + k·s`) and gives multi-entry loops one
    // merge point. Copy blocks take no params at all: the chain is
    // single-pred, so each param binds eagerly from its incoming edge.
    //
    // When every outside entry passes the same `iconst` for a param
    // (digit loops: `acc=0`, `i=0`), seed copies with that constant so
    // `0*10+d` folds to `d` — LLVM's first digit is just the load.
    let entries_pre: Vec<Inst> = cfg
        .pred_iter(h)
        .filter(|p| !body.contains(&p.block))
        .map(|p| p.inst)
        .collect();
    let pe_iconst: Vec<Option<i64>> = (0..hparams.len())
        .map(|j| {
            let mut seen: Option<i64> = None;
            for &pi in &entries_pre {
                for bc in func.dfg.insts[pi]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != h {
                        continue;
                    }
                    let BlockArg::Value(v) = bc.args(&func.dfg.value_lists).nth(j)? else {
                        return None;
                    };
                    let c = iconst(func, v)?;
                    if *seen.get_or_insert(c) != c {
                        return None;
                    }
                }
            }
            seen
        })
        .collect();
    let pe = func.dfg.make_block();
    for &p in &hparams {
        let ty = func.dfg.value_type(p);
        func.dfg.append_block_param(pe, ty);
    }
    func.layout.insert_block(pe, h);
    let peps = func.dfg.block_params(pe).to_vec();
    let cblks: Vec<Vec<Block>> = (0..k)
        .map(|_| {
            chain
                .iter()
                .map(|_| {
                    let nb = func.dfg.make_block();
                    func.layout.insert_block(nb, h);
                    nb
                })
                .collect()
        })
        .collect();
    let pe_bases: Vec<Value> = peps
        .iter()
        .enumerate()
        .map(|(j, &p)| match pe_iconst[j] {
            Some(c) => {
                let ty = func.dfg.value_type(p);
                FuncCursor::new(func).at_bottom(pe).ins().iconst(ty, c)
            }
            None => p,
        })
        .collect();
    FuncCursor::new(func)
        .at_bottom(pe)
        .ins()
        .jump(cblks[0][0], &[]);

    let mpos: FxHashMap<usize, usize> = mid_exits
        .iter()
        .enumerate()
        .map(|(ei, e)| (e.pos, ei))
        .collect();
    // `nxt[j]` is the seed for h's param j at the NEXT copy — affine params
    // get their `entry + k·s` form regardless of the carried value.
    let mut nxt: Vec<Seed> = pe_bases.iter().map(|&p| Seed::Val(p)).collect();
    for kk in 0..k {
        let mut smap: FxHashMap<Value, Seed> = FxHashMap::default();
        for (j, &p) in hparams.iter().enumerate() {
            let s = match steps[j] {
                Some(s) => Seed::Aff(pe_bases[j], s.wrapping_mul(kk as i64)),
                None => nxt[j],
            };
            smap.insert(p, s);
        }
        // Params of mid-chain blocks, seeded from the pending edge args.
        let mut pend: Vec<Seed> = Vec::new();
        for (i, &b) in chain.iter().enumerate() {
            let nb = cblks[kk][i];
            if i > 0 {
                for (j, &sp) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                    smap.insert(sp, pend.get(j).copied().unwrap_or(Seed::Val(sp)));
                }
            }
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for &ii in &insts[..insts.len() - 1] {
                let mut kept = false;
                if let InstructionData::Binary { opcode, args } = func.dfg.insts[ii]
                    && matches!(opcode, Opcode::Iadd | Opcode::Isub)
                {
                    let fold = match (opcode, args) {
                        (Opcode::Iadd, [x, c]) | (Opcode::Iadd, [c, x])
                            if iconst(func, c).is_some() =>
                        {
                            match seed_of(func, &smap, x) {
                                Seed::Aff(bv, o) => {
                                    Some((bv, o.wrapping_add(iconst(func, c).unwrap())))
                                }
                                _ => None,
                            }
                        }
                        (Opcode::Isub, [x, c]) if iconst(func, c).is_some() => {
                            match seed_of(func, &smap, x) {
                                Seed::Aff(bv, o) => {
                                    Some((bv, o.wrapping_sub(iconst(func, c).unwrap())))
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some((bv, o)) = fold {
                        let r = func.dfg.resolve_aliases(func.dfg.first_result(ii));
                        smap.insert(r, Seed::Aff(bv, o));
                        kept = true;
                    }
                }
                if kept {
                    continue;
                }
                let ni = func.dfg.clone_inst(ii);
                // `-g`: the copy is the same source operation.
                func.set_srcloc(ni, func.srcloc(ii));
                let srcs: Vec<Value> = func.dfg.inst_values(ni).collect();
                let vals: Vec<Value> = srcs.iter().map(|&v| matv(func, nb, &mut smap, v)).collect();
                func.dfg.overwrite_inst_values(ni, vals.into_iter());
                func.layout.append_inst(ni, nb);
                let orig: Vec<Value> = func.dfg.inst_results(ii).to_vec();
                let new: Vec<Value> = func.dfg.inst_results(ni).to_vec();
                for (&o, &n) in orig.iter().zip(new.iter()) {
                    smap.insert(func.dfg.resolve_aliases(o), Seed::Val(n));
                }
            }
            let t = *insts.last().unwrap();
            fn eargs(
                func: &mut Function,
                nb: Block,
                smap: &mut FxHashMap<Value, Seed>,
                bc: BlockCall,
            ) -> Vec<BlockArg> {
                let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
                args.iter()
                    .map(|a| match a {
                        BlockArg::Value(v) => BlockArg::Value(matv(func, nb, smap, *v)),
                        a => *a,
                    })
                    .collect()
            }
            fn sargs(func: &Function, smap: &FxHashMap<Value, Seed>, bc: BlockCall) -> Vec<Seed> {
                bc.args(&func.dfg.value_lists)
                    .map(|a| match a {
                        BlockArg::Value(v) => seed_of(func, smap, v),
                        _ => unreachable!("peel: non-value edge arg"),
                    })
                    .collect()
            }
            match func.dfg.insts[t] {
                InstructionData::Jump { .. } if i + 1 < chain.len() => {
                    let bc = bcs_of(func, t)[0];
                    pend = sargs(func, &smap, bc);
                    FuncCursor::new(func)
                        .at_bottom(nb)
                        .ins()
                        .jump(cblks[kk][i + 1], &[]);
                }
                InstructionData::Jump { .. } => {
                    // Rotated backedge `jump h`.
                    if kk + 1 < k {
                        nxt = sargs(func, &smap, back_bc);
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .jump(cblks[kk + 1][0], &[]);
                    } else if full_site == ExactSite::Latch {
                        if let Some(ebc) = lexit {
                            let ex = eargs(func, nb, &mut smap, ebc);
                            let eblk = ebc.block(&func.dfg.value_lists);
                            FuncCursor::new(func).at_bottom(nb).ins().jump(eblk, &ex);
                        } else {
                            let cont = eargs(func, nb, &mut smap, back_bc);
                            FuncCursor::new(func).at_bottom(nb).ins().jump(h, &cont);
                        }
                    } else {
                        let cont = eargs(func, nb, &mut smap, back_bc);
                        FuncCursor::new(func).at_bottom(nb).ins().jump(h, &cont);
                    }
                }
                InstructionData::Brif { arg: c, .. } if mpos.contains_key(&i) => {
                    let e = &mid_exits[mpos[&i]];
                    let ex = eargs(func, nb, &mut smap, e.exit_bc);
                    if full_site == ExactSite::Mid(i) && kk + 1 >= k {
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .jump(e.cone.seblk, &ex);
                        for &dead_b in &cblks[kk][i + 1..] {
                            func.layout.remove_block(dead_b);
                        }
                        break;
                    }
                    let carg = matv(func, nb, &mut smap, c);
                    pend = sargs(func, &smap, e.cont_bc);
                    let nxtblk = cblks[kk][i + 1];
                    let mut pos = FuncCursor::new(func).at_bottom(nb);
                    if e.epos == 0 {
                        pos.ins().brif(carg, e.cone.seblk, &ex, nxtblk, &[]);
                    } else {
                        pos.ins().brif(carg, nxtblk, &[], e.cone.seblk, &ex);
                    }
                }
                InstructionData::Brif { arg: c, .. } => {
                    // Do-while latch.
                    let carg = matv(func, nb, &mut smap, c);
                    let ebc = lexit.unwrap();
                    let ex = eargs(func, nb, &mut smap, ebc);
                    let eblk = ebc.block(&func.dfg.value_lists);
                    if full_site == ExactSite::Latch && kk + 1 >= k {
                        FuncCursor::new(func).at_bottom(nb).ins().jump(eblk, &ex);
                    } else {
                        let (ctgt, cargs) = if kk + 1 < k {
                            nxt = sargs(func, &smap, back_bc);
                            (cblks[kk + 1][0], Vec::new())
                        } else {
                            (h, eargs(func, nb, &mut smap, back_bc))
                        };
                        let cpos = bcs
                            .iter()
                            .position(|bc| bc.block(&func.dfg.value_lists) == h)
                            .unwrap();
                        let mut pos = FuncCursor::new(func).at_bottom(nb);
                        if cpos == 0 {
                            pos.ins().brif(carg, ctgt, &cargs, eblk, &ex);
                        } else {
                            pos.ins().brif(carg, eblk, &ex, ctgt, &cargs);
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    // Redirect every outside-the-body entry edge from h to pe.
    let entries: Vec<(Block, Inst)> = cfg
        .pred_iter(h)
        .filter(|p| !body.contains(&p.block))
        .map(|p| (p.block, p.inst))
        .collect();
    for (_pb, pi) in entries {
        let ndest = func.dfg.insts[pi]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .len();
        for slot in 0..ndest {
            let dfg = &mut func.dfg;
            let bc = &mut dfg.insts[pi]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[slot];
            if bc.block(&dfg.value_lists) == h {
                let args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
                *bc = BlockCall::new(pe, args.iter().copied(), &mut dfg.value_lists);
            }
        }
    }
    Some(())
}

fn bcs_of(func: &Function, i: Inst) -> Vec<BlockCall> {
    func.dfg.insts[i]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .to_vec()
}

// ---------------------------------------------------------------------------
// Unroll-and-jam (PLIRON_JAM)
// ---------------------------------------------------------------------------

/// A brif mid-exit shared by the inner- and outer-chain walks: one dest
/// continues the chain, the other leaves it.
struct JamExit {
    /// Chain position of the exiting block.
    pos: usize,
    /// In-body continue edge.
    cont_bc: BlockCall,
    /// Out-of-body edge.
    exit_bc: BlockCall,
    /// `exit_bc` target.
    tgt: Block,
    /// Position (0/1) of the exit dest in the original `brif`.
    epos: usize,
    /// Dominance cone of `tgt` (non-body blocks), RPO order.
    corder: Vec<Block>,
    /// Loop/body values referenced inside `corder`, appended as clone
    /// params.
    lvals: Vec<Value>,
    /// The shared clone root, when `lvals` is non-empty.
    clone_root: Option<Block>,
}

/// Unroll-and-jam: outer loop `olp` (header `oh`) whose body is a linear
/// chain wrapping exactly one linear-chain inner loop gets J cloned copies
/// of its body with the J inner loops fused into ONE inner loop — each
/// fused iteration does the work of J consecutive outer iterations.
/// Values independent of the outer IV are emitted once per fused
/// iteration (shared loads/checks); IV-dependent values get J clones, so
/// every output element's arithmetic keeps its original scalar order —
/// bitwise-identical results with J independent dependency chains. The
/// original nest remains as the remainder for the last `n % J` outer
/// iterations and for any shape the fusion can't cover.
fn run_jam(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    olp: Loop,
    oh: Block,
    name: &str,
) -> Option<Vec<Block>> {
    macro_rules! bail {
        ($why:expr) => {{
            if debug() {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "jam {name} block{}: {}", oh.as_u32(), $why) };
            }
            return None;
        }};
    }
    let j = JAM;
    if debug() {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::punroll", "jam {name} block{}: try", oh.as_u32())
        };
    }
    if !dt.is_reachable(oh) || func.layout.is_cold(oh) {
        bail!("header unreachable/cold");
    }
    let ilp = la
        .loops()
        .find(|&c| la.loop_parent(c) == Some(olp))
        .unwrap();
    if la.loops().any(|c| la.loop_parent(c) == Some(ilp)) {
        bail!("inner not innermost");
    }
    let ih = la.loop_header(ilp);
    let obody: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, olp))
        .collect();
    let ibody: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, ilp))
        .collect();

    // ---- inner chain walk (linear chain; exits split into the single
    //      normal `post` exit and cold side exits) ----
    let mut ichain = vec![ih];
    let mut iexits: Vec<JamExit> = Vec::new(); // cold side exits only
    let mut ipost: Option<(usize, BlockCall, BlockCall, usize)> = None; // pos, cont_bc, post_bc, epos
    let mut post: Option<Block> = None;
    let ilatch;
    loop {
        let cur = *ichain.last().unwrap();
        if func.layout.is_cold(cur) {
            bail!("cold block in inner chain");
        }
        let t = func.layout.last_inst(cur)?;
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                let nb = destination.block(&func.dfg.value_lists);
                if nb == ih || !ibody.contains(&nb) || ichain.contains(&nb) {
                    bail!("nonlinear inner chain");
                }
                ichain.push(nb);
                if ichain.len() > MAX_CHAIN {
                    bail!("inner chain too long");
                }
            }
            InstructionData::Brif { .. } => {
                let dests: Vec<BlockCall> = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .to_vec();
                let d0 = dests[0].block(&func.dfg.value_lists);
                let d1 = dests[1].block(&func.dfg.value_lists);
                if d0 == ih || d1 == ih {
                    ilatch = cur;
                    break;
                }
                let (cont_bc, exit_bc, epos) = if ibody.contains(&d0) && !ibody.contains(&d1) {
                    (dests[0], dests[1], 1)
                } else if ibody.contains(&d1) && !ibody.contains(&d0) {
                    (dests[1], dests[0], 0)
                } else {
                    bail!("nonlinear inner chain");
                };
                let eb = exit_bc.block(&func.dfg.value_lists);
                let nb = cont_bc.block(&func.dfg.value_lists);
                if ichain.contains(&nb) {
                    bail!("nonlinear inner chain");
                }
                if obody.contains(&eb) {
                    // The normal loop exit continuing the outer chain.
                    if post.is_some() {
                        bail!("multiple inner exits");
                    }
                    post = Some(eb);
                    ipost = Some((ichain.len() - 1, cont_bc, exit_bc, epos));
                } else {
                    if !func.layout.is_cold(eb) {
                        bail!("inner exit to warm out-of-loop block");
                    }
                    iexits.push(JamExit {
                        pos: ichain.len() - 1,
                        cont_bc,
                        exit_bc,
                        tgt: eb,
                        epos,
                        corder: Vec::new(),
                        lvals: Vec::new(),
                        clone_root: None,
                    });
                }
                ichain.push(nb);
                if ichain.len() > MAX_CHAIN {
                    bail!("inner chain too long");
                }
            }
            _ => bail!("unhandled inner terminator"),
        }
    }
    if ibody.len() != ichain.len() {
        bail!("extra inner blocks");
    }
    let (ipos, _ipcont, ipost_bc, _ipepos) = ipost?;
    let post = post?;
    // The inner latch's non-backedge dest is the loop exit — it must be
    // the same `post`.
    {
        let lt = func.layout.last_inst(ilatch).unwrap();
        for bc in
            func.dfg.insts[lt].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            let d = bc.block(&func.dfg.value_lists);
            if d != ih && d != post {
                bail!("inner latch exits elsewhere");
            }
        }
    }
    // Inner-body insts: pure or loads only (they get cloned J ways).
    let mut n_inner = 0usize;
    for &b in &ichain {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for &i in &insts[..insts.len() - 1] {
            n_inner += 1;
            let op = func.dfg.insts[i].opcode();
            if op.is_terminator()
                || op.is_branch()
                || op.is_call()
                || op.can_store()
                || op.other_side_effects()
            {
                bail!("unclonable inner inst");
            }
            if func
                .dfg
                .inst_args(i)
                .iter()
                .chain(func.dfg.inst_results(i).iter())
                .any(|&v| func.dfg.value_type(v).is_vector())
            {
                bail!("vector inner inst");
            }
        }
    }
    if n_inner > MAX_JAM_BODY {
        bail!("inner body too big");
    }

    // ---- outer chain walk (inner loop = opaque element) ----
    // oh must be a header-tested counted loop: `brif` with a counting
    // `icmp` and one in-body cont dest.
    let lt = func.layout.last_inst(oh)?;
    let dests: Vec<BlockCall> = func.dfg.insts[lt]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .to_vec();
    if dests.len() != 2 || !matches!(func.dfg.insts[lt], InstructionData::Brif { .. }) {
        bail!("outer header not a brif");
    }
    let (ocont_bc, oexit_bc, ocpos) = if obody.contains(&dests[0].block(&func.dfg.value_lists))
        && !obody.contains(&dests[1].block(&func.dfg.value_lists))
    {
        (dests[0], dests[1], 1)
    } else if obody.contains(&dests[1].block(&func.dfg.value_lists))
        && !obody.contains(&dests[0].block(&func.dfg.value_lists))
    {
        (dests[1], dests[0], 0)
    } else {
        bail!("outer header dests not body/exit");
    };
    // Counted test on the header guard.
    let ohparams = func.dfg.block_params(oh).to_vec();
    let InstructionData::Brif { arg: gc, .. } = func.dfg.insts[lt] else {
        unreachable!()
    };
    let Some(gci) = func.dfg.resolved_value_def(gc).inst() else {
        bail!("outer cond not an icmp");
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: gcc,
        args: [gx, gy],
    } = func.dfg.insts[gci]
    else {
        bail!("outer cond not an icmp");
    };
    let gcc = if ocpos == 1 { gcc } else { gcc.complement() };
    // iv param + step + bound (header-tested `a cc bound`).
    let mut ocnt: Option<(usize, i64, Value, bool, bool)> = None; // pidx, step, bound, le, signed
    for (a, b, cc) in [(gx, gy, gcc), (gy, gx, gcc.swap_args())] {
        let (le, signed) = match cc {
            IntCC::UnsignedLessThan => (false, false),
            IntCC::UnsignedLessThanOrEqual => (true, false),
            IntCC::SignedLessThan => (false, true),
            IntCC::SignedLessThanOrEqual => (true, true),
            _ => continue,
        };
        let Some((pidx, _d)) = affine_param(func, oh, a) else {
            continue;
        };
        let pty = func.dfg.value_type(ohparams[pidx]);
        if !pty.is_int() || pty.bits() < 16 || pty.bits() > 64 {
            continue;
        }
        // Bound: loop-invariant (def outside olp, or an oh param passed
        // back unchanged on the latch edge).
        let b = func.dfg.resolve_aliases(b);
        let mut ok = false;
        if let Some(bi) = func.dfg.value_def(b).inst() {
            if let Some(bb) = func.layout.inst_block(bi)
                && !obody.contains(&bb)
            {
                ok = true;
            }
        } else if let Some(q) = param_idx(func, oh, b) {
            // Must come back unchanged: checked once the latch is found;
            // tentatively accept and verify later.
            ok = true;
            let _ = q;
        }
        if !ok {
            continue;
        }
        ocnt = Some((pidx, 0, b, le, signed));
        break;
    }
    let Some((opidx, _, obound, ole, osigned)) = ocnt else {
        bail!("no outer counting test");
    };
    let ivp = ohparams[opidx];

    // Walk the outer chain: oh -> pre* -> INNER -> post* -> latch.
    let mut opre: Vec<Block> = Vec::new();
    let mut opost: Vec<Block> = Vec::new();
    let mut oexits: Vec<JamExit> = Vec::new();
    let mut seen_inner = false;
    let mut into_inner: Option<(usize, BlockCall)> = None;
    let olatch;
    {
        // Position counters are indices into (opre ++ opost); pre-INNER
        // exits keep indices < inner_pos.
        let mut cur = ocont_bc.block(&func.dfg.value_lists);
        // The first pre block is entered through the header's cont edge;
        // it may itself be ih (empty pre chain).
        let mut pending_in = Some(ocont_bc);
        loop {
            if cur == ih {
                if seen_inner {
                    bail!("inner entered twice");
                }
                seen_inner = true;
                into_inner = Some((opre.len() + opost.len(), pending_in.take().unwrap()));
                cur = post;
                if cur == oh {
                    bail!("inner exit straight to header");
                }
                continue;
            }
            if seen_inner {
                opost.push(cur);
            } else {
                opre.push(cur);
            }
            if !obody.contains(&cur) || func.layout.is_cold(cur) {
                bail!("outer chain block out of body/cold");
            }
            if opre.len() + opost.len() > MAX_CHAIN + 2 {
                bail!("outer chain too long");
            }
            let t = func.layout.last_inst(cur).unwrap();
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    let nb = destination.block(&func.dfg.value_lists);
                    if nb == oh {
                        olatch = Some(cur);
                        break;
                    }
                    pending_in = Some(destination);
                    cur = nb;
                }
                InstructionData::Brif { .. } => {
                    let d: Vec<BlockCall> = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .to_vec();
                    let d0 = d[0].block(&func.dfg.value_lists);
                    let d1 = d[1].block(&func.dfg.value_lists);
                    if d0 == oh || d1 == oh {
                        olatch = Some(cur);
                        break;
                    }
                    let (cont_bc, exit_bc, epos) = if d0 == ih && !ibody.contains(&d1)
                        || (obody.contains(&d0) && !obody.contains(&d1))
                    {
                        (d[0], d[1], 1)
                    } else if d1 == ih && !ibody.contains(&d0)
                        || (obody.contains(&d1) && !obody.contains(&d0))
                    {
                        (d[1], d[0], 0)
                    } else {
                        bail!("nonlinear outer chain");
                    };
                    let cb = cont_bc.block(&func.dfg.value_lists);
                    let eb = exit_bc.block(&func.dfg.value_lists);
                    if !func.layout.is_cold(eb) && cb != ih {
                        bail!("outer side exit to warm block");
                    }
                    oexits.push(JamExit {
                        pos: opre.len() + opost.len() - 1,
                        cont_bc,
                        exit_bc,
                        tgt: eb,
                        epos,
                        corder: Vec::new(),
                        lvals: Vec::new(),
                        clone_root: None,
                    });
                    if cb == ih {
                        pending_in = Some(cont_bc);
                    }
                    cur = cb;
                }
                _ => bail!("unhandled outer terminator"),
            }
        }
    }
    let Some(olatch) = olatch else {
        bail!("no outer latch");
    };
    if !seen_inner {
        bail!("inner not on outer chain");
    }
    let (inner_pos, ientry_bc) = into_inner.unwrap();
    // Structural checks: outer chain + inner chain == outer body; ih's
    // only outside pred is the chain; post's preds are the inner exit
    // only.
    if obody.len() != ibody.len() + 1 + opre.len() + opost.len() {
        bail!("extra outer blocks");
    }
    for p in cfg.pred_iter(ih) {
        if !ibody.contains(&p.block) && p.block != opre.last().copied().unwrap_or(oh) {
            bail!("inner has extra entries");
        }
    }
    for p in cfg.pred_iter(post) {
        if !ibody.contains(&p.block) {
            bail!("post has extra preds");
        }
    }
    for &b in opre.iter().chain(opost.iter()) {
        let preds: Vec<_> = cfg.pred_iter(b).collect();
        if preds.len() != 1 {
            bail!("outer chain block has extra preds");
        }
    }
    // The latch's non-oh dest (brif latch) may exit the outer loop; a jump
    // latch is fine. oh params bound on the latch edge: used for the bound
    // invariance check below and cloned through J copies automatically.
    {
        let lt = func.layout.last_inst(olatch).unwrap();
        for bc in
            func.dfg.insts[lt].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            let d = bc.block(&func.dfg.value_lists);
            if d != oh && !func.layout.is_cold(d) {
                bail!("outer latch exits to warm block");
            }
        }
    }
    // All edge args must be plain values.
    let edge_args_ok = |bc: BlockCall| {
        bc.args(&func.dfg.value_lists)
            .all(|a| matches!(a, BlockArg::Value(_)))
    };
    for bc in [ientry_bc, ipost_bc]
        .into_iter()
        .chain(iexits.iter().flat_map(|e| [e.cont_bc, e.exit_bc]))
        .chain(oexits.iter().flat_map(|e| [e.cont_bc, e.exit_bc]))
        .chain([ocont_bc, oexit_bc])
    {
        if !edge_args_ok(bc) {
            bail!("non-value edge arg");
        }
    }
    // Outer step: the latch's binding for the iv param, traced through
    // pass-through inner params, must be `iv + s`.
    let latch_bc = {
        let lt = func.layout.last_inst(olatch).unwrap();
        func.dfg.insts[lt]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .copied()
            .find(|bc| bc.block(&func.dfg.value_lists) == oh)
            .unwrap()
    };
    let latched: Vec<Value> = latch_bc
        .args(&func.dfg.value_lists)
        .filter_map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect();
    if latched.len() != ohparams.len() {
        bail!("outer latch arity");
    }
    // Trace `v` through pass-through block params: if v is a param of a
    // block whose only meaningful bindings copy it unchanged, look at the
    // value bound on the edge entering that block's "context" — for inner
    // params that's the entry edge (latch edges bind the param itself).
    let iv_next = {
        let mut v = latched[opidx];
        for _ in 0..16 {
            let resolved = func.dfg.resolve_aliases(v);
            if resolved != v {
                v = resolved;
                continue;
            }
            if let cranelift_codegen::ir::ValueDef::Param(b, q) = func.dfg.value_def(v) {
                if ibody.contains(&b) {
                    // Param of an inner block: pass-through requires the
                    // inner latch to bind it back to itself.
                    let mut passthrough = true;
                    for bc in func.dfg.insts[func.layout.last_inst(ilatch).unwrap()]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    {
                        if bc.block(&func.dfg.value_lists) == b {
                            match bc.args(&func.dfg.value_lists).nth(q) {
                                Some(BlockArg::Value(a)) if func.dfg.resolve_aliases(a) == v => {}
                                _ => passthrough = false,
                            }
                        }
                    }
                    if !passthrough {
                        break;
                    }
                    // Follow the edge that enters `b`'s context: for ih
                    // it's the entry edge; for other inner blocks it's
                    // the chain predecessor's cont/jump edge.
                    let mut next = None;
                    if b == ih {
                        next = ientry_bc
                            .args(&func.dfg.value_lists)
                            .nth(q)
                            .and_then(|a| match a {
                                BlockArg::Value(v) => Some(v),
                                _ => None,
                            });
                    } else {
                        // Find the chain predecessor's edge into b.
                        let pos = ichain.iter().position(|&x| x == b).unwrap();
                        let pb = ichain[pos - 1];
                        let pi = func.layout.last_inst(pb).unwrap();
                        for bc in func.dfg.insts[pi]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        {
                            if bc.block(&func.dfg.value_lists) == b {
                                next =
                                    bc.args(&func.dfg.value_lists).nth(q).and_then(|a| match a {
                                        BlockArg::Value(v) => Some(v),
                                        _ => None,
                                    });
                            }
                        }
                    }
                    match next {
                        Some(nv) => {
                            v = nv;
                            continue;
                        }
                        None => break,
                    }
                }
            }
            break;
        }
        v
    };
    let Some((spidx, step)) = affine_param(func, oh, iv_next) else {
        bail!("outer step not affine");
    };
    if spidx != opidx || step <= 0 {
        bail!("outer step not affine");
    }
    // Bound used by the header guard: if it's an oh param it must be
    // passed back unchanged.
    if func.dfg.value_def(obound).inst().is_none()
        && let Some(q) = param_idx(func, oh, obound)
        && latched[q] != obound
    {
        bail!("bound mutates on backedge");
    }

    // ---- dep set: values that vary across the J tile (transitively
    //      dependent on the outer IV) ----
    let mut dep: FxHashSet<Value> = FxHashSet::default();
    dep.insert(ivp);
    loop {
        let mut changed = false;
        for &b in &obody {
            for i in func.layout.block_insts(b) {
                let any_dep = func
                    .dfg
                    .inst_values(i)
                    .any(|v| dep.contains(&func.dfg.resolve_aliases(v)));
                if any_dep {
                    for &r in func.dfg.inst_results(i) {
                        changed |= dep.insert(func.dfg.resolve_aliases(r));
                    }
                }
            }
            // Params: dep if any incoming edge binds a dep arg.
            for p in cfg.pred_iter(b) {
                for bc in func.dfg.insts[p.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != b {
                        continue;
                    }
                    for (q, a) in bc.args(&func.dfg.value_lists).enumerate() {
                        if let BlockArg::Value(a) = a
                            && dep.contains(&func.dfg.resolve_aliases(a))
                            && let Some(&pp) = func.dfg.block_params(b).get(q)
                        {
                            changed |= dep.insert(func.dfg.resolve_aliases(pp));
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    if dep.contains(&obound) {
        bail!("bound varies");
    }
    for (q, &p) in ohparams.iter().enumerate() {
        if q != opidx && dep.contains(&p) {
            bail!("non-iv header param varies");
        }
    }
    // The exit-to-post condition must be invariant (all copies exit the
    // fused inner loop together).
    {
        let exblk = ichain[ipos];
        let ti = func.layout.last_inst(exblk).unwrap();
        let InstructionData::Brif { arg: c, .. } = func.dfg.insts[ti] else {
            unreachable!()
        };
        if dep.contains(&func.dfg.resolve_aliases(c)) {
            bail!("inner exit cond varies");
        }
    }
    // ---- side exits: shared cone clones when the target's dominance cone
    //      references body values (punroll's shape: one cold target fed by
    //      per-copy edge args) ----
    let lvals_all: FxHashSet<Value> = {
        let mut s = FxHashSet::default();
        for &b in obody.iter() {
            for &p in func.dfg.block_params(b) {
                s.insert(func.dfg.resolve_aliases(p));
            }
            for i in func.layout.block_insts(b) {
                for &r in func.dfg.inst_results(i) {
                    s.insert(func.dfg.resolve_aliases(r));
                }
            }
        }
        s
    };
    for e in iexits.iter_mut().chain(oexits.iter_mut()) {
        let scone: Vec<Block> = func
            .layout
            .blocks()
            .filter(|&b| !obody.contains(&b) && dt.is_reachable(b) && dt.block_dominates(e.tgt, b))
            .collect();
        let mut lset: FxHashSet<Value> = FxHashSet::default();
        let mut bad = false;
        let mut sinsts = 0usize;
        for &cb in &scone {
            for i in func.layout.block_insts(cb) {
                sinsts += 1;
                for v in func.dfg.inst_values(i) {
                    let v = func.dfg.resolve_aliases(v);
                    if lvals_all.contains(&v) && lset.insert(v) {
                        e.lvals.push(v);
                    }
                }
                let op = func.dfg.insts[i].opcode();
                if matches!(
                    op,
                    Opcode::TryCall | Opcode::TryCallIndirect | Opcode::BrTable
                ) {
                    bad = true;
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = func.dfg.resolve_aliases(v);
                            if lvals_all.contains(&v) && lset.insert(v) {
                                e.lvals.push(v);
                            }
                        }
                    }
                    if obody.contains(&bc.block(&func.dfg.value_lists)) {
                        bail!("exit cone re-enters loop");
                    }
                }
            }
        }
        if !e.lvals.is_empty() && (bad || scone.len() > 8 || sinsts > 48) {
            bail!("side-exit cone too big");
        }
        e.corder = scone;
    }
    // Outside uses of body values must stay inside side-exit cones.
    {
        let mut coneblks: FxHashSet<Block> = FxHashSet::default();
        for e in iexits.iter().chain(oexits.iter()) {
            coneblks.extend(e.corder.iter().copied());
        }
        for b in func.layout.blocks() {
            if obody.contains(&b) || coneblks.contains(&b) || !dt.is_reachable(b) {
                continue;
            }
            for i in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(i) {
                    let v = func.dfg.resolve_aliases(v);
                    if lvals_all.contains(&v) && !dep.contains(&v) {
                        bail!("invariant body value used outside");
                    }
                    if lvals_all.contains(&v) {
                        bail!("body value used outside");
                    }
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = func.dfg.resolve_aliases(v);
                            if lvals_all.contains(&v) {
                                bail!("body value used outside");
                            }
                        }
                    }
                }
            }
        }
    }
    // Post-chain stores may not feed a later tile element's inner loads.
    // Heuristic: every post-chain store's base root must differ from every
    // inner load's base root (distinct SSA roots ⇒ no cross-tile memory
    // dependence for well-formed input).
    {
        let root_of = |func: &Function, mut v: Value| -> Option<Value> {
            for _ in 0..32 {
                v = func.dfg.resolve_aliases(v);
                let Some(i) = func.dfg.value_def(v).inst() else {
                    return Some(v);
                };
                match func.dfg.insts[i] {
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    } => {
                        // Follow the non-iconst operand.
                        let (a, b) = (args[0], args[1]);
                        if iconst(func, a).is_some() {
                            v = b;
                        } else {
                            v = a;
                        }
                    }
                    _ => return Some(v),
                }
            }
            None
        };
        let mut lbases: FxHashSet<Value> = FxHashSet::default();
        for &b in &ichain {
            for i in func.layout.block_insts(b) {
                if func.dfg.insts[i].opcode().can_load()
                    && let Some(&addr) = func.dfg.inst_args(i).first()
                    && let Some(r) = root_of(func, addr)
                {
                    lbases.insert(func.dfg.resolve_aliases(r));
                } else if func.dfg.insts[i].opcode().can_load() {
                    bail!("un analyzable inner load");
                }
            }
        }
        for &b in &opost {
            for i in func.layout.block_insts(b) {
                let op = func.dfg.insts[i].opcode();
                if op.can_store() || op.is_call() || op.other_side_effects() {
                    if op.can_store() {
                        let args = func.dfg.inst_args(i);
                        match args.last().and_then(|&a| root_of(func, a)) {
                            Some(r) if !lbases.contains(&func.dfg.resolve_aliases(r)) => {}
                            _ => bail!("post-store may feed inner loads"),
                        }
                    } else {
                        bail!("unclonable post inst");
                    }
                }
            }
        }
    }
    // Pre-chain insts must be pure or loads (cloned per copy).
    for &b in &opre {
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op.is_call() || op.can_store() || op.other_side_effects() {
                bail!("unclonable pre inst");
            }
        }
    }

    // ---- emission ----
    // Value maps: `vmaps[d][v]` is copy d's image of v; `dep` values get
    // per-d images, the rest share one.
    let mut vmaps: Vec<FxHashMap<Value, Value>> = (0..j).map(|_| FxHashMap::default()).collect();

    // Side-exit cone clones (shared across all J copies; each copy's edge
    // binds the cone's loop-value params).
    for e in iexits.iter_mut().chain(oexits.iter_mut()) {
        if e.lvals.is_empty() {
            continue;
        }
        let cset: FxHashSet<Block> = e.corder.iter().copied().collect();
        e.corder = cone_rpo(func, e.tgt, &cset);
        let cold = func.layout.is_cold(e.tgt);
        let mut scmap: FxHashMap<Block, Block> = FxHashMap::default();
        for (bi, &b) in e.corder.clone().iter().enumerate() {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            if bi == 0 {
                for &lv in &e.lvals {
                    let ty = func.dfg.value_type(lv);
                    func.dfg.append_block_param(nb, ty);
                }
            }
            func.layout.insert_block(nb, oh);
            if cold && func.layout.is_cold(b) {
                func.layout.set_cold(nb);
            }
            scmap.insert(b, nb);
        }
        let root = scmap[&e.tgt];
        e.clone_root = Some(root);
        let orig_arity = func.dfg.block_params(e.tgt).len();
        let mut xmap: FxHashMap<Value, Value> = FxHashMap::default();
        for (i, &lv) in e.lvals.iter().enumerate() {
            xmap.insert(lv, func.dfg.block_params(root)[orig_arity + i]);
        }
        emit_cone_clone(func, &e.corder, &scmap, &mut xmap);
    }

    // ojh: jammed outer header — same params/insts as oh, but the guard
    // demands budget for all J tile elements: rem = bound - a0 > (J-1)*step.
    let jam_ok;
    let ojh = func.dfg.make_block();
    for &p in &ohparams {
        let ty = func.dfg.value_type(p);
        func.dfg.append_block_param(ojh, ty);
    }
    func.layout.insert_block(ojh, oh);
    let ojhparams = func.dfg.block_params(ojh).to_vec();
    for d in 0..j {
        for (q, &p) in ohparams.iter().enumerate() {
            vmaps[d].insert(func.dfg.resolve_aliases(p), ojhparams[q]);
        }
    }
    {
        // Clone oh's non-terminator insts verbatim (incl. its consts).
        let insts: Vec<Inst> = func.layout.block_insts(oh).collect();
        let mut omap: FxHashMap<Value, Value> = FxHashMap::default();
        for (q, &p) in ohparams.iter().enumerate() {
            omap.insert(func.dfg.resolve_aliases(p), ojhparams[q]);
        }
        let nbmap: FxHashMap<Block, Block> = FxHashMap::default();
        for &ii in &insts[..insts.len() - 1] {
            if ii == gci {
                continue; // the counting icmp is replaced by the jam guard
            }
            let src = func.dfg.insts[ii];
            let data = {
                let mut m = Vm {
                    func,
                    vmap: &omap,
                    bmap: &nbmap,
                };
                src.map(&mut m)
            };
            let ni = func.dfg.make_inst(data);
            let ctv = func.dfg.ctrl_typevar(ii);
            func.set_srcloc(ni, func.srcloc(ii));
            func.dfg.make_inst_results(ni, ctv);
            func.layout.append_inst(ni, ojh);
            for (&o, &nv) in func
                .dfg
                .inst_results(ii)
                .iter()
                .zip(func.dfg.inst_results(ni).iter())
            {
                omap.insert(func.dfg.resolve_aliases(o), nv);
            }
        }
        for d in 0..j {
            for (&o, &n) in omap.iter() {
                vmaps[d].insert(o, n);
            }
        }
        // Jam guard: all J tile entries must pass `a0 + i*step cc bound`,
        // i.e. the last: (bound - a0) > (J-1)*step — punroll's widened
        // budget test.
        let ity = func.dfg.value_type(ivp);
        let wty = if ity.bits() <= 32 { types::I64 } else { ity };
        let mut pos = FuncCursor::new(func).at_bottom(ojh);
        let boundv = omap
            .get(&obound)
            .copied()
            .unwrap_or_else(|| *vmaps[0].get(&obound).unwrap_or(&obound));
        let a0 = ojhparams[opidx];
        let cc = match (osigned, ole) {
            (true, true) => IntCC::SignedLessThanOrEqual,
            (true, false) => IntCC::SignedLessThan,
            (false, true) => IntCC::UnsignedLessThanOrEqual,
            (false, false) => IntCC::UnsignedLessThan,
        };
        let ok1 = pos.ins().icmp(cc, a0, boundv);
        let (a0w, bw) = if wty != ity && osigned {
            (pos.ins().sextend(wty, a0), pos.ins().sextend(wty, boundv))
        } else if wty != ity {
            (pos.ins().uextend(wty, a0), pos.ins().uextend(wty, boundv))
        } else {
            (a0, boundv)
        };
        let rem = pos.ins().isub(bw, a0w);
        let lim = pos.ins().iconst(wty, (j as i64 - 1) * step);
        let ok2 = pos.ins().icmp(
            if ole {
                IntCC::UnsignedGreaterThanOrEqual
            } else {
                IntCC::UnsignedGreaterThan
            },
            rem,
            lim,
        );
        let ok = pos.ins().band(ok1, ok2);
        // The guard brif is emitted once `pre_0` exists.
        jam_ok = Some(ok);
    }

    // ---- create fused/cloned blocks ----
    // Pre chain: a full clone per copy (params 1:1; for empty pre chain one
    // fresh entry block per copy).
    let mut preblk: Vec<Vec<Block>> = Vec::new();
    for _ in 0..j {
        let mut row = Vec::new();
        if opre.is_empty() {
            let nb = func.dfg.make_block();
            func.layout.insert_block(nb, oh);
            row.push(nb);
        }
        for &b in &opre {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            func.layout.insert_block(nb, oh);
            row.push(nb);
        }
        preblk.push(row);
    }
    // Fused inner blocks: `dep` params expand to J slots; `poff[b][q]`
    // records (first slot index, is_dep).
    let mut fblk: FxHashMap<Block, Block> = FxHashMap::default();
    let mut poff: FxHashMap<Block, Vec<(usize, bool)>> = FxHashMap::default();
    for &b in &ichain {
        let fb = func.dfg.make_block();
        let mut offs = Vec::new();
        for &p in func.dfg.block_params(b).to_vec().iter() {
            let ty = func.dfg.value_type(p);
            let isdep = dep.contains(&func.dfg.resolve_aliases(p));
            offs.push((func.dfg.block_params(fb).len(), isdep));
            for _ in 0..if isdep { j } else { 1 } {
                func.dfg.append_block_param(fb, ty);
            }
        }
        poff.insert(b, offs);
        func.layout.insert_block(fb, oh);
        fblk.insert(b, fb);
    }
    for &b in &ichain {
        let fbp = func.dfg.block_params(fblk[&b]).to_vec();
        for (q, &p) in func.dfg.block_params(b).to_vec().iter().enumerate() {
            let (off, isdep) = poff[&b][q];
            let p = func.dfg.resolve_aliases(p);
            for d in 0..j {
                vmaps[d].insert(p, fbp[off + if isdep { d } else { 0 }]);
            }
        }
    }
    // Tails: a full clone per copy of the post chain.
    let mut tailblk: Vec<Vec<Block>> = Vec::new();
    for _ in 0..j {
        let mut row = Vec::new();
        for &b in &opost {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            func.layout.insert_block(nb, oh);
            row.push(nb);
        }
        tailblk.push(row);
    }
    let fih = fblk[&ih];
    let ity = func.dfg.value_type(ivp);

    // j_d = a0 + d*step at the top of each copy's first pre block (d>0;
    // d==0 uses the header param directly, already seeded in `vmaps`).
    for d in 1..j {
        let mut pos = FuncCursor::new(func).at_first_insertion_point(preblk[d][0]);
        let dc = pos.ins().iconst(ity, (d as i64).wrapping_mul(step));
        let jd = pos.ins().iadd(ojhparams[opidx], dc);
        vmaps[d].insert(func.dfg.resolve_aliases(ivp), jd);
    }

    let ex_tgt = |e: &JamExit| e.clone_root.unwrap_or(e.tgt);

    // ---- pre chain emission ----
    // The into-inner edge sits on `opre.last()` (or oh for empty pre).
    for d in 0..j {
        for (pi, &b) in opre.iter().enumerate() {
            let nb = preblk[d][pi];
            for (q, &p) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                vmaps[d].insert(func.dfg.resolve_aliases(p), func.dfg.block_params(nb)[q]);
            }
            jam_emit_flat(func, b, nb, d, &mut vmaps);
            let t = func.layout.last_inst(b).unwrap();
            let is_into = inner_pos > 0 && pi == opre.len() - 1;
            match func.dfg.insts[t] {
                InstructionData::Jump { .. } => {
                    // Either the into-inner edge (last pre block) or a
                    // chain-internal jump.
                    if is_into {
                        // Flow continues to the next copy's pre chain; the
                        // final copy's entry into the fused inner loop is
                        // emitted after this loop.
                        if d + 1 < j {
                            let args: Vec<BlockArg> = jam_flat_args(func, d + 1, ocont_bc, &vmaps);
                            FuncCursor::new(func)
                                .at_bottom(nb)
                                .ins()
                                .jump(preblk[d + 1][0], &args);
                        }
                    } else {
                        let bc = func.dfg.insts[t]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                            [0];
                        let args = jam_flat_args(func, d, bc, &vmaps);
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .jump(preblk[d][pi + 1], &args);
                    }
                }
                InstructionData::Brif { arg: c, .. } => {
                    let c = func.dfg.resolve_aliases(c);
                    let cm = *vmaps[d].get(&c).unwrap_or(&c);
                    let e = oexits
                        .iter()
                        .find(|e| opre.get(e.pos).copied() == Some(b) && e.pos == pi)
                        .expect("jam: pre brif without exit");
                    let cont_t = if is_into {
                        // cont is the into-inner edge: the check gates
                        // inner entry for this copy — continue to the next
                        // copy's pre chain (or fih for the last).
                        if d + 1 < j { preblk[d + 1][0] } else { fih }
                    } else {
                        preblk[d][pi + 1]
                    };
                    let cargs: Vec<BlockArg> = if is_into && d + 1 < j {
                        jam_flat_args(func, d + 1, ocont_bc, &vmaps)
                    } else {
                        jam_flat_args(func, d, e.cont_bc, &vmaps)
                    };
                    let eargs = jam_exit_args(func, d, e, &vmaps);
                    let etgt = ex_tgt(e);
                    let mut pos = FuncCursor::new(func).at_bottom(nb);
                    if e.epos == 0 {
                        pos.ins().brif(cm, etgt, &eargs, cont_t, &cargs);
                    } else {
                        pos.ins().brif(cm, cont_t, &cargs, etgt, &eargs);
                    }
                }
                _ => unreachable!("jam: pre terminator"),
            }
        }
        // Empty pre chain: the fresh entry block just jumps on.
        if opre.is_empty() && d + 1 < j {
            FuncCursor::new(func)
                .at_bottom(preblk[d][0])
                .ins()
                .jump(preblk[d + 1][0], &[]);
        }
    }
    // Final copy enters the fused inner loop from its last pre block.
    {
        let nb = *preblk[j - 1].last().unwrap();
        let args = jam_fused_args(func, j, ientry_bc, ih, &vmaps, &poff);
        FuncCursor::new(func).at_bottom(nb).ins().jump(fih, &args);
    }

    // ---- fused inner emission ----
    for (ci, &b) in ichain.iter().enumerate() {
        let fb = fblk[&b];
        jam_emit_fused(func, b, fb, j, &dep, &mut vmaps);
        let t = func.layout.last_inst(b).unwrap();
        match func.dfg.insts[t] {
            InstructionData::Jump { .. } => {
                let bc = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[0];
                let nb = bc.block(&func.dfg.value_lists);
                let args = jam_fused_args(func, j, bc, nb, &vmaps, &poff);
                FuncCursor::new(func)
                    .at_bottom(fb)
                    .ins()
                    .jump(fblk[&nb], &args);
            }
            InstructionData::Brif { arg: c, .. } => {
                let c = func.dfg.resolve_aliases(c);
                if ci == ipos {
                    // The normal inner exit: invariant cond, cont fused,
                    // exit to the first tail.
                    let cm = *vmaps[0].get(&c).unwrap_or(&c);
                    let (cont_bc, post_bc, epos) = {
                        let dests: Vec<BlockCall> = func.dfg.insts[t]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                            .to_vec();
                        if dests[0].block(&func.dfg.value_lists) == post {
                            (dests[1], dests[0], 0)
                        } else {
                            (dests[0], dests[1], 1)
                        }
                    };
                    let cblk = fblk[&cont_bc.block(&func.dfg.value_lists)];
                    let cargs = jam_fused_args(
                        func,
                        j,
                        cont_bc,
                        cont_bc.block(&func.dfg.value_lists),
                        &vmaps,
                        &poff,
                    );
                    let pargs = jam_flat_args(func, 0, post_bc, &vmaps);
                    let mut pos = FuncCursor::new(func).at_bottom(fb);
                    if epos == 0 {
                        pos.ins().brif(cm, tailblk[0][0], &pargs, cblk, &cargs);
                    } else {
                        pos.ins().brif(cm, cblk, &cargs, tailblk[0][0], &pargs);
                    }
                } else {
                    let e = iexits
                        .iter()
                        .find(|e| ichain[e.pos] == b)
                        .expect("jam: inner brif without exit");
                    let cblk = fblk[&e.cont_bc.block(&func.dfg.value_lists)];
                    if dep.contains(&c) {
                        // Variant check: J sequential mini-brifs.
                        let mut cur = fb;
                        for d in 0..j {
                            let cm = *vmaps[d].get(&c).unwrap_or(&c);
                            let eargs = jam_exit_args(func, d, e, &vmaps);
                            let etgt = ex_tgt(e);
                            let is_last = d + 1 == j;
                            let (cargs, nxt) = if is_last {
                                (
                                    jam_fused_args(
                                        func,
                                        j,
                                        e.cont_bc,
                                        e.cont_bc.block(&func.dfg.value_lists),
                                        &vmaps,
                                        &poff,
                                    ),
                                    cblk,
                                )
                            } else {
                                (Vec::new(), {
                                    let mb = func.dfg.make_block();
                                    func.layout.insert_block(mb, oh);
                                    mb
                                })
                            };
                            let mut pos = FuncCursor::new(func).at_bottom(cur);
                            if e.epos == 0 {
                                pos.ins().brif(cm, etgt, &eargs, nxt, &cargs);
                            } else {
                                pos.ins().brif(cm, nxt, &cargs, etgt, &eargs);
                            }
                            cur = nxt;
                        }
                    } else {
                        let cm = *vmaps[0].get(&c).unwrap_or(&c);
                        let cargs = jam_fused_args(
                            func,
                            j,
                            e.cont_bc,
                            e.cont_bc.block(&func.dfg.value_lists),
                            &vmaps,
                            &poff,
                        );
                        let eargs = jam_exit_args(func, 0, e, &vmaps);
                        let etgt = ex_tgt(e);
                        let mut pos = FuncCursor::new(func).at_bottom(fb);
                        if e.epos == 0 {
                            pos.ins().brif(cm, etgt, &eargs, cblk, &cargs);
                        } else {
                            pos.ins().brif(cm, cblk, &cargs, etgt, &eargs);
                        }
                    }
                }
            }
            _ => unreachable!("jam: inner terminator"),
        }
    }
    // The inner latch may itself be the post-exit brif — handled above via
    // `ipos`; a jump latch already jumped to fih through the Jump arm.
    let _ = ilatch;

    // ---- tail emission ----
    for d in 0..j {
        for (pi, &b) in opost.iter().enumerate() {
            let nb = tailblk[d][pi];
            for (q, &p) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                vmaps[d].insert(func.dfg.resolve_aliases(p), func.dfg.block_params(nb)[q]);
            }
            jam_emit_flat(func, b, nb, d, &mut vmaps);
            let t = func.layout.last_inst(b).unwrap();
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    let db = destination.block(&func.dfg.value_lists);
                    if db == oh {
                        // Outer latch: intermediate copies fall into the
                        // next tail; the last loops back to ojh.
                        let (tgt, args): (Block, Vec<BlockArg>) = if d + 1 < j {
                            (
                                tailblk[d + 1][0],
                                jam_flat_args(func, d + 1, ipost_bc, &vmaps),
                            )
                        } else {
                            (ojh, jam_flat_args(func, d, destination, &vmaps))
                        };
                        FuncCursor::new(func).at_bottom(nb).ins().jump(tgt, &args);
                    } else {
                        let args = jam_flat_args(func, d, destination, &vmaps);
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .jump(tailblk[d][pi + 1], &args);
                    }
                }
                InstructionData::Brif { arg: c, .. } => {
                    let c = func.dfg.resolve_aliases(c);
                    let cm = *vmaps[d].get(&c).unwrap_or(&c);
                    let dests: Vec<BlockCall> = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .to_vec();
                    let (d0, d1) = (
                        dests[0].block(&func.dfg.value_lists),
                        dests[1].block(&func.dfg.value_lists),
                    );
                    if d0 == oh || d1 == oh {
                        // Outer latch brif.
                        let (oh_bc, out_bc, opos) = if d0 == oh {
                            (dests[0], dests[1], 0)
                        } else {
                            (dests[1], dests[0], 1)
                        };
                        let (otgt, oargs): (Block, Vec<BlockArg>) = if d + 1 < j {
                            (
                                tailblk[d + 1][0],
                                jam_flat_args(func, d + 1, ipost_bc, &vmaps),
                            )
                        } else {
                            (ojh, jam_flat_args(func, d, oh_bc, &vmaps))
                        };
                        let xargs = jam_flat_args(func, d, out_bc, &vmaps);
                        let xtgt = out_bc.block(&func.dfg.value_lists);
                        let mut pos = FuncCursor::new(func).at_bottom(nb);
                        if opos == 0 {
                            pos.ins().brif(cm, otgt, &oargs, xtgt, &xargs);
                        } else {
                            pos.ins().brif(cm, xtgt, &xargs, otgt, &oargs);
                        }
                    } else {
                        let e = oexits
                            .iter()
                            .find(|e| {
                                let pos = e.pos;
                                pos >= opre.len()
                                    && opost.get(pos - opre.len()).copied() == Some(b)
                                    && pos - opre.len() == pi
                            })
                            .expect("jam: post brif without exit");
                        let cargs = jam_flat_args(func, d, e.cont_bc, &vmaps);
                        let eargs = jam_exit_args(func, d, e, &vmaps);
                        let etgt = ex_tgt(e);
                        let ctgt = tailblk[d][pi + 1];
                        let mut pos = FuncCursor::new(func).at_bottom(nb);
                        if e.epos == 0 {
                            pos.ins().brif(cm, etgt, &eargs, ctgt, &cargs);
                        } else {
                            pos.ins().brif(cm, ctgt, &cargs, etgt, &eargs);
                        }
                    }
                }
                _ => unreachable!("jam: post terminator"),
            }
        }
    }

    // ---- ojh guard brif + entry redirect ----
    {
        let ok = jam_ok.unwrap();
        let cargs = jam_flat_args(func, 0, ocont_bc, &vmaps);
        let rargs: Vec<BlockArg> = ojhparams.iter().map(|&v| v.into()).collect();
        FuncCursor::new(func)
            .at_bottom(ojh)
            .ins()
            .brif(ok, preblk[0][0], &cargs, oh, &rargs);
    }
    let entries: Vec<(Block, Inst)> = cfg
        .pred_iter(oh)
        .filter(|p| !obody.contains(&p.block) && p.block != ojh)
        .map(|p| (p.block, p.inst))
        .collect();
    for (_pb, pi) in entries {
        let dfg = &mut func.dfg;
        let ndest = dfg.insts[pi]
            .branch_destination(&dfg.jump_tables, &dfg.exception_tables)
            .len();
        for slot in 0..ndest {
            let dfg = &mut func.dfg;
            let bc = &mut dfg.insts[pi]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[slot];
            if bc.block(&dfg.value_lists) == oh {
                let args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
                *bc = BlockCall::new(ojh, args.iter().copied(), &mut dfg.value_lists);
            }
        }
    }
    if debug() {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::punroll", "jam {name} block{}: jammed x{j}", oh.as_u32())
        };
    }
    Some(vec![ojh])
}

/// One inner-loop candidate of a chooser pair: a linear chain with cold
/// side exits, one normal exit continuing the outer chain, and a latch
/// (jump-back or brif-back) whose other dest is that same exit.
struct JamCand {
    ih: Block,
    ibody: FxHashSet<Block>,
    chain: Vec<Block>,
    iexits: Vec<JamExit>,
    /// Chain index of the block bearing the normal exit edge.
    ipos: usize,
    /// In-body edge of the exit-bearing brif, or the latch's backedge.
    #[allow(dead_code)]
    ipcont: BlockCall,
    /// The exit edge into the outer chain.
    post_bc: BlockCall,
    /// Which brif dest is the exit (for arg-order fidelity).
    #[allow(dead_code)]
    ipepos: usize,
    post: Block,
    ilatch: Block,
}

/// Follow `start` through non-inner outer-body blocks until an inner
/// header is reached — a "lane" such as a peeled trip-count test between
/// the chooser and its inner loop. Returns `(lane blocks, which inner,
/// entry edge into the header, side exits)`. Each lane block continues
/// linearly to the next lane block or the header; any other dest is
/// recorded as a side exit `(lane pos, edge, target)` and validated by
/// the caller (the fused inner's `post` for a zero-trip skip, or cold).
fn jam_lane(
    func: &Function,
    ihs: &[Block],
    ibodies: &[FxHashSet<Block>],
    obody: &FxHashSet<Block>,
    start: Block,
) -> Option<(Vec<Block>, usize, BlockCall, Vec<(usize, BlockCall, Block)>)> {
    if !obody.contains(&start) || ibodies.iter().any(|ib| ib.contains(&start)) {
        return None;
    }
    let mut blocks: Vec<Block> = Vec::new();
    let mut exits: Vec<(usize, BlockCall, Block)> = Vec::new();
    let mut cur = start;
    loop {
        let pos = blocks.len();
        let t = func.layout.last_inst(cur)?;
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                let nb = destination.block(&func.dfg.value_lists);
                if let Some(cand) = ihs.iter().position(|&h| h == nb) {
                    return Some((blocks, cand, destination, exits));
                }
                if !obody.contains(&nb) || ibodies.iter().any(|ib| ib.contains(&nb)) {
                    return None;
                }
                blocks.push(cur);
                cur = nb;
            }
            InstructionData::Brif { .. } => {
                let d: Vec<BlockCall> = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .to_vec();
                let mut entry: Option<(BlockCall, usize)> = None;
                let mut body: Option<BlockCall> = None;
                for bc in d {
                    let db = bc.block(&func.dfg.value_lists);
                    if let Some(cand) = ihs.iter().position(|&h| h == db) {
                        if entry.is_some() {
                            return None;
                        }
                        entry = Some((bc, cand));
                    } else if ibodies.iter().any(|ib| ib.contains(&db)) {
                        return None;
                    } else if obody.contains(&db) {
                        if body.is_some() {
                            return None;
                        }
                        body = Some(bc);
                    } else {
                        exits.push((pos, bc, db));
                    }
                }
                blocks.push(cur);
                match (entry, body) {
                    // Reached the inner header; an in-body second dest is a
                    // zero-trip skip to the inner's post block.
                    (Some((bc, cand)), ob) => {
                        if let Some(bc) = ob {
                            exits.push((pos, bc, bc.block(&func.dfg.value_lists)));
                        }
                        return Some((blocks, cand, bc, exits));
                    }
                    (None, Some(bc)) => cur = bc.block(&func.dfg.value_lists),
                    (None, None) => return None,
                }
            }
            _ => return None,
        }
        if blocks.len() > 4 {
            return None;
        }
    }
}

/// Twin-inner variant of [`run_jam`]: the outer body reaches two sibling
/// inner loops through one `brif` chooser (e.g. a hoisted-check fast path
/// vs. its checked fallback — bcheck's widened-guard shape). Each chooser
/// dest may feed its inner through a short lane (a peeled trip-count
/// test) that can also skip straight to the inner's post block or bail
/// out cold. A fused tile evaluates the chooser condition for all J
/// copies up front; when every copy selects the same inner loop the tile
/// runs that inner (and its lane) fused with J lanes, and any
/// disagreement drops the rest of the outer loop to the original
/// remainder — so the fused path needs only ONE of the twins. The
/// counting test may sit on the outer latch (rotated form) or on the
/// outer header itself (header-tested form); a fused latch falls back
/// through the jammed header's guard, which re-checks the next tile.
fn run_jam_chooser(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    olp: Loop,
    oh: Block,
    name: &str,
) -> Option<Vec<Block>> {
    macro_rules! bail {
        ($why:expr) => {{
            if debug() {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "jam2 {name} block{}: {}", oh.as_u32(), $why) };
            }
            return None;
        }};
    }
    let j = JAM;
    if !dt.is_reachable(oh) || func.layout.is_cold(oh) {
        bail!("header unreachable/cold");
    }
    let inners: Vec<Loop> = la
        .loops()
        .filter(|&c| la.loop_parent(c) == Some(olp))
        .collect();
    if inners.len() != 2 {
        bail!("not two inner loops");
    }
    for &ilp in &inners {
        if la.loops().any(|c| la.loop_parent(c) == Some(ilp)) {
            bail!("inner not innermost");
        }
    }
    let obody: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, olp))
        .collect();
    let ibodies: Vec<FxHashSet<Block>> = inners
        .iter()
        .map(|&ilp| {
            func.layout
                .blocks()
                .filter(|&b| la.is_in_loop(b, ilp))
                .collect()
        })
        .collect();
    let ihs: Vec<Block> = inners.iter().map(|&ilp| la.loop_header(ilp)).collect();

    // ---- inner chain walks (linear chain; jump- or brif-latch whose
    //      non-backedge dest is the single normal exit into obody) ----
    let mut cands: Vec<JamCand> = Vec::new();
    for (ci, &ih) in ihs.iter().enumerate() {
        let ib = &ibodies[ci];
        let other_ib = &ibodies[1 - ci];
        let mut chain = vec![ih];
        let mut iexits: Vec<JamExit> = Vec::new();
        let mut post: Option<(usize, BlockCall, BlockCall, usize)> = None;
        let ilatch;
        macro_rules! ifail {
            ($why:expr) => {{
                if debug() {
                    if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::punroll", "jam2 {name} block{}: inner{} {}", oh.as_u32(), ci, $why) };
                }
                return None;
            }};
        }
        loop {
            let cur = *chain.last().unwrap();
            if func.layout.is_cold(cur) {
                ifail!("cold block");
            }
            let t = func.layout.last_inst(cur)?;
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    let nb = destination.block(&func.dfg.value_lists);
                    if nb == ih {
                        ilatch = cur;
                        break;
                    }
                    if !ib.contains(&nb) || chain.contains(&nb) {
                        ifail!("nonlinear");
                    }
                    chain.push(nb);
                }
                InstructionData::Brif { .. } => {
                    let d: Vec<BlockCall> = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .to_vec();
                    let d0 = d[0].block(&func.dfg.value_lists);
                    let d1 = d[1].block(&func.dfg.value_lists);
                    if d0 == ih || d1 == ih {
                        // Latch: the other dest must be the normal exit.
                        let (cont_bc, exit_bc, epos) = if d0 == ih {
                            (d[0], d[1], 1)
                        } else {
                            (d[1], d[0], 0)
                        };
                        let eb = exit_bc.block(&func.dfg.value_lists);
                        if post.is_some() || !obody.contains(&eb) || other_ib.contains(&eb) {
                            ifail!("bad latch exit");
                        }
                        post = Some((chain.len() - 1, cont_bc, exit_bc, epos));
                        ilatch = cur;
                        break;
                    }
                    let (cont_bc, exit_bc, epos) = if ib.contains(&d0) && !ib.contains(&d1) {
                        (d[0], d[1], 1)
                    } else if ib.contains(&d1) && !ib.contains(&d0) {
                        (d[1], d[0], 0)
                    } else {
                        ifail!("nonlinear");
                    };
                    let cb = cont_bc.block(&func.dfg.value_lists);
                    let eb = exit_bc.block(&func.dfg.value_lists);
                    if chain.contains(&cb) {
                        ifail!("nonlinear");
                    }
                    if obody.contains(&eb) && !other_ib.contains(&eb) {
                        if post.is_some() {
                            ifail!("multiple exits");
                        }
                        post = Some((chain.len() - 1, cont_bc, exit_bc, epos));
                    } else {
                        if !func.layout.is_cold(eb) {
                            ifail!("warm side exit");
                        }
                        iexits.push(JamExit {
                            pos: chain.len() - 1,
                            cont_bc,
                            exit_bc,
                            tgt: eb,
                            epos,
                            corder: Vec::new(),
                            lvals: Vec::new(),
                            clone_root: None,
                        });
                    }
                    chain.push(cb);
                }
                _ => ifail!("unhandled terminator"),
            }
            if chain.len() > MAX_CHAIN {
                ifail!("chain too long");
            }
        }
        let Some((ipos, ipcont, post_bc, ipepos)) = post else {
            ifail!("no exit");
        };
        let postb = post_bc.block(&func.dfg.value_lists);
        if ib.len() != chain.len() {
            ifail!("extra inner blocks");
        }
        let mut n_inner = 0usize;
        for &b in &chain {
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for &i in &insts[..insts.len() - 1] {
                n_inner += 1;
                let op = func.dfg.insts[i].opcode();
                if op.is_terminator()
                    || op.is_branch()
                    || op.is_call()
                    || op.can_store()
                    || op.other_side_effects()
                {
                    ifail!("unclonable inst");
                }
                if func
                    .dfg
                    .inst_args(i)
                    .iter()
                    .chain(func.dfg.inst_results(i).iter())
                    .any(|&v| func.dfg.value_type(v).is_vector())
                {
                    ifail!("vector inst");
                }
            }
        }
        if n_inner > MAX_JAM_BODY {
            ifail!("body too big");
        }
        cands.push(JamCand {
            ih,
            ibody: ib.clone(),
            chain,
            iexits,
            ipos,
            ipcont,
            post_bc,
            ipepos,
            post: postb,
            ilatch,
        });
    }

    // ---- outer chain walk: oh -> pre* -> CHOOSER -> lane* -> inner ->
    //      post* -> latch. The chooser is a brif whose dests lead to the
    //      two inner loops (through lanes); the fused inner is whichever
    //      cand validates (prefer the dest[0] lane — "check passed" —
    //      ties to fewer exits). ----
    let mut opre: Vec<Block> = Vec::new();
    let mut opost: Vec<Block> = Vec::new();
    let mut oexits: Vec<JamExit> = Vec::new();
    // Cold exits off the fused lane, and zero-trip lane skips to `post`.
    let mut lexits: Vec<JamExit> = Vec::new();
    let mut lane_post: Vec<(usize, BlockCall)> = Vec::new();
    // (chooser opre index, cond value, fused lane is dest[0])
    let mut chooser: Option<(usize, Value, bool)> = None;
    let mut ientry_bc: Option<BlockCall> = None;
    let mut fused: usize = usize::MAX;
    let mut into_bc: Option<BlockCall> = None; // edge entering the chooser
    let mut lane_bc: Option<BlockCall> = None; // chooser edge into flane[0]/ih
    let mut flane: Vec<Block> = Vec::new();
    let mut pre_entry_bc: Option<BlockCall> = None; // edge into opre[0]
    let olatch: Option<Block>;
    let mut oexit_bc: Option<BlockCall> = None;
    let mut seen_inner = false;
    {
        let mut cur = oh;
        let mut pending: Option<BlockCall> = None;
        loop {
            let t = func.layout.last_inst(cur)?;
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    let nb = destination.block(&func.dfg.value_lists);
                    if nb == oh {
                        if !seen_inner {
                            bail!("outer latch before inner");
                        }
                        if cur != oh {
                            opost.push(cur);
                        }
                        olatch = Some(cur);
                        break;
                    }
                    if ibodies[0].contains(&nb) || ibodies[1].contains(&nb) {
                        bail!("mid-inner entry");
                    }
                    if !obody.contains(&nb) {
                        bail!("jump out of outer body");
                    }
                    if cur != oh {
                        if seen_inner {
                            opost.push(cur);
                        } else {
                            if opre.is_empty() {
                                pre_entry_bc = pending;
                            }
                            opre.push(cur);
                        }
                    }
                    pending = Some(destination);
                    cur = nb;
                }
                InstructionData::Brif { arg: c, .. } => {
                    let d: Vec<BlockCall> = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .to_vec();
                    let d0 = d[0].block(&func.dfg.value_lists);
                    let d1 = d[1].block(&func.dfg.value_lists);
                    if d0 == oh || d1 == oh {
                        if !seen_inner {
                            bail!("outer latch before inner");
                        }
                        if cur != oh {
                            opost.push(cur);
                        }
                        olatch = Some(cur);
                        oexit_bc = Some(if d0 == oh { d[1] } else { d[0] });
                        break;
                    }
                    // Chooser: each dest is an inner header directly or a
                    // lane reaching one; the lanes must differ.
                    let lane_of = |db: Block, bc: BlockCall| {
                        if let Some(ci) = ihs.iter().position(|&h| h == db) {
                            Some((Vec::new(), ci, bc, Vec::new()))
                        } else {
                            jam_lane(func, &ihs, &ibodies, &obody, db)
                        }
                    };
                    let l0 = lane_of(d0, d[0]);
                    let l1 = lane_of(d1, d[1]);
                    if let (Some(la), Some(lb)) = (&l0, &l1)
                        && la.1 != lb.1
                        && !seen_inner
                        && cur != oh
                    {
                        // Fuse the lane with fewer cold exits (the
                        // widened-check fast path). `fused_on_d0`
                        // records whether the fused lane is the
                        // cond-true dest.
                        let fc = if cands[la.1].iexits.len() <= cands[lb.1].iexits.len() {
                            la.1
                        } else {
                            lb.1
                        };
                        let (lf, fbc, fd0) = if fc == la.1 {
                            (la, d[0], true)
                        } else {
                            (lb, d[1], false)
                        };
                        // Lane side exits: a skip must reach the fused
                        // inner's post; anything else must be cold.
                        for &(lp, ebc, etgt) in &lf.3 {
                            if etgt == cands[fc].post {
                                lane_post.push((lp, ebc));
                                continue;
                            }
                            if !func.layout.is_cold(etgt) {
                                bail!("warm lane exit");
                            }
                            let lt2 = func.layout.last_inst(lf.0[lp]).unwrap();
                            let ld: Vec<BlockCall> = func.dfg.insts[lt2]
                                .branch_destination(
                                    &func.dfg.jump_tables,
                                    &func.dfg.exception_tables,
                                )
                                .to_vec();
                            let (cbc, epos) = if ld[0].block(&func.dfg.value_lists) == etgt {
                                (ld[1], 0)
                            } else {
                                (ld[0], 1)
                            };
                            lexits.push(JamExit {
                                pos: lp,
                                cont_bc: cbc,
                                exit_bc: ebc,
                                tgt: etgt,
                                epos,
                                corder: Vec::new(),
                                lvals: Vec::new(),
                                clone_root: None,
                            });
                        }
                        if opre.is_empty() {
                            pre_entry_bc = pending;
                        }
                        chooser = Some((opre.len(), func.dfg.resolve_aliases(c), fd0));
                        fused = fc;
                        ientry_bc = Some(lf.2);
                        lane_bc = Some(fbc);
                        flane = lf.0.clone();
                        into_bc = pending;
                        opre.push(cur);
                        seen_inner = true;
                        cur = cands[fused].post;
                        continue;
                    }
                    if l0.is_some() || l1.is_some() {
                        bail!("partial inner entry");
                    }
                    if cur == oh {
                        // Header-tested form: oh's brif is the counting
                        // test — in-body dest continues, the other is the
                        // loop exit (handled by the original remainder).
                        let cont_bc = if obody.contains(&d0)
                            && !obody.contains(&d1)
                            && !ibodies[0].contains(&d0)
                            && !ibodies[1].contains(&d0)
                        {
                            d[0]
                        } else if obody.contains(&d1)
                            && !obody.contains(&d0)
                            && !ibodies[0].contains(&d1)
                            && !ibodies[1].contains(&d1)
                        {
                            d[1]
                        } else {
                            bail!("header test shape");
                        };
                        pending = Some(cont_bc);
                        cur = cont_bc.block(&func.dfg.value_lists);
                        continue;
                    }
                    // Ordinary mid-chain exit: one dest in-body, one out.
                    let (cont_bc, exit_bc, epos) = if obody.contains(&d0)
                        && !obody.contains(&d1)
                        && !ibodies[0].contains(&d0)
                        && !ibodies[1].contains(&d0)
                    {
                        (d[0], d[1], 1)
                    } else if obody.contains(&d1)
                        && !obody.contains(&d0)
                        && !ibodies[0].contains(&d1)
                        && !ibodies[1].contains(&d1)
                    {
                        (d[1], d[0], 0)
                    } else {
                        bail!("nonlinear outer chain");
                    };
                    let eb = exit_bc.block(&func.dfg.value_lists);
                    if !func.layout.is_cold(eb) {
                        bail!("warm outer side exit");
                    }
                    if cur != oh {
                        if seen_inner {
                            opost.push(cur);
                        } else {
                            if opre.is_empty() {
                                pre_entry_bc = pending;
                            }
                            opre.push(cur);
                        }
                    }
                    oexits.push(JamExit {
                        pos: opre.len() + opost.len() - 1,
                        cont_bc,
                        exit_bc,
                        tgt: eb,
                        epos,
                        corder: Vec::new(),
                        lvals: Vec::new(),
                        clone_root: None,
                    });
                    pending = Some(cont_bc);
                    cur = cont_bc.block(&func.dfg.value_lists);
                }
                _ => bail!("unhandled outer terminator"),
            }
            if opre.len() + opost.len() > MAX_CHAIN + 2 {
                bail!("outer chain too long");
            }
        }
    }
    let Some(olatch) = olatch else {
        bail!("no outer latch");
    };
    let Some((chpos, _chcond, fused_on_d0)) = chooser else {
        bail!("no chooser found");
    };
    let ientry_bc = ientry_bc.unwrap();
    let ih = cands[fused].ih;
    let ibody = cands[fused].ibody.clone();
    let ichain = cands[fused].chain.clone();
    let ipos = cands[fused].ipos;
    let ipost_bc = cands[fused].post_bc;
    let post = cands[fused].post;
    let ilatch = cands[fused].ilatch;
    let other_ib = cands[1 - fused].ibody.clone();
    // A brif latch's exit edge may not re-enter the loop.
    if let Some(oeb) = oexit_bc {
        if obody.contains(&oeb.block(&func.dfg.value_lists)) {
            bail!("outer latch exits inside");
        }
    }
    // Structural accounting: covered blocks + the other inner's region
    // must partition obody; leftovers only fed by {chooser, leftovers}.
    {
        let mut covered: FxHashSet<Block> = FxHashSet::default();
        covered.insert(oh);
        covered.extend(opre.iter().copied());
        covered.extend(flane.iter().copied());
        covered.extend(ichain.iter().copied());
        covered.extend(opost.iter().copied());
        let chb = opre[chpos];
        let exit_tgts: FxHashSet<Block> = oexits
            .iter()
            .chain(lexits.iter())
            .chain(cands[fused].iexits.iter())
            .map(|e| e.tgt)
            .collect();
        for &b in &obody {
            if covered.contains(&b) {
                continue;
            }
            if other_ib.contains(&b) {
                continue;
            }
            // Exit edges legitimately feed their targets from covered
            // blocks (the fused path clones the exit cone).
            if exit_tgts.contains(&b) {
                continue;
            }
            // Slow tail region: preds must be leftovers/other-inner.
            for p in cfg.pred_iter(b) {
                if covered.contains(&p.block) && p.block != chb {
                    bail!(format!(
                        "leftover block{} fed by covered block{}",
                        b.as_u32(),
                        p.block.as_u32()
                    ));
                }
            }
        }
    }
    // Pred discipline: fused ih entered only from its lane's tail (or the
    // chooser directly) + its own body; post only from the fused body or
    // a lane skip; chain blocks single-pred.
    let ientry_src = flane.last().copied().unwrap_or(opre[chpos]);
    for p in cfg.pred_iter(ih) {
        if !ibody.contains(&p.block) && p.block != ientry_src {
            bail!("inner has extra entries");
        }
    }
    for p in cfg.pred_iter(post) {
        if !ibody.contains(&p.block) && !flane.contains(&p.block) {
            bail!("post has extra preds");
        }
    }
    for &b in opre.iter() {
        if cfg.pred_iter(b).count() != 1 {
            bail!("outer chain block has extra preds");
        }
    }
    for &b in opost.iter().skip(1) {
        if cfg.pred_iter(b).count() != 1 {
            bail!("outer chain block has extra preds");
        }
    }

    // ---- counted test: `affine(iv,+s) cc bound` — found on the outer
    //      latch's brif (rotated form) or, for a jump latch, on the outer
    //      header's own brif (header-tested form). ----
    let ohparams = func.dfg.block_params(oh).to_vec();
    let lt = func.layout.last_inst(olatch).unwrap();
    let lc = match func.dfg.insts[lt] {
        InstructionData::Brif { arg: c, .. } => c,
        _ => {
            let ht = func.layout.last_inst(oh).unwrap();
            match func.dfg.insts[ht] {
                InstructionData::Brif { arg: c, .. } => c,
                _ => bail!("no outer counting test"),
            }
        }
    };
    let Some(lci) = func.dfg.resolved_value_def(lc).inst() else {
        bail!("latch cond not an icmp");
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: lcc,
        args: [lx, ly],
    } = func.dfg.insts[lci]
    else {
        bail!("latch cond not an icmp");
    };
    // lcc as written continues the loop when the oh-dest is dest[0]; we
    // only need `affine iv cc bound` in either arg order.
    let mut ocnt: Option<(usize, i64, Value, bool, bool)> = None;
    for (a, b, cc) in [(lx, ly, lcc), (ly, lx, lcc.swap_args())] {
        let (le, signed) = match cc {
            IntCC::UnsignedLessThan => (false, false),
            IntCC::UnsignedLessThanOrEqual => (true, false),
            IntCC::SignedLessThan => (false, true),
            IntCC::SignedLessThanOrEqual => (true, true),
            _ => continue,
        };
        let Some((pidx, _d)) = affine_param(func, oh, a) else {
            continue;
        };
        let pty = func.dfg.value_type(ohparams[pidx]);
        if !pty.is_int() || pty.bits() < 16 || pty.bits() > 64 {
            continue;
        }
        let b = func.dfg.resolve_aliases(b);
        let mut ok = false;
        if let Some(bi) = func.dfg.value_def(b).inst() {
            if let Some(bb) = func.layout.inst_block(bi)
                && !obody.contains(&bb)
            {
                ok = true;
            }
        } else if param_idx(func, oh, b).is_some() {
            ok = true;
        } else if let cranelift_codegen::ir::ValueDef::Param(pblk, _) = func.dfg.value_def(b) {
            // Loop-invariant bound defined outside the loop body.
            ok = !obody.contains(&pblk);
        }
        if !ok {
            continue;
        }
        ocnt = Some((pidx, 0, b, le, signed));
        break;
    }
    let Some((opidx, _, obound, ole, osigned)) = ocnt else {
        bail!("no outer counting test");
    };
    let ivp = ohparams[opidx];
    // Step: the latch's binding for the iv param must be `iv + s`, s > 0.
    let latch_bc = {
        func.dfg.insts[lt]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .copied()
            .find(|bc| bc.block(&func.dfg.value_lists) == oh)
            .unwrap()
    };
    let latched: Vec<Value> = latch_bc
        .args(&func.dfg.value_lists)
        .filter_map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect();
    if latched.len() != ohparams.len() {
        bail!("outer latch arity");
    }
    let iv_next = func.dfg.resolve_aliases(latched[opidx]);
    let Some((spidx, step)) = affine_param(func, oh, iv_next) else {
        bail!("outer step not affine");
    };
    if spidx != opidx || step <= 0 {
        bail!("outer step not affine");
    }
    // Bound passed as an oh param must come back unchanged on the latch.
    if func.dfg.value_def(obound).inst().is_none()
        && let Some(q) = param_idx(func, oh, obound)
        && latched[q] != obound
    {
        bail!("bound mutates on backedge");
    }
    // All edge args must be plain values.
    for bc in [ientry_bc, ipost_bc, latch_bc]
        .into_iter()
        .chain(
            cands[fused]
                .iexits
                .iter()
                .flat_map(|e| [e.cont_bc, e.exit_bc]),
        )
        .chain(oexits.iter().flat_map(|e| [e.cont_bc, e.exit_bc]))
        .chain(lexits.iter().flat_map(|e| [e.cont_bc, e.exit_bc]))
        .chain(lane_post.iter().map(|&(_, bc)| bc))
        .chain(oexit_bc)
        .chain(into_bc)
        .chain(lane_bc)
        .chain(pre_entry_bc)
    {
        if !bc
            .args(&func.dfg.value_lists)
            .all(|a| matches!(a, BlockArg::Value(_)))
        {
            bail!("non-value edge arg");
        }
    }

    // ---- dep set (transitively dependent on the outer IV) ----
    let mut dep: FxHashSet<Value> = FxHashSet::default();
    dep.insert(ivp);
    loop {
        let mut changed = false;
        for &b in &obody {
            for i in func.layout.block_insts(b) {
                if func
                    .dfg
                    .inst_values(i)
                    .any(|v| dep.contains(&func.dfg.resolve_aliases(v)))
                {
                    for &r in func.dfg.inst_results(i) {
                        changed |= dep.insert(func.dfg.resolve_aliases(r));
                    }
                }
            }
            for p in cfg.pred_iter(b) {
                for bc in func.dfg.insts[p.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != b {
                        continue;
                    }
                    for (q, a) in bc.args(&func.dfg.value_lists).enumerate() {
                        if let BlockArg::Value(a) = a
                            && dep.contains(&func.dfg.resolve_aliases(a))
                            && let Some(&pp) = func.dfg.block_params(b).get(q)
                        {
                            changed |= dep.insert(func.dfg.resolve_aliases(pp));
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    if dep.contains(&obound) {
        bail!("bound varies");
    }
    for (q, &p) in ohparams.iter().enumerate() {
        if q != opidx && dep.contains(&p) {
            bail!("non-iv header param varies");
        }
    }
    // The inner's exit-to-post condition must be invariant.
    {
        let exblk = ichain[ipos];
        let ti = func.layout.last_inst(exblk).unwrap();
        if let InstructionData::Brif { arg: c, .. } = func.dfg.insts[ti]
            && dep.contains(&func.dfg.resolve_aliases(c))
        {
            bail!("inner exit cond varies");
        }
        let _ = exblk;
    }
    // Lane brif conds must also be IV-invariant — a varying cond can't be
    // split per-copy inside the fused lane.
    for &b in &flane {
        let t = func.layout.last_inst(b).unwrap();
        if let InstructionData::Brif { arg: c, .. } = func.dfg.insts[t]
            && dep.contains(&func.dfg.resolve_aliases(c))
        {
            bail!("dep lane cond");
        }
    }
    // ---- side-exit cone clones (same analysis as run_jam) ----
    // `covered` = blocks cloned onto the fused path; values defined only
    // in leftover (other-inner/slow-tail) blocks keep their originals and
    // may be used anywhere the originals were.
    let covered: FxHashSet<Block> = {
        let mut s: FxHashSet<Block> = FxHashSet::default();
        s.insert(oh);
        s.extend(opre.iter().copied());
        s.extend(flane.iter().copied());
        s.extend(ichain.iter().copied());
        s.extend(opost.iter().copied());
        s
    };
    let lvals_all: FxHashSet<Value> = {
        let mut s = FxHashSet::default();
        for &b in covered.iter() {
            for &p in func.dfg.block_params(b) {
                s.insert(func.dfg.resolve_aliases(p));
            }
            for i in func.layout.block_insts(b) {
                for &r in func.dfg.inst_results(i) {
                    s.insert(func.dfg.resolve_aliases(r));
                }
            }
        }
        s
    };
    // Values defined anywhere in the outer body but not covered: a cone
    // referencing them can never be satisfied from a fused exit edge.
    let leftover_vals: FxHashSet<Value> = {
        let mut s = FxHashSet::default();
        for &b in obody.iter() {
            if covered.contains(&b) {
                continue;
            }
            for &p in func.dfg.block_params(b) {
                s.insert(func.dfg.resolve_aliases(p));
            }
            for i in func.layout.block_insts(b) {
                for &r in func.dfg.inst_results(i) {
                    s.insert(func.dfg.resolve_aliases(r));
                }
            }
        }
        s
    };
    let mut all_exits: Vec<&mut JamExit> = Vec::new();
    for e in cands[fused]
        .iexits
        .iter_mut()
        .chain(oexits.iter_mut())
        .chain(lexits.iter_mut())
    {
        all_exits.push(e);
    }

    for e in &mut all_exits {
        let scone: Vec<Block> = func
            .layout
            .blocks()
            .filter(|&b| !obody.contains(&b) && dt.is_reachable(b) && dt.block_dominates(e.tgt, b))
            .collect();
        let mut lset: FxHashSet<Value> = FxHashSet::default();
        let mut bad = false;
        let mut sinsts = 0usize;
        for &cb in &scone {
            for i in func.layout.block_insts(cb) {
                sinsts += 1;
                for v in func.dfg.inst_values(i) {
                    let v = func.dfg.resolve_aliases(v);
                    if lvals_all.contains(&v) && lset.insert(v) {
                        e.lvals.push(v);
                    }
                    if leftover_vals.contains(&v) {
                        bail!("exit cone uses leftover value");
                    }
                }
                let op = func.dfg.insts[i].opcode();
                if matches!(
                    op,
                    Opcode::TryCall | Opcode::TryCallIndirect | Opcode::BrTable
                ) {
                    bad = true;
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = func.dfg.resolve_aliases(v);
                            if lvals_all.contains(&v) && lset.insert(v) {
                                e.lvals.push(v);
                            }
                            if leftover_vals.contains(&v) {
                                bail!("exit cone uses leftover value");
                            }
                        }
                    }
                    if obody.contains(&bc.block(&func.dfg.value_lists)) {
                        bail!("exit cone re-enters loop");
                    }
                }
            }
        }
        if !e.lvals.is_empty() && (bad || scone.len() > 8 || sinsts > 48) {
            bail!("side-exit cone too big");
        }
        e.corder = scone;
    }
    // Outside uses of body values must stay inside side-exit cones.
    {
        let mut coneblks: FxHashSet<Block> = FxHashSet::default();
        for e in cands[fused]
            .iexits
            .iter()
            .chain(oexits.iter())
            .chain(lexits.iter())
        {
            coneblks.extend(e.corder.iter().copied());
        }
        for b in func.layout.blocks() {
            if obody.contains(&b) || coneblks.contains(&b) || !dt.is_reachable(b) {
                continue;
            }
            for i in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(i) {
                    let v = func.dfg.resolve_aliases(v);
                    if lvals_all.contains(&v) {
                        bail!(format!(
                            "body value v{} used outside in block{}",
                            v.as_u32(),
                            b.as_u32()
                        ));
                    }
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = func.dfg.resolve_aliases(v);
                            if lvals_all.contains(&v) {
                                bail!(format!(
                                    "body value v{} on edge in block{}",
                                    v.as_u32(),
                                    b.as_u32()
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    // Post-chain stores may not feed a later tile element's inner loads.
    {
        let root_of = |func: &Function, mut v: Value| -> Option<Value> {
            for _ in 0..32 {
                v = func.dfg.resolve_aliases(v);
                let Some(i) = func.dfg.value_def(v).inst() else {
                    return Some(v);
                };
                match func.dfg.insts[i] {
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args,
                    } => {
                        let (a, b) = (args[0], args[1]);
                        if iconst(func, a).is_some() {
                            v = b;
                        } else {
                            v = a;
                        }
                    }
                    _ => return Some(v),
                }
            }
            None
        };
        let mut lbases: FxHashSet<Value> = FxHashSet::default();
        for &b in ichain.iter() {
            for i in func.layout.block_insts(b) {
                if func.dfg.insts[i].opcode().can_load()
                    && let Some(&addr) = func.dfg.inst_args(i).first()
                    && let Some(r) = root_of(func, addr)
                {
                    lbases.insert(func.dfg.resolve_aliases(r));
                }
            }
        }
        for &b in &opost {
            for i in func.layout.block_insts(b) {
                let op = func.dfg.insts[i].opcode();
                if op.can_store() {
                    let args = func.dfg.inst_args(i);
                    match args.last().and_then(|&a| root_of(func, a)) {
                        Some(r) if !lbases.contains(&func.dfg.resolve_aliases(r)) => {}
                        _ => bail!("post-store may feed inner loads"),
                    }
                } else if op.is_call() || op.other_side_effects() {
                    bail!("unclonable post inst");
                }
            }
        }
    }
    // Pre/chooser insts must be pure or loads.
    for &b in &opre {
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op.is_call() || op.can_store() || op.other_side_effects() {
                bail!("unclonable pre inst");
            }
        }
    }

    // ---- emission ----
    let mut vmaps: Vec<FxHashMap<Value, Value>> = (0..j).map(|_| FxHashMap::default()).collect();

    // Side-exit cone clones.
    {
        let mut all: Vec<&mut JamExit> = Vec::new();
        for e in cands[fused]
            .iexits
            .iter_mut()
            .chain(oexits.iter_mut())
            .chain(lexits.iter_mut())
        {
            all.push(e);
        }
        for e in &mut all {
            if e.lvals.is_empty() {
                continue;
            }
            let cset: FxHashSet<Block> = e.corder.iter().copied().collect();
            e.corder = cone_rpo(func, e.tgt, &cset);
            let cold = func.layout.is_cold(e.tgt);
            let mut scmap: FxHashMap<Block, Block> = FxHashMap::default();
            for (bi, &b) in e.corder.clone().iter().enumerate() {
                let nb = func.dfg.make_block();
                for &p in func.dfg.block_params(b).to_vec().iter() {
                    let ty = func.dfg.value_type(p);
                    func.dfg.append_block_param(nb, ty);
                }
                if bi == 0 {
                    for &lv in &e.lvals {
                        let ty = func.dfg.value_type(lv);
                        func.dfg.append_block_param(nb, ty);
                    }
                }
                func.layout.insert_block(nb, oh);
                if cold && func.layout.is_cold(b) {
                    func.layout.set_cold(nb);
                }
                scmap.insert(b, nb);
            }
            let root = scmap[&e.tgt];
            e.clone_root = Some(root);
            let orig_arity = func.dfg.block_params(e.tgt).len();
            let mut xmap: FxHashMap<Value, Value> = FxHashMap::default();
            for (i, &lv) in e.lvals.iter().enumerate() {
                xmap.insert(lv, func.dfg.block_params(root)[orig_arity + i]);
            }
            emit_cone_clone(func, &e.corder, &scmap, &mut xmap);
        }
    }

    // ojh: jammed outer header (rotated form: the counted test lives on
    // the latch, so oh's insts are cloned wholesale — including j_next —
    // and the guard is `j + (J-1)*step cc bound`).
    let ojh = func.dfg.make_block();
    for &p in &ohparams {
        let ty = func.dfg.value_type(p);
        func.dfg.append_block_param(ojh, ty);
    }
    func.layout.insert_block(ojh, oh);
    let ojhparams = func.dfg.block_params(ojh).to_vec();
    for d in 0..j {
        for (q, &p) in ohparams.iter().enumerate() {
            vmaps[d].insert(func.dfg.resolve_aliases(p), ojhparams[q]);
        }
    }
    let ok_guard;
    {
        let insts: Vec<Inst> = func.layout.block_insts(oh).collect();
        let mut omap: FxHashMap<Value, Value> = FxHashMap::default();
        for (q, &p) in ohparams.iter().enumerate() {
            omap.insert(func.dfg.resolve_aliases(p), ojhparams[q]);
        }
        let nbmap: FxHashMap<Block, Block> = FxHashMap::default();
        for &ii in &insts[..insts.len() - 1] {
            let src = func.dfg.insts[ii];
            let data = {
                let mut m = Vm {
                    func,
                    vmap: &omap,
                    bmap: &nbmap,
                };
                src.map(&mut m)
            };
            let ni = func.dfg.make_inst(data);
            let ctv = func.dfg.ctrl_typevar(ii);
            func.set_srcloc(ni, func.srcloc(ii));
            func.dfg.make_inst_results(ni, ctv);
            func.layout.append_inst(ni, ojh);
            for (&o, &nv) in func
                .dfg
                .inst_results(ii)
                .iter()
                .zip(func.dfg.inst_results(ni).iter())
            {
                omap.insert(func.dfg.resolve_aliases(o), nv);
            }
        }
        // j_d = iv + d*step: materialize in ojh so dep insts defined
        // there (e.g. iv_next feeding the latch args) see copy d's iv.
        {
            let ity0 = func.dfg.value_type(ivp);
            let ivr = func.dfg.resolve_aliases(ivp);
            let mut pos0 = FuncCursor::new(func).at_bottom(ojh);
            for d in 1..j {
                let dc = pos0.ins().iconst(ity0, (d as i64).wrapping_mul(step));
                let jd = pos0.ins().iadd(ojhparams[opidx], dc);
                vmaps[d].insert(ivr, jd);
            }
        }
        // Dep insts defined in oh get per-d images (invariant ones were
        // already emitted once via `omap` and seed every copy below).
        for d in 1..j {
            for &ii in &insts[..insts.len() - 1] {
                let variant = func
                    .dfg
                    .inst_values(ii)
                    .any(|v| dep.contains(&func.dfg.resolve_aliases(v)));
                if !variant {
                    continue;
                }
                let src = func.dfg.insts[ii];
                let data = {
                    let mut m = Vm {
                        func,
                        vmap: &vmaps[d],
                        bmap: &nbmap,
                    };
                    src.map(&mut m)
                };
                let ni = func.dfg.make_inst(data);
                let ctv = func.dfg.ctrl_typevar(ii);
                func.set_srcloc(ni, func.srcloc(ii));
                func.dfg.make_inst_results(ni, ctv);
                func.layout.append_inst(ni, ojh);
                for (&o, &nv) in func
                    .dfg
                    .inst_results(ii)
                    .iter()
                    .zip(func.dfg.inst_results(ni).iter())
                {
                    vmaps[d].insert(func.dfg.resolve_aliases(o), nv);
                }
            }
        }
        for (&o, &n) in omap.iter() {
            for d in 0..j {
                vmaps[d].entry(o).or_insert(n);
            }
        }
        // Guard: iter j..j+J-1 all valid ⇔ (j + (J-1)*step) cc bound with
        // the latch's comparison, plus the plain `j cc bound` so a
        // degenerate entry still takes the original remainder.
        let ity = func.dfg.value_type(ivp);
        let wty = if ity.bits() <= 32 { types::I64 } else { ity };
        let boundv = *omap.get(&obound).unwrap_or(&obound);
        let cc = match (osigned, ole) {
            (true, true) => IntCC::SignedLessThanOrEqual,
            (true, false) => IntCC::SignedLessThan,
            (false, true) => IntCC::UnsignedLessThanOrEqual,
            (false, false) => IntCC::UnsignedLessThan,
        };
        let mut pos = FuncCursor::new(func).at_bottom(ojh);
        let a0 = ojhparams[opidx];
        let ok1 = pos.ins().icmp(cc, a0, boundv);
        // The direct `a0 + (J-1)*step cc bound` form can wrap when step
        // is huge; compare the widened remainder like `run_jam`'s guard.
        let (a0w, bw) = if wty != ity && osigned {
            (pos.ins().sextend(wty, a0), pos.ins().sextend(wty, boundv))
        } else if wty != ity {
            (pos.ins().uextend(wty, a0), pos.ins().uextend(wty, boundv))
        } else {
            (a0, boundv)
        };
        let rem = pos.ins().isub(bw, a0w);
        let lim = pos.ins().iconst(wty, ((j as i64) - 1).wrapping_mul(step));
        let ok2 = pos.ins().icmp(
            if ole {
                IntCC::UnsignedGreaterThanOrEqual
            } else {
                IntCC::UnsignedGreaterThan
            },
            rem,
            lim,
        );
        ok_guard = pos.ins().band(ok1, ok2);
    }

    // Pre-chooser blocks: flat clones, one copy of opre[..chpos] per
    // tile element.
    let mut preblk: Vec<Vec<Block>> = Vec::new();
    for _ in 0..j {
        let mut row = Vec::new();
        for &b in &opre[..chpos] {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            func.layout.insert_block(nb, oh);
            row.push(nb);
        }
        preblk.push(row);
    }
    // Fused chooser block: chooser's params dep-split; its insts cloned
    // per-copy where dep; cond evaluated per copy and ANDed.
    let fch = func.dfg.make_block();
    let mut poff: FxHashMap<Block, Vec<(usize, bool)>> = FxHashMap::default();
    {
        let chb = opre[chpos];
        let mut offs = Vec::new();
        for &p in func.dfg.block_params(chb).to_vec().iter() {
            let ty = func.dfg.value_type(p);
            let isdep = dep.contains(&func.dfg.resolve_aliases(p));
            offs.push((func.dfg.block_params(fch).len(), isdep));
            for _ in 0..if isdep { j } else { 1 } {
                func.dfg.append_block_param(fch, ty);
            }
        }
        poff.insert(chb, offs);
        func.layout.insert_block(fch, oh);
    }
    // Fused lane blocks (between chooser and inner header).
    let mut flblk: FxHashMap<Block, Block> = FxHashMap::default();
    for &b in flane.iter() {
        let fb = func.dfg.make_block();
        let mut offs = Vec::new();
        for &p in func.dfg.block_params(b).to_vec().iter() {
            let ty = func.dfg.value_type(p);
            let isdep = dep.contains(&func.dfg.resolve_aliases(p));
            offs.push((func.dfg.block_params(fb).len(), isdep));
            for _ in 0..if isdep { j } else { 1 } {
                func.dfg.append_block_param(fb, ty);
            }
        }
        poff.insert(b, offs);
        func.layout.insert_block(fb, oh);
        flblk.insert(b, fb);
    }
    // Fused inner blocks.
    let mut fblk: FxHashMap<Block, Block> = FxHashMap::default();
    for &b in ichain.iter() {
        let fb = func.dfg.make_block();
        let mut offs = Vec::new();
        for &p in func.dfg.block_params(b).to_vec().iter() {
            let ty = func.dfg.value_type(p);
            let isdep = dep.contains(&func.dfg.resolve_aliases(p));
            offs.push((func.dfg.block_params(fb).len(), isdep));
            for _ in 0..if isdep { j } else { 1 } {
                func.dfg.append_block_param(fb, ty);
            }
        }
        poff.insert(b, offs);
        func.layout.insert_block(fb, oh);
        fblk.insert(b, fb);
    }
    // Fused post-merge: dep-split post params. The fused inner's exits
    // and any lane zero-trip skips all land here; from it each copy's
    // tail chain picks out its own lane's values.
    let fpost = func.dfg.make_block();
    {
        let mut offs = Vec::new();
        for &p in func.dfg.block_params(post).to_vec().iter() {
            let ty = func.dfg.value_type(p);
            let isdep = dep.contains(&func.dfg.resolve_aliases(p));
            offs.push((func.dfg.block_params(fpost).len(), isdep));
            for _ in 0..if isdep { j } else { 1 } {
                func.dfg.append_block_param(fpost, ty);
            }
        }
        poff.insert(post, offs);
        func.layout.insert_block(fpost, oh);
    }
    // `fpost` param slice for copy `d` — the args binding tailblk[d][0]'s
    // (post's flat) params from the fused merge.
    let fpost_args = |func: &Function, d: usize| -> Vec<BlockArg> {
        let fpp = func.dfg.block_params(fpost);
        let mut out = Vec::new();
        for (q, _) in func.dfg.block_params(post).iter().enumerate() {
            let (off, isdep) = poff[&post][q];
            out.push(BlockArg::Value(fpp[off + if isdep { d } else { 0 }]));
        }
        out
    };
    // Seed param maps for the chooser, lane and inner blocks.
    {
        let chb = opre[chpos];
        for (blk, fb) in [(chb, fch)]
            .into_iter()
            .chain(flane.iter().map(|&b| (b, flblk[&b])))
            .chain(ichain.iter().map(|&b| (b, fblk[&b])))
        {
            let fbp = func.dfg.block_params(fb).to_vec();
            for (q, &p) in func.dfg.block_params(blk).to_vec().iter().enumerate() {
                let (off, isdep) = poff[&blk][q];
                let p = func.dfg.resolve_aliases(p);
                for d in 0..j {
                    vmaps[d].insert(p, fbp[off + if isdep { d } else { 0 }]);
                }
            }
        }
    }
    // Tail blocks per copy.
    let mut tailblk: Vec<Vec<Block>> = Vec::new();
    for _ in 0..j {
        let mut row = Vec::new();
        for &b in &opost {
            let nb = func.dfg.make_block();
            for &p in func.dfg.block_params(b).to_vec().iter() {
                let ty = func.dfg.value_type(p);
                func.dfg.append_block_param(nb, ty);
            }
            func.layout.insert_block(nb, oh);
            row.push(nb);
        }
        tailblk.push(row);
    }
    let fih = fblk[&ih];
    // `ivp`'s per-d images were materialized in ojh already.
    let _ = func.dfg.value_type(ivp);
    let ex_tgt = |e: &JamExit| e.clone_root.unwrap_or(e.tgt);

    // Pre-chooser blocks, copy by copy: each copy's chain feeds the
    // next's; the last copy's chain enters the fused chooser.
    for d in 0..j {
        for (pi, &b) in opre[..chpos].iter().enumerate() {
            let nb = preblk[d][pi];
            for (q, &p) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                vmaps[d].insert(func.dfg.resolve_aliases(p), func.dfg.block_params(nb)[q]);
            }
            jam_emit_flat(func, b, nb, d, &mut vmaps);
            let t = func.layout.last_inst(b).unwrap();
            // The chain's continue target after block pi for copy d:
            // the next pre block, the next copy's first pre block once
            // this copy's chain ends at the chooser, or the fused
            // chooser itself for the last copy.
            let cont = |func: &Function,
                        bc: BlockCall,
                        vm: &[FxHashMap<Value, Value>]|
             -> (Block, Vec<BlockArg>) {
                if pi + 1 < chpos {
                    debug_assert_eq!(bc.block(&func.dfg.value_lists), opre[pi + 1]);
                    (preblk[d][pi + 1], jam_flat_args(func, d, bc, vm))
                } else if d + 1 < j {
                    (
                        preblk[d + 1][0],
                        jam_flat_args(func, d + 1, pre_entry_bc.unwrap(), vm),
                    )
                } else {
                    (fch, jam_fused_args(func, j, bc, opre[chpos], vm, &poff))
                }
            };
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    let (tgt, args) = cont(func, destination, &vmaps);
                    FuncCursor::new(func).at_bottom(nb).ins().jump(tgt, &args);
                }
                InstructionData::Brif { arg: c, .. } => {
                    let c = func.dfg.resolve_aliases(c);
                    let cm = *vmaps[d].get(&c).unwrap_or(&c);
                    let e = oexits
                        .iter()
                        .find(|e| e.pos == pi)
                        .expect("jam2: pre brif without exit");
                    let (ctgt, cargs) = cont(func, e.cont_bc, &vmaps);
                    let eargs = jam_exit_args(func, d, e, &vmaps);
                    let etgt = ex_tgt(e);
                    let mut pos = FuncCursor::new(func).at_bottom(nb);
                    if e.epos == 0 {
                        pos.ins().brif(cm, etgt, &eargs, ctgt, &cargs);
                    } else {
                        pos.ins().brif(cm, ctgt, &cargs, etgt, &eargs);
                    }
                }
                _ => unreachable!("jam2: pre terminator"),
            }
        }
    }

    // Fused chooser: clone dep insts per-d, shared once.
    {
        let chb = opre[chpos];
        jam_emit_fused(func, chb, fch, j, &dep, &mut vmaps);
        let ti = func.layout.last_inst(chb).unwrap();
        let InstructionData::Brif { arg: c, .. } = func.dfg.insts[ti] else {
            unreachable!()
        };
        let c = func.dfg.resolve_aliases(c);
        // AND of per-copy conds (all copies take the fused lane). For a
        // d1-fused chooser the lane is taken when the cond is false —
        // OR the conds and negate via brif order instead.
        let (ftgt, entry) = if let Some(&lb) = flane.first() {
            (
                flblk[&lb],
                jam_fused_args(func, j, lane_bc.unwrap(), lb, &vmaps, &poff),
            )
        } else {
            (fih, jam_fused_args(func, j, ientry_bc, ih, &vmaps, &poff))
        };
        let rem: Vec<BlockArg> = ojhparams.iter().map(|&v| v.into()).collect();
        let mut pos = FuncCursor::new(func).at_bottom(fch);
        if fused_on_d0 {
            let mut fcond = *vmaps[0].get(&c).unwrap_or(&c);
            for d in 1..j {
                let cd = *vmaps[d].get(&c).unwrap_or(&c);
                fcond = pos.ins().band(fcond, cd);
            }
            pos.ins().brif(fcond, ftgt, &entry, oh, &rem);
        } else {
            let mut fcond = *vmaps[0].get(&c).unwrap_or(&c);
            for d in 1..j {
                let cd = *vmaps[d].get(&c).unwrap_or(&c);
                fcond = pos.ins().bor(fcond, cd);
            }
            pos.ins().brif(fcond, oh, &rem, ftgt, &entry);
        }
    }

    // Fused lane blocks between the chooser and the inner loop: dep
    // insts cloned per copy like the inner itself. A lane terminator
    // either enters `ih` / the next lane block, or exits to `post` (a
    // zero-trip skip) or a cold JamExit.
    for &b in flane.iter() {
        let fb = flblk[&b];
        jam_emit_fused(func, b, fb, j, &dep, &mut vmaps);
        let t = func.layout.last_inst(b).unwrap();
        match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => {
                let nb = destination.block(&func.dfg.value_lists);
                if nb == ih {
                    let args = jam_fused_args(func, j, destination, ih, &vmaps, &poff);
                    FuncCursor::new(func).at_bottom(fb).ins().jump(fih, &args);
                } else {
                    let nt = flblk[&nb];
                    let args = jam_fused_args(func, j, destination, nb, &vmaps, &poff);
                    FuncCursor::new(func).at_bottom(fb).ins().jump(nt, &args);
                }
            }
            InstructionData::Brif { arg: c, .. } => {
                let c = func.dfg.resolve_aliases(c);
                let cm = *vmaps[0].get(&c).unwrap_or(&c);
                let dests: Vec<BlockCall> = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .to_vec();
                let mut out: Vec<(Block, Vec<BlockArg>)> = Vec::new();
                for bc in dests {
                    let db = bc.block(&func.dfg.value_lists);
                    if db == ih {
                        out.push((fih, jam_fused_args(func, j, bc, ih, &vmaps, &poff)));
                    } else if flblk.contains_key(&db) {
                        out.push((flblk[&db], jam_fused_args(func, j, bc, db, &vmaps, &poff)));
                    } else if db == post {
                        out.push((fpost, jam_fused_args(func, j, bc, post, &vmaps, &poff)));
                    } else {
                        let e = lexits
                            .iter()
                            .find(|e| flane.get(e.pos).copied() == Some(b) && e.tgt == db)
                            .expect("jam2: lane brif without exit");
                        out.push((ex_tgt(e), jam_exit_args(func, 0, e, &vmaps)));
                    }
                }
                let mut pos = FuncCursor::new(func).at_bottom(fb);
                pos.ins().brif(cm, out[0].0, &out[0].1, out[1].0, &out[1].1);
            }
            _ => unreachable!("jam2: lane terminator"),
        }
    }

    // Fused inner emission (same as run_jam).
    for (ci, &b) in ichain.iter().enumerate() {
        let fb = fblk[&b];
        jam_emit_fused(func, b, fb, j, &dep, &mut vmaps);
        let t = func.layout.last_inst(b).unwrap();
        match func.dfg.insts[t] {
            InstructionData::Jump { .. } => {
                let bc = func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[0];
                let nb = bc.block(&func.dfg.value_lists);
                if nb == ih {
                    let args = jam_fused_args(func, j, bc, ih, &vmaps, &poff);
                    FuncCursor::new(func).at_bottom(fb).ins().jump(fih, &args);
                } else {
                    let args = jam_fused_args(func, j, bc, nb, &vmaps, &poff);
                    FuncCursor::new(func)
                        .at_bottom(fb)
                        .ins()
                        .jump(fblk[&nb], &args);
                }
            }
            InstructionData::Brif { arg: c, .. } => {
                let c = func.dfg.resolve_aliases(c);
                if ci == ipos {
                    // The normal inner exit.
                    let cm = *vmaps[0].get(&c).unwrap_or(&c);
                    let dests: Vec<BlockCall> = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .to_vec();
                    let (cont_bc, post_bc, epos) = if dests[0].block(&func.dfg.value_lists) == post
                    {
                        (dests[1], dests[0], 0)
                    } else {
                        (dests[0], dests[1], 1)
                    };
                    let cb = cont_bc.block(&func.dfg.value_lists);
                    if cb == ih {
                        // Latch exit.
                        let cargs = jam_fused_args(func, j, cont_bc, ih, &vmaps, &poff);
                        let pargs = jam_fused_args(func, j, post_bc, post, &vmaps, &poff);
                        let mut pos = FuncCursor::new(func).at_bottom(fb);
                        if epos == 0 {
                            pos.ins().brif(cm, fpost, &pargs, fih, &cargs);
                        } else {
                            pos.ins().brif(cm, fih, &cargs, fpost, &pargs);
                        }
                    } else {
                        let cargs = jam_fused_args(func, j, cont_bc, cb, &vmaps, &poff);
                        let pargs = jam_fused_args(func, j, post_bc, post, &vmaps, &poff);
                        let ctgt = fblk[&cb];
                        let mut pos = FuncCursor::new(func).at_bottom(fb);
                        if epos == 0 {
                            pos.ins().brif(cm, fpost, &pargs, ctgt, &cargs);
                        } else {
                            pos.ins().brif(cm, ctgt, &cargs, fpost, &pargs);
                        }
                    }
                } else {
                    let e = cands[fused]
                        .iexits
                        .iter()
                        .find(|e| ichain[e.pos] == b)
                        .expect("jam2: inner brif without exit");
                    let cblk = fblk[&e.cont_bc.block(&func.dfg.value_lists)];
                    if dep.contains(&c) {
                        let mut cur = fb;
                        for d in 0..j {
                            let cm = *vmaps[d].get(&c).unwrap_or(&c);
                            let eargs = jam_exit_args(func, d, e, &vmaps);
                            let etgt = ex_tgt(e);
                            let is_last = d + 1 == j;
                            let (cargs, nxt) = if is_last {
                                (
                                    jam_fused_args(
                                        func,
                                        j,
                                        e.cont_bc,
                                        e.cont_bc.block(&func.dfg.value_lists),
                                        &vmaps,
                                        &poff,
                                    ),
                                    cblk,
                                )
                            } else {
                                (Vec::new(), {
                                    let mb = func.dfg.make_block();
                                    func.layout.insert_block(mb, oh);
                                    mb
                                })
                            };
                            let mut pos = FuncCursor::new(func).at_bottom(cur);
                            if e.epos == 0 {
                                pos.ins().brif(cm, etgt, &eargs, nxt, &cargs);
                            } else {
                                pos.ins().brif(cm, nxt, &cargs, etgt, &eargs);
                            }
                            cur = nxt;
                        }
                    } else {
                        let cm = *vmaps[0].get(&c).unwrap_or(&c);
                        let cargs = jam_fused_args(
                            func,
                            j,
                            e.cont_bc,
                            e.cont_bc.block(&func.dfg.value_lists),
                            &vmaps,
                            &poff,
                        );
                        let eargs = jam_exit_args(func, 0, e, &vmaps);
                        let etgt = ex_tgt(e);
                        let mut pos = FuncCursor::new(func).at_bottom(fb);
                        if e.epos == 0 {
                            pos.ins().brif(cm, etgt, &eargs, cblk, &cargs);
                        } else {
                            pos.ins().brif(cm, cblk, &cargs, etgt, &eargs);
                        }
                    }
                }
            }
            _ => unreachable!("jam2: inner terminator"),
        }
    }
    let _ = ilatch;

    // The fused post-merge feeds copy 0's tail; each subsequent copy's
    // tail is entered from the previous copy's latch, binding its slice
    // of the fused merge params.
    {
        let args = fpost_args(func, 0);
        FuncCursor::new(func)
            .at_bottom(fpost)
            .ins()
            .jump(tailblk[0][0], &args);
    }

    // ---- tail emission ----
    for d in 0..j {
        for (pi, &b) in opost.iter().enumerate() {
            let nb = tailblk[d][pi];
            for (q, &p) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                vmaps[d].insert(func.dfg.resolve_aliases(p), func.dfg.block_params(nb)[q]);
            }
            jam_emit_flat(func, b, nb, d, &mut vmaps);
            let t = func.layout.last_inst(b).unwrap();
            match func.dfg.insts[t] {
                InstructionData::Jump { destination, .. } => {
                    let db = destination.block(&func.dfg.value_lists);
                    if db == oh {
                        let (tgt, args): (Block, Vec<BlockArg>) = if d + 1 < j {
                            (tailblk[d + 1][0], fpost_args(func, d + 1))
                        } else {
                            (ojh, jam_flat_args(func, d, destination, &vmaps))
                        };
                        FuncCursor::new(func).at_bottom(nb).ins().jump(tgt, &args);
                    } else {
                        let args = jam_flat_args(func, d, destination, &vmaps);
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .jump(tailblk[d][pi + 1], &args);
                    }
                }
                InstructionData::Brif { arg: c, .. } => {
                    let c = func.dfg.resolve_aliases(c);
                    let cm = *vmaps[d].get(&c).unwrap_or(&c);
                    let dests: Vec<BlockCall> = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .to_vec();
                    let (d0, d1) = (
                        dests[0].block(&func.dfg.value_lists),
                        dests[1].block(&func.dfg.value_lists),
                    );
                    if d0 == oh || d1 == oh {
                        let (oh_bc, out_bc, opos) = if d0 == oh {
                            (dests[0], dests[1], 0)
                        } else {
                            (dests[1], dests[0], 1)
                        };
                        let (otgt, oargs): (Block, Vec<BlockArg>) = if d + 1 < j {
                            (tailblk[d + 1][0], fpost_args(func, d + 1))
                        } else {
                            (ojh, jam_flat_args(func, d, oh_bc, &vmaps))
                        };
                        let xargs = jam_flat_args(func, d, out_bc, &vmaps);
                        let xtgt = out_bc.block(&func.dfg.value_lists);
                        let mut pos = FuncCursor::new(func).at_bottom(nb);
                        if opos == 0 {
                            pos.ins().brif(cm, otgt, &oargs, xtgt, &xargs);
                        } else {
                            pos.ins().brif(cm, xtgt, &xargs, otgt, &oargs);
                        }
                    } else {
                        let e = oexits
                            .iter()
                            .find(|e| {
                                e.pos >= opre.len()
                                    && opost.get(e.pos - opre.len()).copied() == Some(b)
                            })
                            .expect("jam2: post brif without exit");
                        let cargs = jam_flat_args(func, d, e.cont_bc, &vmaps);
                        let eargs = jam_exit_args(func, d, e, &vmaps);
                        let etgt = ex_tgt(e);
                        let ctgt = tailblk[d][pi + 1];
                        let mut pos = FuncCursor::new(func).at_bottom(nb);
                        if e.epos == 0 {
                            pos.ins().brif(cm, etgt, &eargs, ctgt, &cargs);
                        } else {
                            pos.ins().brif(cm, ctgt, &cargs, etgt, &eargs);
                        }
                    }
                }
                _ => unreachable!("jam2: post terminator"),
            }
        }
    }

    // ---- ojh guard brif + entry redirect ----
    {
        // The fused path is entered through the first pre block (or the
        // fused chooser directly when there are none); its params bind
        // the edge args that entered the original chain.
        let (gtgt, gargs): (Block, Vec<BlockArg>) = if chpos > 0 {
            (
                preblk[0][0],
                jam_flat_args(func, 0, pre_entry_bc.unwrap(), &vmaps),
            )
        } else {
            (
                fch,
                jam_fused_args(func, j, into_bc.unwrap(), opre[chpos], &vmaps, &poff),
            )
        };
        let rargs: Vec<BlockArg> = ojhparams.iter().map(|&v| v.into()).collect();
        FuncCursor::new(func)
            .at_bottom(ojh)
            .ins()
            .brif(ok_guard, gtgt, &gargs, oh, &rargs);
    }
    let entries: Vec<(Block, Inst)> = cfg
        .pred_iter(oh)
        .filter(|p| !obody.contains(&p.block) && p.block != ojh)
        .map(|p| (p.block, p.inst))
        .collect();
    for (_pb, pi) in entries {
        let dfg = &mut func.dfg;
        let ndest = dfg.insts[pi]
            .branch_destination(&dfg.jump_tables, &dfg.exception_tables)
            .len();
        for slot in 0..ndest {
            let dfg = &mut func.dfg;
            let bc = &mut dfg.insts[pi]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[slot];
            if bc.block(&dfg.value_lists) == oh {
                let args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
                *bc = BlockCall::new(ojh, args.iter().copied(), &mut dfg.value_lists);
            }
        }
    }
    if debug() {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::punroll", "jam2 {name} block{}: jammed x{j} (chooser)", oh.as_u32())
        };
    }
    Some(vec![ojh])
}

/// Clone `ii` into `dst` under `vmap` (identity block map — callers fix
/// terminators themselves).
fn clone_inst_into(
    func: &mut Function,
    ii: Inst,
    dst: Block,
    vmap: &FxHashMap<Value, Value>,
) -> Inst {
    let src = func.dfg.insts[ii];
    let nbmap: FxHashMap<Block, Block> = FxHashMap::default();
    let data = {
        let mut m = Vm {
            func,
            vmap,
            bmap: &nbmap,
        };
        src.map(&mut m)
    };
    let ni = func.dfg.make_inst(data);
    let ctv = func.dfg.ctrl_typevar(ii);
    func.set_srcloc(ni, func.srcloc(ii));
    func.dfg.make_inst_results(ni, ctv);
    func.layout.append_inst(ni, dst);
    ni
}

/// Edge args for a fused inner target: each orig arg supplies J mapped
/// values when the target's param at that position is `dep`, else one.
#[allow(clippy::too_many_arguments)]
fn jam_fused_args(
    func: &Function,
    j: usize,
    bc: BlockCall,
    tgt: Block,
    vmaps: &[FxHashMap<Value, Value>],
    poff: &FxHashMap<Block, Vec<(usize, bool)>>,
) -> Vec<BlockArg> {
    let mut out: Vec<BlockArg> = Vec::new();
    for (q, a) in bc.args(&func.dfg.value_lists).enumerate() {
        let v = match a {
            BlockArg::Value(v) => func.dfg.resolve_aliases(v),
            _ => unreachable!("jam: non-value edge arg"),
        };
        let (_, isdep) = poff[&tgt][q];
        if isdep {
            for d in 0..j {
                out.push(BlockArg::Value(*vmaps[d].get(&v).unwrap_or(&v)));
            }
        } else {
            out.push(BlockArg::Value(*vmaps[0].get(&v).unwrap_or(&v)));
        }
    }
    out
}

/// Plain per-copy edge args for cloned (non-fused) blocks.
fn jam_flat_args(
    func: &Function,
    d: usize,
    bc: BlockCall,
    vmaps: &[FxHashMap<Value, Value>],
) -> Vec<BlockArg> {
    bc.args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => {
                let v = func.dfg.resolve_aliases(v);
                BlockArg::Value(*vmaps[d].get(&v).unwrap_or(&v))
            }
            a => a,
        })
        .collect()
}

/// Side-exit edge: args mapped under vmaps[d] plus appended lval bindings.
fn jam_exit_args(
    func: &Function,
    d: usize,
    e: &JamExit,
    vmaps: &[FxHashMap<Value, Value>],
) -> Vec<BlockArg> {
    let mut out = jam_flat_args(func, d, e.exit_bc, vmaps);
    if e.clone_root.is_some() {
        for &lv in &e.lvals {
            let lv = func.dfg.resolve_aliases(lv);
            out.push(BlockArg::Value(*vmaps[d].get(&lv).unwrap_or(&lv)));
        }
    }
    out
}

/// Clone `src`'s non-terminator insts into `dst`, once per copy for
/// `dep` insts (under vmaps[d]), once for the rest (under vmaps[0]).
fn jam_emit_fused(
    func: &mut Function,
    src: Block,
    dst: Block,
    j: usize,
    dep: &FxHashSet<Value>,
    vmaps: &mut [FxHashMap<Value, Value>],
) {
    let insts: Vec<Inst> = func.layout.block_insts(src).collect();
    for &ii in &insts[..insts.len() - 1] {
        let variant = func
            .dfg
            .inst_values(ii)
            .any(|v| dep.contains(&func.dfg.resolve_aliases(v)));
        if variant {
            for d in 0..j {
                let ni = clone_inst_into(func, ii, dst, &vmaps[d]);
                for (&o, &nv) in func
                    .dfg
                    .inst_results(ii)
                    .iter()
                    .zip(func.dfg.inst_results(ni).iter())
                {
                    vmaps[d].insert(func.dfg.resolve_aliases(o), nv);
                }
            }
        } else {
            let ni = clone_inst_into(func, ii, dst, &vmaps[0]);
            for (&o, &nv) in func
                .dfg
                .inst_results(ii)
                .iter()
                .zip(func.dfg.inst_results(ni).iter())
            {
                let o = func.dfg.resolve_aliases(o);
                for vm in vmaps.iter_mut() {
                    vm.insert(o, nv);
                }
            }
        }
    }
}

/// Clone `src`'s non-terminator insts into `dst` under `vmaps[d]`.
fn jam_emit_flat(
    func: &mut Function,
    src: Block,
    dst: Block,
    d: usize,
    vmaps: &mut [FxHashMap<Value, Value>],
) {
    let insts: Vec<Inst> = func.layout.block_insts(src).collect();
    for &ii in &insts[..insts.len() - 1] {
        let ni = clone_inst_into(func, ii, dst, &vmaps[d]);
        for (&o, &nv) in func
            .dfg
            .inst_results(ii)
            .iter()
            .zip(func.dfg.inst_results(ni).iter())
        {
            vmaps[d].insert(func.dfg.resolve_aliases(o), nv);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::{AbiParam, Signature, UserFuncName};
    use cranelift_codegen::isa::CallConv;

    /// `size` starts at 54 and steps `size - size/2` while `size >= 2`.
    /// Six copies, no loop left, verifier-clean.
    #[test]
    fn halving_unrolls_a_constant_54() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, h, exit] {
            func.layout.append_block(b);
        }
        let size = func.dfg.append_block_param(h, types::I32);
        let base = func.dfg.append_block_param(h, types::I32);
        func.dfg.append_block_param(exit, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k = cur.ins().iconst(types::I32, 54);
        let z = cur.ins().iconst(types::I32, 0);
        cur.ins().jump(h, &[BlockArg::Value(k), BlockArg::Value(z)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I32, 1);
        let two = cur.ins().iconst(types::I32, 2);
        let half = cur.ins().ushr(size, one);
        let mid = cur.ins().iadd(base, half);
        let new_size = cur.ins().isub(size, half);
        let c = cur.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, new_size, two);
        cur.ins().brif(
            c,
            h,
            &[BlockArg::Value(new_size), BlockArg::Value(mid)],
            exit,
            &[BlockArg::Value(mid)],
        );

        let rv = func.dfg.block_params(exit)[0];
        FuncCursor::new(&mut func).at_bottom(exit).ins().return_(&[rv]);

        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(halving_unroll(&mut func, &mut an, "t"), 1);
        let back = func.layout.blocks().any(|b| {
            func.layout.last_inst(b).is_some_and(|t| {
                func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .any(|bc| bc.block(&func.dfg.value_lists) == b)
            })
        });
        assert!(!back, "the halving loop is gone");
        let shifts = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|i| func.dfg.insts[*i].opcode() == Opcode::Ushr)
            .count();
        assert_eq!(shifts, 6);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("halving produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Rotated `while size > 1`: the test is on the header param and the
    /// body block jumps back with the halved size.
    #[test]
    fn halving_unrolls_a_header_tested_54() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let body = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, h, body, exit] {
            func.layout.append_block(b);
        }
        let size = func.dfg.append_block_param(h, types::I32);
        let base = func.dfg.append_block_param(h, types::I32);
        func.dfg.append_block_param(exit, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k = cur.ins().iconst(types::I32, 54);
        let z = cur.ins().iconst(types::I32, 0);
        cur.ins().jump(h, &[BlockArg::Value(k), BlockArg::Value(z)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I32, 1);
        let c = cur.ins().icmp(IntCC::UnsignedGreaterThan, size, one);
        cur.ins().brif(c, body, &[], exit, &[BlockArg::Value(base)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(body);
        let one = cur.ins().iconst(types::I32, 1);
        let half = cur.ins().ushr(size, one);
        let mid = cur.ins().iadd(base, half);
        let new_size = cur.ins().isub(size, half);
        cur.ins().jump(h, &[BlockArg::Value(new_size), BlockArg::Value(mid)]);

        let rv = func.dfg.block_params(exit)[0];
        FuncCursor::new(&mut func).at_bottom(exit).ins().return_(&[rv]);

        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(halving_unroll(&mut func, &mut an, "t"), 1);
        let shifts = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|i| func.dfg.insts[*i].opcode() == Opcode::Ushr)
            .count();
        assert_eq!(shifts, 6);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("halving produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Rotated search: the header is the body and a later block tests
    /// `new_size >= 2`, which is the shape `lookup_slow` actually has.
    #[test]
    fn halving_unrolls_a_rotated_chain_54() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let mid_b = func.dfg.make_block();
        let latch = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, h, mid_b, latch, exit] {
            func.layout.append_block(b);
        }
        let size = func.dfg.append_block_param(h, types::I32);
        let base = func.dfg.append_block_param(h, types::I32);
        func.dfg.append_block_param(exit, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let k = cur.ins().iconst(types::I32, 54);
        let z = cur.ins().iconst(types::I32, 0);
        cur.ins().jump(h, &[BlockArg::Value(k), BlockArg::Value(z)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I32, 1);
        let half = cur.ins().ushr(size, one);
        let mid = cur.ins().iadd(base, half);
        cur.ins().jump(mid_b, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(mid_b);
        let new_size = cur.ins().isub(size, half);
        cur.ins().jump(latch, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(latch);
        let two = cur.ins().iconst(types::I32, 2);
        let c = cur.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, new_size, two);
        cur.ins().brif(
            c,
            h,
            &[BlockArg::Value(new_size), BlockArg::Value(mid)],
            exit,
            &[BlockArg::Value(mid)],
        );

        let rv = func.dfg.block_params(exit)[0];
        FuncCursor::new(&mut func).at_bottom(exit).ins().return_(&[rv]);

        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(halving_unroll(&mut func, &mut an, "t"), 1);
        let shifts = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|i| func.dfg.insts[*i].opcode() == Opcode::Ushr)
            .count();
        assert_eq!(shifts, 6);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("halving produced invalid IR: {e}\n{}", func.display());
        }
    }

    #[test]
    fn peel_skips_unknown_trip_and_mul10_by_default() {
        // Unknown-trip non-mul10 loop: must not be blind-peeled by default.
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig.clone());
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, h, exit] {
            func.layout.append_block(b);
        }
        let n = func.dfg.append_block_param(entry, types::I64);
        let init = func.dfg.append_block_param(entry, types::I64);
        let i = func.dfg.append_block_param(h, types::I64);
        let acc = func.dfg.append_block_param(h, types::I64);
        let out = func.dfg.append_block_param(exit, types::I64);
        FuncCursor::new(&mut func)
            .at_bottom(entry)
            .ins()
            .jump(h, &[BlockArg::Value(n), BlockArg::Value(init)]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I64, 1);
        let ni = cur.ins().isub(i, one);
        let nacc = cur.ins().iadd(acc, i);
        let c = cur.ins().icmp_imm_s(IntCC::NotEqual, ni, 0);
        cur.ins().brif(
            c,
            h,
            &[BlockArg::Value(ni), BlockArg::Value(nacc)],
            exit,
            &[BlockArg::Value(nacc)],
        );
        FuncCursor::new(&mut func).at_bottom(exit).ins().return_(&[out]);
        let mut cfg = ControlFlowGraph::with_function(&func);
        let mut dt = DominatorTree::with_function(&func, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(&func, &cfg, &dt);
        let lp = la.loops().next().unwrap();
        let hdr = la.loop_header(lp);
        assert_eq!(
            run_peel(&mut func, &cfg, &dt, &la, lp, hdr, "unknown_trip", None, false, false),
            None,
            "unknown-trip loop should not blind-peel when PLIRON_PEEL_BLIND is unset"
        );

        // `* 10` Horner digit loop: multiplication by ten alone is not a
        // trip bound, so the default profitability rule leaves it rolled too.
        let mut func2 = Function::with_name_signature(UserFuncName::user(0, 1), sig);
        let e2 = func2.dfg.make_block();
        let h2 = func2.dfg.make_block();
        let x2 = func2.dfg.make_block();
        for b in [e2, h2, x2] {
            func2.layout.append_block(b);
        }
        let n2 = func2.dfg.append_block_param(e2, types::I64);
        let init2 = func2.dfg.append_block_param(e2, types::I64);
        let i2 = func2.dfg.append_block_param(h2, types::I64);
        let acc2 = func2.dfg.append_block_param(h2, types::I64);
        let out2 = func2.dfg.append_block_param(x2, types::I64);
        FuncCursor::new(&mut func2)
            .at_bottom(e2)
            .ins()
            .jump(h2, &[BlockArg::Value(n2), BlockArg::Value(init2)]);
        let mut cur = FuncCursor::new(&mut func2).at_bottom(h2);
        let one = cur.ins().iconst(types::I64, 1);
        let ten = cur.ins().iconst(types::I64, 10);
        let ni = cur.ins().isub(i2, one);
        let mul = cur.ins().imul(acc2, ten);
        let nacc = cur.ins().iadd(mul, i2);
        let c = cur.ins().icmp_imm_s(IntCC::NotEqual, ni, 0);
        cur.ins().brif(
            c,
            h2,
            &[BlockArg::Value(ni), BlockArg::Value(nacc)],
            x2,
            &[BlockArg::Value(nacc)],
        );
        FuncCursor::new(&mut func2).at_bottom(x2).ins().return_(&[out2]);
        cfg.compute(&func2);
        dt.compute(&func2, &cfg);
        la.compute(&func2, &cfg, &dt);
        let lp2 = la.loops().next().unwrap();
        let hdr2 = la.loop_header(lp2);
        assert_eq!(
            run_peel(&mut func2, &cfg, &dt, &la, lp2, hdr2, "mul10", None, true, false),
            None,
            "Horner *10 loop should not peel by default without a trip bound"
        );
        // Wasm keeps the measured straight-line digit shape by default.
        // The native probe above returned before mutating the function.
        assert_eq!(
            run_peel(&mut func2, &cfg, &dt, &la, lp2, hdr2, "mul10", None, true, true),
            Some(()),
            "Horner *10 loop should keep peeling on wasm"
        );
    }

    /// Pre-incremented IV (`v0=0, v1=1; store; brif (v1 < 3), h(v1, v1+1), exit`):
    /// `cnt.d == 0` so `trip_max_exact(1, 3, 1) == 3` is the EXACT trip count
    /// (iterations `v0 = 0, 1, 2`), NOT one above it. `run_peel` previously
    /// subtracted 1 (`k = 2`) and unconditionally jumped to `exit` after copy 1,
    /// dropping iteration 2 (`image` `interleave_planes` / `planar.tiff`).
    #[test]
    fn peel_preincremented_iv_d0_keeps_all_trips() {
        use cranelift_codegen::ir::MemFlagsData;
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let e = func.dfg.make_block();
        let h = func.dfg.make_block();
        let x = func.dfg.make_block();
        for b in [e, h, x] {
            func.layout.append_block(b);
        }
        let dst = func.dfg.append_block_param(e, types::I64);
        let i_cur = func.dfg.append_block_param(h, types::I64);
        let i_next = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(e);
        let c0 = cur.ins().iconst(types::I64, 0);
        let c1 = cur.ins().iconst(types::I64, 1);
        let c3 = cur.ins().iconst(types::I64, 3);
        cur.ins()
            .jump(h, &[BlockArg::Value(c0), BlockArg::Value(c1)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let addr = cur.ins().iadd(dst, i_cur);
        cur.ins()
            .store(MemFlagsData::new().with_notrap(), i_cur, addr, 0);
        let cond = cur.ins().icmp(IntCC::UnsignedLessThan, i_next, c3);
        let one = cur.ins().iconst(types::I64, 1);
        let i_next2 = cur.ins().iadd(i_next, one);
        cur.ins().brif(
            cond,
            h,
            &[BlockArg::Value(i_next), BlockArg::Value(i_next2)],
            x,
            &[],
        );

        FuncCursor::new(&mut func).at_bottom(x).ins().return_(&[]);

        let mut cfg = ControlFlowGraph::new();
        cfg.compute(&func);
        let mut dt = DominatorTree::new();
        dt.compute(&func, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(&func, &cfg, &dt);
        let lp = la.loops().next().unwrap();
        let hdr = la.loop_header(lp);
        assert_eq!(
            run_peel(&mut func, &cfg, &dt, &la, lp, hdr, "preinc_d0", None, false, false),
            Some(()),
        );
        // Count stores reachable from entry (excluding dead original header `h`).
        cfg.compute(&func);
        dt.compute(&func, &cfg);
        let reachable_stores: usize = func
            .layout
            .blocks()
            .filter(|&b| dt.is_reachable(b))
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Store { .. }))
            .count();
        assert_eq!(
            reachable_stores, 3,
            "all 3 iterations must survive full peel:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("punroll produced invalid IR: {e}\n{}", func.display());
        }
    }
    /// A worst-case bound above the full-peel width is not a peeling
    /// license: copies would mostly sit ahead of a surviving residual
    /// loop (core's radix-10 integer parser, exact bound 15 for i64).
    #[test]
    fn peel_skips_exact_trip_above_full_width() {
        use cranelift_codegen::ir::MemFlagsData;
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let e = func.dfg.make_block();
        let h = func.dfg.make_block();
        let x = func.dfg.make_block();
        for b in [e, h, x] {
            func.layout.append_block(b);
        }
        let dst = func.dfg.append_block_param(e, types::I64);
        let i_cur = func.dfg.append_block_param(h, types::I64);
        let i_next = func.dfg.append_block_param(h, types::I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(e);
        let c0 = cur.ins().iconst(types::I64, 0);
        let c1 = cur.ins().iconst(types::I64, 1);
        let c16 = cur.ins().iconst(types::I64, 16);
        cur.ins().jump(h, &[BlockArg::Value(c0), BlockArg::Value(c1)]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let addr = cur.ins().iadd(dst, i_cur);
        cur.ins().store(MemFlagsData::new().with_notrap(), i_cur, addr, 0);
        let cond = cur.ins().icmp(IntCC::UnsignedLessThan, i_next, c16);
        let one = cur.ins().iconst(types::I64, 1);
        let i_next2 = cur.ins().iadd(i_next, one);
        cur.ins().brif(
            cond,
            h,
            &[BlockArg::Value(i_next), BlockArg::Value(i_next2)],
            x,
            &[],
        );
        FuncCursor::new(&mut func).at_bottom(x).ins().return_(&[]);
        let mut cfg = ControlFlowGraph::with_function(&func);
        let mut dt = DominatorTree::with_function(&func, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(&func, &cfg, &dt);
        let lp = la.loops().next().unwrap();
        let hdr = la.loop_header(lp);
        assert_eq!(
            run_peel(&mut func, &cfg, &dt, &la, lp, hdr, "exact15", None, false, false),
            None,
            "an exact 15-trip worst case must not peel eight copies ahead of the residual"
        );
    }

    /// `contains_rng` shape after `cparm` drops the stepped pointer param:
    /// `p = off + base`, `next = p + 4`, `icmp eq next, end`. `affine_with_inv`
    /// recovers `(pidx, 4, base)` while refusing a loop-variant base.
    #[test]
    fn affine_with_inv_matches_cparm_ptr_latch() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        sig.params.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let e = func.dfg.make_block();
        let h = func.dfg.make_block();
        let x = func.dfg.make_block();
        for b in [e, h, x] {
            func.layout.append_block(b);
        }
        let base = func.dfg.append_block_param(e, types::I32);
        let end = func.dfg.append_block_param(e, types::I32);
        let acc = func.dfg.append_block_param(h, types::I32);
        let off = func.dfg.append_block_param(h, types::I32);
        let mut cur = FuncCursor::new(&mut func).at_bottom(e);
        let c0 = cur.ins().iconst(types::I32, 0);
        cur.ins().jump(h, &[BlockArg::Value(c0), BlockArg::Value(c0)]);
        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let c4 = cur.ins().iconst(types::I32, 4);
        let ptr = cur.ins().iadd(off, base);
        let next = cur.ins().iadd(ptr, c4);
        let var_next = cur.ins().iadd(off, acc);
        let var_cmp = cur.ins().iadd(var_next, c4);
        let done = cur.ins().icmp(IntCC::Equal, next, end);
        let off2 = cur.ins().iadd(off, c4);
        let acc2 = cur.ins().iadd(acc, c4);
        cur.ins().brif(
            done,
            x,
            &[BlockArg::Value(acc2)],
            h,
            &[BlockArg::Value(acc2), BlockArg::Value(off2)],
        );
        FuncCursor::new(&mut func).at_bottom(x).ins().return_(&[acc2]);
        let cfg = ControlFlowGraph::with_function(&func);
        let dt = DominatorTree::with_function(&func, &cfg);
        let body: FxHashSet<Block> = [h].into_iter().collect();
        assert_eq!(affine_with_inv(&func, &cfg, &dt, h, &body, next), Some((1, 4, base)));
        assert_eq!(affine_with_inv(&func, &cfg, &dt, h, &body, ptr), Some((1, 0, base)));
        // A loop-variant base (`acc`) must be rejected.
        assert_eq!(affine_with_inv(&func, &cfg, &dt, h, &body, var_cmp), None);
    }

    /// A scalar remainder loop entered from a `loopvec` vector loop (`vh ->
    /// ve -> h`, where `ve` holds vector reduction ops or `vh`'s body holds
    /// vector loads/stores) must not be unrolled when
    /// `PLIRON_PUNROLL_NO_VECEPI=1`.
    #[test]
    fn no_vecepi_skips_loopvec_scalar_tail() {
        use cranelift_codegen::ir::MemFlagsData;
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let vh = func.dfg.make_block();
        let vb = func.dfg.make_block();
        let ve = func.dfg.make_block();
        let h = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, vh, vb, ve, h, exit] {
            func.layout.append_block(b);
        }
        let base = func.dfg.append_block_param(entry, types::I32);
        let n = func.dfg.append_block_param(entry, types::I32);
        let vi = func.dfg.append_block_param(vh, types::I32);
        let vacc = func.dfg.append_block_param(vh, types::I32X4);
        let si = func.dfg.append_block_param(h, types::I32);
        let sacc = func.dfg.append_block_param(h, types::I32);
        let rx = func.dfg.append_block_param(exit, types::I32);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let z = cur.ins().iconst(types::I32, 0);
        let vz = cur.ins().splat(types::I32X4, z);
        cur.ins().jump(vh, &[BlockArg::Value(z), BlockArg::Value(vz)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(vh);
        let go_v = cur.ins().icmp(IntCC::UnsignedLessThan, vi, n);
        cur.ins().brif(go_v, vb, &[], ve, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(vb);
        let vp = cur.ins().iadd(base, vi);
        let vl = cur
            .ins()
            .load(types::I32X4, MemFlagsData::new().with_notrap(), vp, 0);
        let vacc1 = cur.ins().iadd(vacc, vl);
        let c16 = cur.ins().iconst(types::I32, 16);
        let vi1 = cur.ins().iadd(vi, c16);
        cur.ins()
            .jump(vh, &[BlockArg::Value(vi1), BlockArg::Value(vacc1)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(ve);
        let s0 = cur.ins().extractlane(vacc, 0);
        cur.ins().jump(h, &[BlockArg::Value(vi), BlockArg::Value(s0)]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let sp = cur.ins().iadd(base, si);
        let sl = cur
            .ins()
            .load(types::I32, MemFlagsData::new().with_notrap(), sp, 0);
        let sacc1 = cur.ins().iadd(sacc, sl);
        let c4 = cur.ins().iconst(types::I32, 4);
        let si1 = cur.ins().iadd(si, c4);
        let go_s = cur.ins().icmp(IntCC::UnsignedLessThan, si1, n);
        cur.ins().brif(
            go_s,
            h,
            &[BlockArg::Value(si1), BlockArg::Value(sacc1)],
            exit,
            &[BlockArg::Value(sacc1)],
        );

        FuncCursor::new(&mut func).at_bottom(exit).ins().return_(&[rx]);

        let cfg = ControlFlowGraph::with_function(&func);
        let dt = DominatorTree::with_function(&func, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(&func, &cfg, &dt);
        let scalar_lp = la.loops().find(|&l| la.loop_header(l) == h).unwrap();
        assert!(is_vec_epilogue(&func, &cfg, &la, scalar_lp, h));

        let res = run_loop(&mut func, &cfg, &dt, &la, scalar_lp, h, "tail", None, true);
        if no_vecepi_on() {
            assert!(res.is_none(), "must skip vector epilogue when PLIRON_PUNROLL_NO_VECEPI=1");
        } else {
            assert!(res.is_some(), "expected baseline to unroll scalar epilogue");
        }
    }

}
