//! Bounded full unroll of `0..K` loops (`PLIRON_BUNROLL`, default on).
//!
//! A header param that starts at a constant and steps by `+s` on every
//! back-edge, checked in-loop against a small constant bound (postcard's
//! `for i in 0..varint_max` varint decoders — `punroll` rejects them for
//! their mid-loop exits), can't exceed `bound` iterations. Emit `bound`
//! clones of the loop body — each keeps its early exits; back-edges chain
//! to the next clone — and leave the original loop as the post-bound
//! tail, so the transform stays correct wherever the bound read misses
//! (worst case: dead code). Per-copy constants (`7*i` shift amounts, IV
//! offsets) fold in later steps; `unreach`/`jumpthread` drop the tail.
//!
//! `PLIRON_BUNROLL_UB=1` (default off) also takes a loop with no constant
//! start whose trip count a dominating fact bounds: a header param
//! stepped by -1 on every back edge, tested every trip as `x uge c`
//! (`ugt`, `ne 0`), whose entry value carries `n0 ule U` from a branch
//! above the loop (LLVM's `-unroll-max-upperbound`, 8 there). core's
//! `from_str_radix` takes its unchecked digit loop only for
//! `digits.len() <= 8` (u32, radix 10): the loop is cloned `U + 1`
//! times, each copy keeping its own exits, so its back edges are
//! straight-line code and each copy's exit test is its own branch (bench
//! kernel `parse_only`; LLVM without its upper-bound unroll runs that
//! kernel in 1.2x the cycles). The params of the copies stay params
//! (later steps fold them); the original loop is still the tail.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::instructions::InstructionMapper;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Constant, DynamicStackSlot, ExceptionTable, FuncRef, Function,
    GlobalValue, Immediate, Inst, InstructionData, JumpTable, Opcode, SigRef, StackSlot, Value,
    ValueList,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_BLOCKS: usize = 8;
const MAX_ITERS: usize = 12;
/// Non-terminator insts per loop, summed — each clone costs this again.
/// `PLIRON_BUNROLL_BODY` overrides (brotli's `sub_match!` byte-assemble
/// loop is ~100 insts of fodder that folds flat once unrolled).
const MAX_BODY: usize = 48;

fn max_body() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    if let Some((body, _)) = LATE.with(|c| c.get()) {
        return body;
    }
    *V.get_or_init(|| {
        crate::env_get("PLIRON_BUNROLL_BODY")
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_BODY)
    })
}

thread_local! {
    /// `(body cap, block cap)` of a late round (`run_late`): loops that
    /// contain loops are taken too.
    static LATE: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
}

/// The late round of `PLIRON_UNROLL2`: [`run`], but a loop may contain
/// loops (they are cloned whole: each copy keeps its inner loops, whose
/// bounds then read the copy's constant IV), with the given body and
/// block caps. rapier2d's `for q in 0..3 { for p in 0..=q { if
/// blocks[..] == u32::MAX { continue } .. } }` is that shape: the
/// trip walk of `unroll` cannot take the data-dependent `continue`,
/// and the outer loop's bound is the only constant one.
pub fn run_late(func: &mut Function, an: &mut crate::pipeline::Analysis, body: usize, blocks: usize) -> usize {
    LATE.with(|c| c.set(Some((body, blocks))));
    let n = run_inner(func, an);
    LATE.with(|c| c.set(None));
    n
}

struct Vm<'a> {
    func: &'a mut Function,
    vmap: &'a FxHashMap<Value, Value>,
    bmap: &'a FxHashMap<Block, Block>,
}
impl Vm<'_> {
    fn mv(&self, v: Value) -> Value {
        self.vmap.get(&self.func.dfg.resolve_aliases(v)).copied().unwrap_or(v)
    }
    fn mb(&self, b: Block) -> Block {
        self.bmap.get(&b).copied().unwrap_or(b)
    }
}
impl InstructionMapper for Vm<'_> {
    fn map_value(&mut self, v: Value) -> Value {
        self.mv(v)
    }
    fn map_value_list(&mut self, vl: ValueList) -> ValueList {
        let mut out = ValueList::new();
        for v in vl.as_slice(&self.func.dfg.value_lists).to_vec() {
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

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// `v` as `h[param] + d` — either directly, through `iadd(.., s)`, or
/// through a param of another in-loop block whose every in-loop in-edge
/// supplies the same affine arg (the rotated-loop latch: `h[p]` flows
/// in, `p+s` comes back out).
/// `cond` on two constants of width `w`.
fn icmp_const(cond: IntCC, a: i64, b: i64, w: u32) -> bool {
    let m = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
    let (ua, ub) = (a as u64 & m, b as u64 & m);
    let sh = 64 - w.min(64);
    let (sa, sb) = (((ua << sh) as i64) >> sh, ((ub << sh) as i64) >> sh);
    match cond {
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

fn rec_expr(
    func: &Function,
    cfg: &ControlFlowGraph,
    h: Block,
    inset: &FxHashSet<Block>,
    v: Value,
    depth: usize,
) -> Option<(usize, i64)> {
    if LATE.with(|c| c.get()).is_some() {
        let mut stack = Vec::new();
        return match rec_expr_cyc(func, cfg, h, inset, v, depth.max(16), &mut stack) {
            Some(Rec::Expr(k, d)) => Some((k, d)),
            _ => None,
        };
    }
    rec_expr_flat(func, cfg, h, inset, v, depth)
}

/// [`rec_expr`]'s result in a late round: an expression, or "the relay
/// param being resolved" (a cycle through an inner loop's header).
#[derive(Clone, Copy, PartialEq)]
enum Rec {
    Expr(usize, i64),
    Cycle,
}

/// [`rec_expr`] with nested loops: an inner loop's header param that
/// carries an outer value unchanged around the inner loop (`q + 1` riding
/// through `for p in 0..=q`) is a relay whose in-loop incoming values are
/// that value and itself. Incoming edges that lead back to a param on the
/// resolution stack are ignored; arithmetic on a cycle is not a relay.
fn rec_expr_cyc(
    func: &Function,
    cfg: &ControlFlowGraph,
    h: Block,
    inset: &FxHashSet<Block>,
    v: Value,
    depth: usize,
    stack: &mut Vec<Value>,
) -> Option<Rec> {
    if depth == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        cranelift_codegen::ir::ValueDef::Param(b, pi) if b == h => Some(Rec::Expr(pi, 0)),
        cranelift_codegen::ir::ValueDef::Param(b, m) if inset.contains(&b) => {
            if stack.contains(&v) {
                return Some(Rec::Cycle);
            }
            stack.push(v);
            let mut out: Option<Rec> = None;
            let mut ok = true;
            'preds: for p in cfg.pred_iter(b) {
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
                        ok = false;
                        break 'preds;
                    };
                    match rec_expr_cyc(func, cfg, h, inset, a, depth - 1, stack) {
                        None => {
                            ok = false;
                            break 'preds;
                        }
                        Some(Rec::Cycle) => {}
                        Some(e) => {
                            if out.is_some_and(|o| o != e) {
                                ok = false;
                                break 'preds;
                            }
                            out = Some(e);
                        }
                    }
                }
            }
            stack.pop();
            if !ok {
                return None;
            }
            Some(out.unwrap_or(Rec::Cycle))
        }
        cranelift_codegen::ir::ValueDef::Result(i, _) => {
            if let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[i] {
                for (x, c) in [(args[0], args[1]), (args[1], args[0])] {
                    if let Some(s) = iconst(func, c) {
                        if let Some(Rec::Expr(k, d)) = rec_expr_cyc(func, cfg, h, inset, x, depth - 1, stack) {
                            return Some(Rec::Expr(k, d.checked_add(s)?));
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn rec_expr_flat(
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
        cranelift_codegen::ir::ValueDef::Param(b, pi) if b == h => {
            return Some((pi, 0));
        }
        cranelift_codegen::ir::ValueDef::Param(b, m) if inset.contains(&b) => {
            // Relay param: all in-loop preds must feed the same `h[p]+d`.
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
                    let e = rec_expr_flat(func, cfg, h, inset, a, depth - 1)?;
                    if out.is_some_and(|o| o != e) {
                        return None;
                    }
                    out = Some(e);
                }
            }
            return out;
        }
        cranelift_codegen::ir::ValueDef::Result(i, _) => {
            if let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[i]
            {
                for (x, c) in [(args[0], args[1]), (args[1], args[0])] {
                    if let Some(s) = iconst(func, c) {
                        if let Some((k, d)) = rec_expr_flat(func, cfg, h, inset, x, depth - 1) {
                            return Some((k, d.checked_add(s)?));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    None
}

/// One candidate: loop `lp`, header `h`, induction param index `iv`,
/// per-iteration bound `iters`, entry preds (insts outside the loop).
struct Plan {
    h: Block,
    blocks: Vec<Block>,
    /// `(param index, v0, step)` — constant in copy i: `v0 + i*step`.
    ivs: Vec<(usize, i64, i64)>,
    iters: usize,
    entries: Vec<Inst>,
    /// LCSSA repair: `(exit-cone block, ordered in-loop values it must
    /// receive as params)`. Cloned exits then forward cloned values on
    /// the same edges.
    repair: Vec<(Block, Vec<Value>)>,
    /// `(terminator inst, target)` for every in-loop or in-cone pred
    /// edge into a repaired block — where the new args get appended.
    repair_edges: Vec<(Inst, Block)>,
    /// `PLIRON_BUNROLL_UB`: the block holding the counted test and the
    /// index of its continuing destination. The bound is a proof there,
    /// so the last copy's test always leaves: it becomes a jump to the
    /// exit, and the original loop (the tail) is unreachable.
    last_exit: Option<(Block, usize)>,
    /// `PLIRON_BUNROLL_REL`: relative pointer/value IVs `(param_idx, base,
    /// off0, step)`. In copy `i`, `h[param_idx]` becomes `base + (off0 + i*step)`.
    rel_ivs: Vec<(usize, Value, i64, i64)>,
    /// `PLIRON_BUNROLL_REL`: `(test_block, cont_idx)` — copies `0..iters-1`
    /// fold their latch `brif` directly to `jump cont`.
    mid_cont: Option<(Block, usize)>,
}

/// Peel `iadd`/`isub` with constant offsets and single-pred `Jump` block
/// params to `(base, off)` so `base + off`.
fn base_plus_off(func: &Function, cfg: &ControlFlowGraph, v: Value, depth: usize) -> (Value, i64) {
    let v = func.dfg.resolve_aliases(v);
    if depth == 0 {
        return (v, 0);
    }
    match func.dfg.value_def(v) {
        cranelift_codegen::ir::ValueDef::Param(pb, pi) => {
            let mut preds = cfg.pred_iter(pb);
            if let Some(p) = preds.next()
                && preds.next().is_none()
                && let InstructionData::Jump { destination, .. } = func.dfg.insts[p.inst]
                && destination.block(&func.dfg.value_lists) == pb
                && let Some(BlockArg::Value(a)) = destination.args(&func.dfg.value_lists).nth(pi)
            {
                return base_plus_off(func, cfg, a, depth - 1);
            }
        }
        cranelift_codegen::ir::ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                if let Some(c) = iconst(func, args[1]) {
                    let (b, o) = base_plus_off(func, cfg, args[0], depth - 1);
                    if let Some(sum) = o.checked_add(c) {
                        return (b, sum);
                    }
                }
                if let Some(c) = iconst(func, args[0]) {
                    let (b, o) = base_plus_off(func, cfg, args[1], depth - 1);
                    if let Some(sum) = o.checked_add(c) {
                        return (b, sum);
                    }
                }
            }
            InstructionData::Binary { opcode: Opcode::Isub, args } => {
                if let Some(c) = iconst(func, args[1]) {
                    let (b, o) = base_plus_off(func, cfg, args[0], depth - 1);
                    if let Some(diff) = o.checked_sub(c) {
                        return (b, diff);
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }
    (v, 0)
}

/// Detect a loop whose IV starts at a non-constant `base` value, steps by
/// constant `s > 0`, and exits on `eq`/`ne` against `base + off`. Exact in
/// modular arithmetic (`Z/2^w Z`) whenever `0 <= rem < 2^w` and `rem % s == 0`.
#[allow(clippy::too_many_arguments)]
fn rel_plan(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    blocks: &[Block],
    inset: &FxHashSet<Block>,
    entries: &[Inst],
    backs: &[Inst],
) -> Option<(usize, Vec<(usize, Value, i64, i64)>, Block, usize)> {
    let pool = &func.dfg.value_lists;
    let params = func.dfg.block_params(h);
    let latches: Vec<Block> = backs.iter().filter_map(|&bi| func.layout.inst_block(bi)).collect();
    let mut rel_ivs: Vec<(usize, Value, i64, i64)> = Vec::new();
    'p: for (pi, _) in params.iter().enumerate() {
        let mut entry_val: Option<Value> = None;
        for &ei in entries {
            let mut got = false;
            for bc in func.dfg.insts[ei].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(pool) != h {
                    continue;
                }
                let Some(BlockArg::Value(v)) = bc.args(pool).nth(pi) else {
                    continue 'p;
                };
                let v = func.dfg.resolve_aliases(v);
                if entry_val.is_some_and(|x| x != v) {
                    continue 'p;
                }
                entry_val = Some(v);
                got = true;
            }
            if !got {
                continue 'p;
            }
        }
        let Some(v0) = entry_val else { continue 'p };
        let (base, off0) = base_plus_off(func, cfg, v0, 4);
        // `base` must be defined outside the loop and dominate `h`.
        let def_b = match func.dfg.value_def(base) {
            cranelift_codegen::ir::ValueDef::Param(pb, _) => pb,
            cranelift_codegen::ir::ValueDef::Result(ii, _) => match func.layout.inst_block(ii) {
                Some(pb) => pb,
                None => continue 'p,
            },
            _ => continue 'p,
        };
        if inset.contains(&def_b) || !dt.block_dominates(def_b, h) {
            continue 'p;
        }
        let mut step: Option<i64> = None;
        let mut ok = true;
        for &bi in backs {
            let mut got = false;
            for bc in func.dfg.insts[bi].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(pool) != h {
                    continue;
                }
                let Some(BlockArg::Value(a)) = bc.args(pool).nth(pi) else {
                    ok = false;
                    break;
                };
                match rec_expr(func, cfg, h, inset, a, 6) {
                    Some((k, s)) if k == pi && s > 0 && step.is_none_or(|x| x == s) => {
                        step = Some(s);
                        got = true;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            ok &= got;
        }
        if ok && let Some(s) = step {
            rel_ivs.push((pi, base, off0, s));
        }
    }
    if rel_ivs.is_empty() {
        return None;
    }
    for &b in blocks {
        if !latches.iter().all(|&l| dt.block_dominates(b, l)) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks: dests, .. } = func.dfg.insts[t] else { continue };
        let in0 = inset.contains(&dests[0].block(pool));
        let in1 = inset.contains(&dests[1].block(pool));
        if in0 == in1 {
            continue;
        }
        let Some(ci) = crate::jumpthread::cond_icmp(func, arg) else { continue };
        let InstructionData::IntCompare { args, cond, .. } = func.dfg.insts[ci] else { continue };
        if !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
            continue;
        }
        let w = func.dfg.value_type(args[0]).bits();
        let max_u = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
        // `cont` is the index (0 or 1) that stays in the loop.
        let cont = if in0 { 0 } else { 1 };
        // On `eq`: true exits (so `in0` must be false).
        // On `ne`: true continues (so `in0` must be true).
        let ok_dir = (cond == IntCC::Equal && !in0) || (cond == IntCC::NotEqual && in0);
        if !ok_dir {
            continue;
        }
        for (a, bound) in [(args[0], args[1]), (args[1], args[0])] {
            let Some((k, d)) = rec_expr(func, cfg, h, inset, a, 6) else { continue };
            let Some(&(_, base, off0, s)) = rel_ivs.iter().find(|&&(pi, _, _, _)| pi == k) else {
                continue;
            };
            let (bb, off1) = base_plus_off(func, cfg, bound, 4);
            if bb != base {
                continue;
            }
            let Some(rem) = off1.checked_sub(off0).and_then(|x| x.checked_sub(d)) else {
                continue;
            };
            if rem < 0 || (rem as u64) >= max_u || rem % s != 0 {
                continue;
            }
            let visits = (rem / s) + 1;
            if (2..=MAX_ITERS as i64).contains(&visits) {
                return Some((visits as usize, rel_ivs, b, cont));
            }
        }
    }
    None
}

/// [`rec_expr`], also through `isub x, k` (a down-counting length).
fn rec_expr_sub(
    func: &Function,
    cfg: &ControlFlowGraph,
    h: Block,
    inset: &FxHashSet<Block>,
    v: Value,
) -> Option<(usize, i64)> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(i) = func.dfg.value_def(v).inst()
        && let InstructionData::Binary { opcode: Opcode::Isub, args } = func.dfg.insts[i]
        && let Some(k) = iconst(func, args[1])
    {
        let (pi, d) = rec_expr(func, cfg, h, inset, args[0], 6)?;
        return Some((pi, d.checked_sub(k)?));
    }
    rec_expr(func, cfg, h, inset, v, 6)
}

/// Header visits of a loop whose trip count a dominating fact bounds
/// (`PLIRON_BUNROLL_UB`): see the module comment. Bail-outs only lose
/// the unroll; the original loop stays as the tail either way.
#[allow(clippy::too_many_arguments)]
fn fact_iters(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    ef: &FxHashMap<Block, crate::jumpthread::Cmp>,
    h: Block,
    blocks: &[Block],
    inset: &FxHashSet<Block>,
    entries: &[Inst],
    backs: &[Inst],
) -> Option<(usize, Block, usize)> {
    let pool = &func.dfg.value_lists;
    let nparams = func.dfg.num_block_params(h);
    // Params stepped by -1 on every back edge: index -> entry values.
    let mut down: FxHashMap<usize, Vec<(Inst, Value)>> = FxHashMap::default();
    'p: for pi in 0..nparams {
        for &bi in backs {
            for bc in func.dfg.insts[bi].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(pool) != h {
                    continue;
                }
                let Some(BlockArg::Value(a)) = bc.args(pool).nth(pi) else { continue 'p };
                if rec_expr_sub(func, cfg, h, inset, a) != Some((pi, -1)) {
                    continue 'p;
                }
            }
        }
        let mut ev = Vec::new();
        for &ei in entries {
            for bc in func.dfg.insts[ei].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(pool) != h {
                    continue;
                }
                let Some(BlockArg::Value(a)) = bc.args(pool).nth(pi) else { continue 'p };
                ev.push((ei, func.dfg.resolve_aliases(a)));
            }
        }
        if !ev.is_empty() {
            down.insert(pi, ev);
        }
    }
    if down.is_empty() {
        return None;
    }
    let latches: Vec<Block> = backs.iter().filter_map(|&bi| func.layout.inst_block(bi)).collect();
    let mut best: Option<(usize, Block, usize)> = None;
    for &b in blocks {
        // Run every trip: the test's block dominates every latch.
        if !latches.iter().all(|&l| dt.block_dominates(b, l)) {
            continue;
        }
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, blocks: dests, .. } = func.dfg.insts[t] else { continue };
        let in0 = inset.contains(&dests[0].block(pool));
        let in1 = inset.contains(&dests[1].block(pool));
        if in0 == in1 {
            continue;
        }
        let Some(ci) = crate::jumpthread::cond_icmp(func, arg) else { continue };
        if func.dfg.resolve_aliases(arg) != func.dfg.first_result(ci) {
            continue;
        }
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else { continue };
        // `x cc c` meaning "continue".
        let (mut cc, x, c) = if let Some(c) = iconst(func, args[1]) {
            (cond, args[0], c)
        } else if let Some(c) = iconst(func, args[0]) {
            (cond.swap_args(), args[1], c)
        } else {
            continue;
        };
        if !in0 {
            cc = cc.complement();
        }
        // Continue iff x >= lo (unsigned), lo >= 1: x steps by -1 and
        // cannot wrap before the test fails.
        let lo = match cc {
            IntCC::UnsignedGreaterThanOrEqual if c >= 1 => c,
            IntCC::UnsignedGreaterThan if c >= 0 => c + 1,
            IntCC::NotEqual if c == 0 => 1,
            _ => continue,
        };
        let Some((pi, off)) = rec_expr_sub(func, cfg, h, inset, x) else { continue };
        // `x = n + off` with `off >= 0`: `x` is `n0 + off - t` exactly
        // while it continues (a negative offset can wrap `x` above `lo`
        // on the first trip).
        if off < 0 {
            continue;
        }
        let Some(ev) = down.get(&pi) else { continue };
        // Every entry value `n0 ule U`: from the entry branch or a
        // dominating one.
        let mut ub: Option<i64> = None;
        for &(ei, e) in ev {
            let eb = func.layout.inst_block(ei)?;
            let mut facts = crate::jumpthread::facts_at(dt, ef, eb);
            if let InstructionData::Brif { arg, blocks: bl, .. } = func.dfg.insts[ei]
                && bl[0].block(pool) != bl[1].block(pool)
                && let Some(i) = crate::jumpthread::cond_icmp(func, arg)
                && let Some(mut f) = crate::jumpthread::norm_icmp(func, i)
            {
                if bl[1].block(pool) == h {
                    f.0 = f.0.complement();
                }
                facts.push(f);
            }
            let mut u: Option<i64> = None;
            for (fc, fx, fy) in facts {
                let (fx, fy) = (func.dfg.resolve_aliases(fx), func.dfg.resolve_aliases(fy));
                let k = match fc {
                    IntCC::UnsignedLessThan if fx == e => iconst(func, fy).map(|k| k - 1),
                    IntCC::UnsignedLessThanOrEqual if fx == e => iconst(func, fy),
                    IntCC::UnsignedGreaterThan if fy == e => iconst(func, fx).map(|k| k - 1),
                    IntCC::UnsignedGreaterThanOrEqual if fy == e => iconst(func, fx),
                    _ => None,
                };
                if let Some(k) = k
                    && k >= 0
                    && u.is_none_or(|v| k < v)
                {
                    u = Some(k);
                }
            }
            let u = u?;
            ub = Some(ub.map_or(u, |v| v.max(u)));
        }
        let ub = ub?;
        // x = n + off at trip t is n0 + off - t; it continues while
        // >= lo, so at most n0 + off - lo + 1 trips, and one header
        // visit more.
        let trips = ub.checked_add(off)?.checked_sub(lo)?.checked_add(1)?.max(0);
        let visits = (trips + 1) as usize;
        if (2..=MAX_ITERS).contains(&visits) && best.is_none_or(|v| visits < v.0) {
            best = Some((visits, b, if in0 { 0 } else { 1 }));
        }
    }
    best
}

fn detect(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    ef: &mut Option<FxHashMap<Block, crate::jumpthread::Cmp>>,
) -> Option<Plan> {
    let h = la.loop_header(lp);
    if !dt.is_reachable(h) {
        return None;
    }
    let dbg = |why: &str| {
        tracing::debug!(target: "pliron::bunroll", "{} block{}: {why}", func.name, h.as_u32())
    };
    // Loop blocks = blocks whose *innermost* loop is `lp` (no nested).
    // Bail on nested loops: blocks in a child loop aren't cloned but
    // outer uses of their values would leak original defs into clones.
    let late = LATE.with(|c| c.get());
    if late.is_none()
        && func
            .layout
            .blocks()
            .any(|b| la.is_in_loop(b, lp) && la.innermost_loop(b) != Some(lp))
    {
        dbg("nested");
        return None;
    }
    let mut blocks: Vec<Block> = func
        .layout
        .blocks()
        .filter(|&b| if late.is_some() { la.is_in_loop(b, lp) } else { la.innermost_loop(b) == Some(lp) })
        .collect();
    let max_blocks = late.map_or(MAX_BLOCKS, |(_, b)| b);
    if blocks.len() > max_blocks || !blocks.contains(&h) {
        dbg("blocks");
        return None;
    }
    blocks.retain(|&b| b != h);
    blocks.insert(0, h);
    let inset: FxHashSet<Block> = blocks.iter().copied().collect();
    // Only Jump/Brif terminators inside — br_table clones would keep
    // pointing at original blocks.
    for &b in &blocks {
        if let Some(t) = func.layout.last_inst(b) {
            if !matches!(
                func.dfg.insts[t],
                InstructionData::Jump { .. } | InstructionData::Brif { .. }
            ) {
                dbg("term");
                return None;
            }
        }
    }
    // Body size cap.
    let body: usize = blocks
        .iter()
        .map(|&b| func.layout.block_insts(b).count().saturating_sub(1))
        .sum();
    if body > max_body() {
        dbg("body");
        return None;
    }
    let params = func.dfg.block_params(h).to_vec();
    // Split h's preds: entries (outside) vs back-edges (inside).
    let mut entries: Vec<Inst> = Vec::new();
    let mut backs: Vec<Inst> = Vec::new();
    for p in cfg.pred_iter(h) {
        let src = func.dfg.insts[p.inst];
        // Bail on indirect/exception edges: keeps the retarget simple.
        if !matches!(src, InstructionData::Jump { .. } | InstructionData::Brif { .. }) {
            dbg("pred-term");
            return None;
        }
        if inset.contains(&p.block) {
            backs.push(p.inst);
        } else {
            entries.push(p.inst);
        }
    }
    if entries.is_empty() || backs.is_empty() {
        dbg("edges");
        return None;
    }
    // IV: a header param = `param + s` on every back-edge, constant on
    // every entry edge, with s a positive constant.
    // Per-param recurrence: entry arg must be a constant agreed by all
    // entry edges, and every back-edge's arg must resolve — through
    // relay latch params — to `h[k] + d`.
    let mut recs: Vec<Option<(i64, usize, i64)>> = Vec::new(); // (v0, k, d)
    'ivs: for (pi, _) in params.iter().enumerate() {
        let mut v0 = None;
        for &ei in &entries {
            let mut got = false;
            for bc in func.dfg.insts[ei].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(&func.dfg.value_lists) != h {
                    continue;
                }
                let a = bc.args(&func.dfg.value_lists).nth(pi);
                if let Some(BlockArg::Value(v)) = a {
                    if let Some(c) = iconst(func, v) {
                        if v0.is_none_or(|x| x == c) {
                            v0 = Some(c);
                            got = true;
                        }
                    }
                }
            }
            if !got {
                recs.push(None);
                continue 'ivs;
            }
        }
        let mut rec = None;
        let mut ok = true;
        for &bi in &backs {
            let mut got = false;
            for bc in func.dfg.insts[bi].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(&func.dfg.value_lists) != h {
                    continue;
                }
                if let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(pi) {
                    if let Some(e) = rec_expr(func, cfg, h, &inset, a, 6) {
                        if rec.is_none_or(|r| r == e) {
                            rec = Some(e);
                            got = true;
                        }
                    }
                }
            }
            ok &= got;
        }
        recs.push(if ok { rec.map(|(k, d)| (v0.unwrap(), k, d)) } else { None });
    }
    // Direct IVs first: `next_j = cur_j + s`, s > 0.
    let mut ivs: Vec<(usize, i64, i64)> = Vec::new();
    for (pi, r) in recs.iter().enumerate() {
        if let Some((v0, k, s)) = r {
            if *k == pi && *s > 0 {
                ivs.push((pi, *v0, *s));
            }
        }
    }
    // Delayed copies: `next_j = cur_k + d` — param_j_i = IV_k_{i-1} + d,
    // valid only when the entry value matches v0_k - s_k + d.
    for (pi, r) in recs.iter().enumerate() {
        let Some((v0, k, d)) = r else { continue };
        if *k == pi || ivs.iter().any(|&(i, _, _)| i == pi) {
            continue;
        }
        if let Some(&(_, vk, sk)) = ivs.iter().find(|&&(i, _, _)| i == *k) {
            if vk - sk + d == *v0 {
                ivs.push((pi, *v0, sk));
            }
        }
    }
    let ub_on = late.is_none() && pliron_cfg::env_is("PLIRON_BUNROLL_UB", "1");
    let rel_on = late.is_none() && pliron_cfg::env_is("PLIRON_BUNROLL_REL", "1");
    if ivs.is_empty() && !ub_on && !rel_on {
        dbg("iv");
        return None;
    }
    // Bound: an in-loop brif on `icmp cc affine(iv), K` (const small),
    // one target inside the loop, one out — the bound test. Emit K
    // copies; the tail covers any shape that iterates further.
    let mut iters = None;
    for &b in &blocks {
        // An inner loop's test is not this loop's bound.
        if la.innermost_loop(b) != Some(lp) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare { args, cond, .. } = func.dfg.insts[i] else {
                continue;
            };
            if !matches!(cond, IntCC::UnsignedLessThan | IntCC::UnsignedGreaterThan | IntCC::UnsignedLessThanOrEqual | IntCC::UnsignedGreaterThanOrEqual | IntCC::Equal | IntCC::NotEqual) {
                continue;
            }
            // `iv(+d)` side vs a small constant — the iv may reach the
            // test through a relay latch param, so use `rec_expr`.
            let mut bound = None;
            // (iv param, offset, iv on the left) of the bound test.
            let mut side = None;
            for (left, (a, c)) in [(true, (args[0], args[1])), (false, (args[1], args[0]))] {
                if let Some((k, d)) = rec_expr(func, cfg, h, &inset, a, 6) {
                    if ivs.iter().any(|&(pi, _, _)| pi == k) {
                        if let Some(kb) = iconst(func, c) {
                            bound = Some(kb);
                            side = Some((k, d, left));
                        }
                    }
                }
            }
            let Some(k) = bound else {
                continue;
            };
            if late.is_none() && !(2..=MAX_ITERS as i64).contains(&k) {
                continue;
            }
            // Its user brif must split in-loop/out-of-loop.
            let t = func.layout.last_inst(b)?;
            let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else {
                continue;
            };
            if func.dfg.resolve_aliases(arg) != func.dfg.resolve_aliases(func.dfg.inst_results(i).first().copied()?) {
                continue;
            }
            let dests = func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            let [d0, d1] = dests[..] else {
                continue;
            };
            let in0 = inset.contains(&d0.block(&func.dfg.value_lists));
            let in1 = inset.contains(&d1.block(&func.dfg.value_lists));
            if in0 == in1 {
                continue;
            }
            if late.is_some() {
                // The trips the test allows from the IV's start, plus the
                // copy whose test leaves (so the last copy never continues
                // into the tail, and the tail folds away). `p <= q` with
                // `q` a copy's constant is `q + 1` trips, where the `K`
                // copies of the plain rule left one trip to the tail.
                let Some((pk, d, left)) = side else { continue };
                let Some(&(_, v0, st)) = ivs.iter().find(|&&(pi, _, _)| pi == pk) else { continue };
                let w = func.dfg.value_type(args[0]).bits();
                let mut n = 0usize;
                while n <= MAX_ITERS {
                    let x = v0 + d + n as i64 * st;
                    let (l, r) = if left { (x, k) } else { (k, x) };
                    let c = icmp_const(cond, l, r, w);
                    let cont = if c { in0 } else { in1 };
                    if !cont {
                        break;
                    }
                    n += 1;
                }
                if n > MAX_ITERS {
                    continue;
                }
                iters = Some(n + 1);
                continue;
            }
            iters = Some(k as usize);
        }
    }
    let mut last_exit = None;
    let mut rel_ivs: Vec<(usize, Value, i64, i64)> = Vec::new();
    let mut mid_cont = None;
    let iters = match iters {
        Some(n) if !ivs.is_empty() => n,
        _ if rel_on => {
            if let Some((n, rivs, tb, cont)) = rel_plan(func, cfg, dt, h, &blocks, &inset, &entries, &backs) {
                dbg(&format!("rel bound iters={n}"));
                rel_ivs = rivs;
                last_exit = Some((tb, cont));
                mid_cont = Some((tb, cont));
                n
            } else if ub_on {
                let ef = ef.get_or_insert_with(|| crate::jumpthread::edge_facts(func, cfg));
                match fact_iters(func, cfg, dt, ef, h, &blocks, &inset, &entries, &backs) {
                    Some((n, tb, cont)) => {
                        dbg(&format!("fact bound iters={n}"));
                        last_exit = Some((tb, cont));
                        n
                    }
                    None => {
                        dbg("bound");
                        return None;
                    }
                }
            } else {
                dbg("bound");
                return None;
            }
        }
        _ if ub_on => {
            let ef = ef.get_or_insert_with(|| crate::jumpthread::edge_facts(func, cfg));
            match fact_iters(func, cfg, dt, ef, h, &blocks, &inset, &entries, &backs) {
                Some((n, tb, cont)) => {
                    dbg(&format!("fact bound iters={n}"));
                    last_exit = Some((tb, cont));
                    n
                }
                None => {
                    dbg("bound");
                    return None;
                }
            }
        }
        _ => {
            dbg("bound");
            return None;
        }
    };
    // LCSSA cone: cloned exits must not reach a block that references a
    // loop-defined value outside an edge arg — clone paths aren't
    // dominated by the original header, so a free-var use (postcard's
    // `v588 -> v544` alias into the serialize loop's merge) would lose
    // its def. Free uses are repaired by threading the value through
    // the exit edges as params of the cone blocks (`repair`/`apply`
    // below); a block whose free use can't be supplied that way (a pred
    // outside the loop and outside the cone) keeps the loop ineligible.
    let mut repair: Vec<(Block, Vec<Value>)> = Vec::new();
    let mut repair_edges: Vec<(Inst, Block)> = Vec::new();
    {
        let mut wl: Vec<Block> = Vec::new();
        let mut seen: FxHashSet<Block> = FxHashSet::default();
        for &b in &blocks {
            let Some(t) = func.layout.last_inst(b) else {
                continue;
            };
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let tb = bc.block(&func.dfg.value_lists);
                if !inset.contains(&tb) && seen.insert(tb) {
                    wl.push(tb);
                }
            }
        }
        let mut budget = 64;
        let leaks = |func: &Function, v: Value| -> bool {
            let v = func.dfg.resolve_aliases(v);
            match func.dfg.value_def(v) {
                cranelift_codegen::ir::ValueDef::Param(pb, _) => inset.contains(&pb),
                cranelift_codegen::ir::ValueDef::Result(ii, _) => {
                    func.layout.inst_block(ii).is_some_and(|pb| inset.contains(&pb))
                }
                _ => false,
            }
        };
        // Direct free uses of in-loop values per non-loop block — one
        // whole-function scan. Only blocks that can reach one of these
        // along non-loop edges can need repair params, so the forward
        // walk below prunes to that set instead of charging the budget
        // for everything reachable downstream of the loop.
        let mut uses: FxHashMap<Block, FxHashSet<Value>> = FxHashMap::default();
        for b in func.layout.blocks() {
            if inset.contains(&b) {
                continue;
            }
            for i in func.layout.block_insts(b) {
                for &a in func.dfg.inst_args(i) {
                    if leaks(func, a) {
                        uses.entry(b).or_default().insert(func.dfg.resolve_aliases(a));
                    }
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            if leaks(func, v) {
                                uses.entry(b)
                                    .or_default()
                                    .insert(func.dfg.resolve_aliases(v));
                            }
                        }
                    }
                }
            }
        }
        // Backward reachability to `uses` blocks through non-loop blocks.
        let mut reach_need: FxHashSet<Block> = uses.keys().copied().collect();
        {
            let mut w: Vec<Block> = reach_need.iter().copied().collect();
            while let Some(x) = w.pop() {
                for p in cfg.pred_iter(x) {
                    if !inset.contains(&p.block) && reach_need.insert(p.block) {
                        w.push(p.block);
                    }
                }
            }
        }
        // Walk the cone, gathering each block's direct free uses of
        // in-loop values (inst args and its terminator's edge args).
        let mut cone: Vec<Block> = Vec::new();
        let mut need: FxHashMap<Block, FxHashSet<Value>> = FxHashMap::default();
        let mut succs: FxHashMap<Block, Vec<Block>> = FxHashMap::default();
        while let Some(x) = wl.pop() {
            if !reach_need.contains(&x) {
                continue;
            }
            if budget == 0 {
                dbg("cone-budget");
                return None;
            }
            budget -= 1;
            cone.push(x);
            if let Some(us) = uses.get(&x) {
                need.entry(x).or_default().extend(us.iter().copied());
            }
            let mut xsuccs = Vec::new();
            if let Some(t) = func.layout.last_inst(x) {
                for bc in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    let tb = bc.block(&func.dfg.value_lists);
                    if !inset.contains(&tb) {
                        xsuccs.push(tb);
                        if seen.insert(tb) {
                            wl.push(tb);
                        }
                    }
                }
            }
            succs.insert(x, xsuccs);
        }
        // A block's params must cover the needs of its cone successors
        // too — it forwards their values on its out edges.
        let mut changed = true;
        while changed {
            changed = false;
            for &x in &cone {
                let extra: Vec<Value> = succs[&x]
                    .iter()
                    .flat_map(|y| need.get(y).into_iter().flatten().copied())
                    .collect();
                let e = need.entry(x).or_default();
                let before = e.len();
                e.extend(extra);
                changed |= e.len() != before;
            }
        }
        // Every pred of a needy block must be able to supply the values:
        // in-loop preds pass the original value (it dominates the edge,
        // else the cone-block use would already be undominated), cone
        // preds forward their own param for it.
        for (&x, ns) in &need {
            if ns.is_empty() {
                continue;
            }
            let mut dedup: FxHashSet<(Inst, Block)> = FxHashSet::default();
            for p in cfg.pred_iter(x) {
                if inset.contains(&p.block) || seen.contains(&p.block) {
                    if dedup.insert((p.inst, x)) {
                        repair_edges.push((p.inst, x));
                    }
                } else {
                    dbg("leak-pred");
                    return None;
                }
            }
        }
        for &x in &cone {
            let Some(n) = need.get(&x) else { continue };
            if n.is_empty() {
                continue;
            }
            let mut ns: Vec<Value> = n.iter().copied().collect();
            ns.sort_by_key(|v| v.as_u32());
            repair.push((x, ns));
        }
    }
    // A late round caps the copies' total, not only one body: its loops
    // are bigger (`max_body` is the whole budget there).
    if late.is_some() && body.saturating_mul(iters) > max_body() {
        dbg("late total");
        return None;
    }
    dbg(&format!("plan iters={iters}"));
    Some(Plan {
        h,
        blocks,
        ivs,
        iters,
        entries,
        repair,
        repair_edges,
        last_exit,
        rel_ivs,
        mid_cont,
    })
}

/// Retarget every `target == from` BlockCall inside inst `i` to `to`
/// (args unchanged).
fn retarget(func: &mut Function, i: Inst, from: Block, to: Block) {
    let data = func.dfg.insts[i];
    let fix = |func: &mut Function, bc: BlockCall| -> BlockCall {
        if bc.block(&func.dfg.value_lists) == from {
            let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            BlockCall::new(to, args.iter().copied(), &mut func.dfg.value_lists)
        } else {
            bc
        }
    };
    match data {
        InstructionData::Jump { opcode, destination } => {
            let d = fix(func, destination);
            func.dfg.insts[i] = InstructionData::Jump { opcode, destination: d };
        }
        InstructionData::Brif { opcode, arg, blocks } => {
            let t = fix(func, blocks[0]);
            let e = fix(func, blocks[1]);
            func.dfg.insts[i] = InstructionData::Brif { opcode, arg, blocks: [t, e] };
        }
        _ => {}
    }
}

fn apply(func: &mut Function, plan: &Plan) {
    let iters = plan.iters;
    // Clone blocks/insts per copy. cmap[i][b] = copy i's clone of b.
    let mut cmap: Vec<FxHashMap<Block, Block>> = Vec::new();
    for i in 0..iters {
        let mut bmap: FxHashMap<Block, Block> = FxHashMap::default();
        for &b in &plan.blocks {
            let nb = func.dfg.make_block();
            func.layout.insert_block(nb, plan.blocks.last().copied().unwrap_or(plan.h));
            bmap.insert(b, nb);
        }
        let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
        let mut cloned: Vec<Inst> = Vec::new();
        for &b in &plan.blocks {
            let nb = bmap[&b];
            for (pi, &pv) in func.dfg.block_params(b).to_vec().iter().enumerate() {
                let ty = func.dfg.value_type(pv);
                let nv = func.dfg.append_block_param(nb, ty);
                if !(b == plan.h
                    && (plan.ivs.iter().any(|&(j, _, _)| j == pi)
                        || plan.rel_ivs.iter().any(|&(j, _, _, _)| j == pi)))
                {
                    vmap.insert(pv, nv);
                }
            }
            if b == plan.h {
                // Each IV is constant in this copy — an iconst replaces
                // the (still-present, unused) param slot.
                for &(pi, v0, s) in &plan.ivs {
                    let ty = func.dfg.value_type(func.dfg.block_params(b)[pi]);
                    let data = InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm: cranelift_codegen::ir::immediates::Imm64::new(v0 + i as i64 * s),
                    };
                    let ci = func.dfg.make_inst(data);
                    func.dfg.make_inst_results(ci, ty);
                    func.layout.append_inst(ci, nb);
                    let cv = func.dfg.first_result(ci);
                    vmap.insert(func.dfg.block_params(b)[pi], cv);
                }
                for &(pi, base, off0, s) in &plan.rel_ivs {
                    let ty = func.dfg.value_type(func.dfg.block_params(b)[pi]);
                    let off = off0 + i as i64 * s;
                    let val = if off == 0 {
                        base
                    } else {
                        let ci = func.dfg.make_inst(InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm: cranelift_codegen::ir::immediates::Imm64::new(off),
                        });
                        func.dfg.make_inst_results(ci, ty);
                        func.layout.append_inst(ci, nb);
                        let cv = func.dfg.first_result(ci);
                        let ai = func.dfg.make_inst(InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: [base, cv],
                        });
                        func.dfg.make_inst_results(ai, ty);
                        func.layout.append_inst(ai, nb);
                        func.dfg.first_result(ai)
                    };
                    vmap.insert(func.dfg.block_params(b)[pi], val);
                }
            }
            for ii in func.layout.block_insts(b).collect::<Vec<_>>() {
                let src = func.dfg.insts[ii];
                let data = {
                    let mut m = Vm {
                        func,
                        vmap: &vmap,
                        bmap: &bmap,
                    };
                    src.map(&mut m)
                };
                let ni = func.dfg.make_inst(data);
                let ctv = func.dfg.ctrl_typevar(ii);
                func.set_srcloc(ni, func.srcloc(ii));
                func.dfg.make_inst_results(ni, ctv);
                func.layout.append_inst(ni, nb);
                cloned.push(ni);
                for (&o, &nv) in func
                    .dfg
                    .inst_results(ii)
                    .iter()
                    .zip(func.dfg.inst_results(ni).iter())
                {
                    vmap.insert(func.dfg.resolve_aliases(o), nv);
                }
            }
        }
        // `plan.blocks` is not in dominance order: a latch laid out
        // ahead of the body it follows was cloned before the body's
        // values had copies, so its back-edge arguments kept naming
        // the original loop (rapier2d's `smallest_abs_diff_between_angles
        // ::<WideF32x4>`: `brif c, h(i, v512, v513)` with `v512`/`v513`
        // loads of the body). Now that every def of this copy is in
        // `vmap`, map what the first pass could not.
        for &ni in &cloned {
            let mut rmap: FxHashMap<Value, Value> = FxHashMap::default();
            for v in func.dfg.inst_values(ni) {
                let r = func.dfg.resolve_aliases(v);
                if let Some(&nv) = vmap.get(&r) {
                    rmap.insert(v, nv);
                }
            }
            if !rmap.is_empty() {
                func.dfg.map_inst_values(ni, |v| rmap.get(&v).copied().unwrap_or(v));
            }
        }
        cmap.push(bmap);
    }
    // Back-edges: copy i's edges to cmap[i][h] → next copy's h (or the
    // original h for the last copy — the post-bound tail).
    for i in 0..iters {
        let next = if i + 1 < iters { cmap[i + 1][&plan.h] } else { plan.h };
        for &b in &plan.blocks {
            let nb = cmap[i][&b];
            for ii in func.layout.block_insts(nb).collect::<Vec<_>>() {
                retarget(func, ii, cmap[i][&plan.h], next);
            }
        }
    }
    // Relative-IV copies `0..iters-1` cannot hit the exit test: fold to
    // jump to the continuing copy.
    if let Some((tb, cont)) = plan.mid_cont {
        for i in 0..iters.saturating_sub(1) {
            let nb = cmap[i][&tb];
            if let Some(t) = func.layout.last_inst(nb)
                && let InstructionData::Brif { blocks, .. } = func.dfg.insts[t]
            {
                func.dfg.insts[t] = InstructionData::Jump { opcode: Opcode::Jump, destination: blocks[cont] };
            }
        }
    }
    // The last copy's counted test cannot continue: it leaves.
    if let Some((tb, cont)) = plan.last_exit {
        let nb = cmap[iters - 1][&tb];
        if let Some(t) = func.layout.last_inst(nb)
            && let InstructionData::Brif { blocks, .. } = func.dfg.insts[t]
        {
            func.dfg.insts[t] = InstructionData::Jump { opcode: Opcode::Jump, destination: blocks[1 - cont] };
        }
    }
    // Entry edges: out-of-loop preds of h now enter copy 0's header.
    for &ei in &plan.entries {
        retarget(func, ei, plan.h, cmap[0][&plan.h]);
    }
}

pub fn run(func: &mut Function, an: &mut crate::pipeline::Analysis) -> usize {
    if !pliron_cfg::env_is("PLIRON_BUNROLL", "1") {
        return 0;
    }
    run_inner(func, an)
}

/// Late round for `PLIRON_BUNROLL_REL=1`: runs after `looprot`/bounds-check
/// elimination so rotated byte-scan loops (`block231`/`block530`) unroll
/// with zero calls and feed directly into `loadfwd2`.
pub fn run_rel(func: &mut Function, an: &mut crate::pipeline::Analysis) -> usize {
    if !pliron_cfg::env_is("PLIRON_BUNROLL_REL", "1") {
        return 0;
    }
    let mut plans = Vec::new();
    {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        let mut taken: FxHashSet<Block> = FxHashSet::default();
        let mut ef = None;
        for lp in la.loops() {
            if let Some(p) = detect(func, cfg, dt, la, lp, &mut ef)
                && !p.rel_ivs.is_empty()
                && !p.blocks.iter().any(|b| taken.contains(b))
            {
                taken.extend(p.blocks.iter().copied());
                plans.push(p);
            }
        }
    }
    let n = plans.len();
    for p in plans {
        repair(func, &p);
        apply(func, &p);
    }
    n
}

fn run_inner(func: &mut Function, an: &mut crate::pipeline::Analysis) -> usize {
    let mut plans = Vec::new();
    {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        tracing::debug!(target: "pliron::bunroll", "run {}: {} loops", func.name, la.loops().count());
        // Late rounds take nested loops, so a plan's blocks can hold
        // another plan's: applying one would leave the other's block list
        // stale. Keep the plans disjoint (the first one in loop order
        // wins; the next round sees the rest).
        let mut taken: FxHashSet<Block> = FxHashSet::default();
        let mut ef = None;
        for lp in la.loops().take(16) {
            if let Some(p) = detect(func, cfg, dt, la, lp, &mut ef) {
                if p.blocks.iter().any(|b| taken.contains(b)) {
                    continue;
                }
                taken.extend(p.blocks.iter().copied());
                plans.push(p);
            }
        }
    }
    let n = plans.len();
    for p in plans {
        repair(func, &p);
        apply(func, &p);
    }
    n
}

/// Thread each exit-cone block's needed in-loop values through as new
/// block params, fed by the exit edges — the LCSSA form `detect`
/// planned. In-loop preds pass the original value; cone preds pass
/// their own param for it.
fn repair(func: &mut Function, plan: &Plan) {
    if plan.repair.is_empty() {
        return;
    }
    let inset: FxHashSet<Block> = plan.blocks.iter().copied().collect();
    // param_of[(x, v)] — the param appended to cone block `x` for in-loop
    // value `v`.
    let mut pof: FxHashMap<(Block, Value), Value> = FxHashMap::default();
    for (x, vs) in &plan.repair {
        for &v in vs {
            let ty = func.dfg.value_type(v);
            let nv = func.dfg.append_block_param(*x, ty);
            pof.insert((*x, v), nv);
        }
    }
    // Rewrite the free uses inside each cone block to its params —
    // inst args and edge args alike (an edge arg is a use at the end of
    // the block, so the param spelling is valid there too). Raw values
    // must be captured first: `map_inst_values`'s callback cannot
    // re-enter `dfg.resolve_aliases`.
    for (x, vs) in &plan.repair {
        let targets: FxHashSet<Value> = vs.iter().copied().collect();
        let mut rmap: FxHashMap<Value, Value> = FxHashMap::default();
        for i in func.layout.block_insts(*x) {
            for v in func.dfg.inst_values(i) {
                let r = func.dfg.resolve_aliases(v);
                if targets.contains(&r) {
                    rmap.insert(v, r);
                }
            }
        }
        for i in func.layout.block_insts(*x).collect::<Vec<_>>() {
            func.dfg.map_inst_values(i, |v| match rmap.get(&v) {
                Some(&r) => pof[&(*x, r)],
                None => v,
            });
        }
    }
    // Append the args on every pred edge into a repaired block.
    let mut blocks_of: FxHashMap<Inst, Block> = FxHashMap::default();
    for &(t, _) in &plan.repair_edges {
        blocks_of.insert(t, func.layout.inst_block(t).unwrap());
    }
    let dfg = &mut func.dfg;
    for &(t, x) in &plan.repair_edges {
        let src = blocks_of[&t];
        let vs = &plan.repair.iter().find(|(b, _)| *b == x).unwrap().1;
        for bc in dfg.insts[t]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
        {
            if bc.block(&dfg.value_lists) != x {
                continue;
            }
            for &v in vs {
                let a = if inset.contains(&src) {
                    v
                } else {
                    pof[&(src, v)]
                };
                bc.append_argument(BlockArg::Value(a), &mut dfg.value_lists);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_reader::parse_functions;

    #[test]
    fn rec_expr_checked_add_overflow_returns_none() {
        // Two chained adds summing past `i64::MAX` (and below `i64::MIN`) must
        // bail out cleanly instead of panicking in `rec_expr_flat`/`rec_expr_cyc`.
        for (c1, c2) in [
            ("0x7fff_ffff_ffff_ffff", "1"),
            ("-0x8000_0000_0000_0000", "-1"),
        ] {
            let src = format!(
                "\
function %f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    jump block1(v0)

block1(v2: i64):
    v3 = iconst.i64 {c1}
    v4 = iadd v2, v3
    v5 = iconst.i64 {c2}
    v6 = iadd v4, v5
    v7 = icmp eq v6, v1
    brif v7, block2, block1(v6)

block2:
    return v6
}}"
            );
            let f = parse_functions(&src).unwrap().remove(0);
            let cfg = ControlFlowGraph::with_function(&f);
            let h = f.layout.blocks().nth(1).unwrap();
            let mut inset = FxHashSet::default();
            inset.insert(h);
            let v6 = f
                .layout
                .block_insts(h)
                .filter_map(|i| f.dfg.inst_results(i).first().copied())
                .nth(3)
                .unwrap();
            assert_eq!(rec_expr_flat(&f, &cfg, h, &inset, v6, 6), None);
            let mut stack = Vec::new();
            assert!(rec_expr_cyc(&f, &cfg, h, &inset, v6, 16, &mut stack).is_none());
        }
    }
}
