//! `orcmp` (`PLIRON_ORCMP=1`, opt-in): merge a short-circuit chain of
//! compare-branches into one block computing the `bor`/`band` of the
//! compares, so isel can emit a single `cmp; ccmp; …; b.cc` flag chain
//! (the aarch64 `ccmp_br` lowering) instead of a compare plus a
//! conditional branch per test.
//!
//! Compression's scan loops run chains like
//!
//! ```text
//!   block43: c1 = icmp eq key, x1 ; brif c1, block63(args), block45
//!   block45: y2 = load.i32 notrap p+4
//!            c2 = icmp eq key, y2 ; brif c2, block63(args), block47
//!   block47: c3 = icmp eq key2, x1 ; brif c3, block63(args), block48
//!   block48: c4 = icmp eq key2, y2 ; brif c4, block63(args), block49
//! ```
//!
//! — every edge to `block63` carrying identical arguments. A non-match
//! iteration executes 4 cmp + 4 b.eq where LLVM emits
//! `cmp; ccmp; ccmp; ccmp; b.eq`. The merge evaluates the tests
//! unconditionally:
//!
//! ```text
//!   block43: c1 … ; y2 = load … ; c2 … ; c3 … ; c4 …
//!            o = bor (bor (bor c1 c2) c3) c4
//!            brif o, block63(args), block49
//! ```
//!
//! Soundness. Moving the chain blocks' instructions into the head
//! speculates them onto paths where a compare short-circuits, so every
//! hoisted instruction must be safe to execute unconditionally:
//! pure non-trapping arithmetic is always fine; a `notrap` load is
//! fine only when every byte it reads is provably accessible — here
//! by coverage: the byte range must lie inside loads/stores the chain
//! head itself already performs unconditionally, at the same base
//! address (in the scan loop the pair-copy `load.i64`s cover every
//! later field load). `notrap` alone does NOT suffice: it only
//! asserts the access is valid where it originally sits — a payload
//! pointer behind a discriminant test is garbage on the other arms.
//! Coverage is inductive along the chain: a chain block's own
//! accesses, once proven safe, cover later links. No memory state
//! changes: chain blocks may not contain stores or calls, and the
//! head may not contain a call (a call can unmap covered memory
//! before the hoisted access). Values defined in a chain block stay
//! dominated for their outside uses because the chain is single-pred
//! linear: whatever dominated a use inside the chain either dominates
//! the head or moves along with it. Chain blocks must be
//! parameterless (a param's definition would vanish with the block).
//! The transform is type-correct for any compare (`icmp` results are
//! all `i8`) and the backend fuses mixed i32/i64 leaf widths without
//! canonicalization — but the merge is only a win when the backend
//! can fuse, so every compare must be an `icmp` of 32/64-bit ints.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, Value,
    ValueDef,
};
use rustc_hash::FxHashMap;

use crate::pipeline::Analysis;

/// Total compares in one merged chain (the backend leaf cap).
const MAX_CMPS: usize = 8;
/// Non-terminator instructions scanned per chain block.
const MAX_INSTS: usize = 24;
/// Total non-compare instructions speculated across the whole merged
/// chain. The merge is a hit-rate tradeoff: a miss runs cheaper
/// (n cmp/ccmp + 1 branch vs n cmp + n branches) but a hit at an
/// early test pays for work the short-circuit chain skipped — the
/// remaining compares (roughly wash against the saved branches) plus
/// every other hoisted instruction (pure loss). Scan loops over hash
/// chains miss nearly every iteration, so merging wins when the
/// speculated non-compare work is small — a load or two per link.
/// Validation scans (brotli's `is_mostly_utf8`: utf8 continuation
/// algebra per byte, hit-at-test-1 almost always) lose in proportion
/// to what the links speculate, and no static frequency analysis
/// tells the two apart: cap the speculation instead. Measured on
/// rust-compression 2026-11-28: uncapped, the scan-loop wins
/// (HistogramCombine -78k exact) were drowned by the validation-scan
/// losses (+240k utf8, net +776k program-wide); the brotli scan links
/// hoist one load each, so 4 keeps them and refuses the arithmetic-
/// heavy validation chains outright.
const MAX_SPEC: usize = 4;

struct Plan {
    h: Block,
    /// brif slot continuing the chain; the shared target sits in
    /// `1 - cont_slot`. 1 = or-chain (the true edge exits to the
    /// shared target), 0 = and-chain.
    cont_slot: usize,
    /// Compare values in chain order, head first.
    cmps: Vec<Value>,
    /// Chain blocks merged into the head, in chain order.
    blocks: Vec<Block>,
}

/// `i` as a speculatable pure instruction: no memory, no control
/// flow, no trapping, no side effects of any kind.
fn pure_speculatable(func: &Function, i: Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    !op.is_terminator()
        && !op.can_trap()
        && !op.can_load()
        && !op.can_store()
        && !op.is_call()
        && !op.other_side_effects()
}

/// Address decomposition: `(base, byte offset)` with `iadd` constant
/// summands folded in, so field accesses at different immediates off
/// one scan pointer share a coverage key.
fn base_off(func: &Function, v: Value) -> (Value, i64) {
    let mut v = func.dfg.resolve_aliases(v);
    let mut off = 0i64;
    for _ in 0..8 {
        let ValueDef::Result(d, 0) = func.dfg.value_def(v) else {
            break;
        };
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = func.dfg.insts[d]
        else {
            break;
        };
        let (mut konst, mut other) = (None, None);
        for &a in args.iter() {
            let r = func.dfg.resolve_aliases(a);
            let isk = matches!(
                func.dfg.value_def(r),
                ValueDef::Result(k, 0)
                    if matches!(func.dfg.insts[k], InstructionData::UnaryImm { opcode: Opcode::Iconst, .. })
            );
            if isk {
                konst = Some(r);
            } else {
                other = Some(a);
            }
        }
        let (Some(k), Some(a)) = (konst, other) else { break };
        let ValueDef::Result(ki, 0) = func.dfg.value_def(k) else {
            break;
        };
        let InstructionData::UnaryImm { imm, .. } = func.dfg.insts[ki] else {
            break;
        };
        off = off.wrapping_add(imm.bits());
        v = func.dfg.resolve_aliases(a);
    }
    (v, off)
}

/// Byte intervals unconditionally accessed, keyed by base value: the
/// speculation-coverage oracle. Loads and stores both prove
/// accessibility. Interval vec per base kept coalesced on insert.
#[derive(Default)]
struct Cover {
    ivs: FxHashMap<Value, Vec<(i64, i64)>>,
}

impl Cover {
    fn add(&mut self, base: Value, lo: i64, hi: i64) {
        let ivs = self.ivs.entry(base).or_default();
        ivs.push((lo, hi));
        ivs.sort_unstable();
        let mut out: Vec<(i64, i64)> = Vec::with_capacity(ivs.len());
        for &(l, h) in ivs.iter() {
            if let Some(last) = out.last_mut() {
                if l <= last.1 {
                    last.1 = last.1.max(h);
                    continue;
                }
            }
            out.push((l, h));
        }
        *ivs = out;
    }

    fn covers(&self, base: Value, lo: i64, hi: i64) -> bool {
        self.ivs
            .get(&base)
            .is_some_and(|ivs| ivs.iter().any(|&(l, h)| l <= lo && hi <= h))
    }
}

/// One memory access as a coverage entry: `(base, lo, hi)`. Only
/// plain notrap loads and plain stores count — both are accesses that
/// really happen where they sit.
fn access(func: &Function, i: Inst) -> Option<(Value, i64, i64)> {
    match &func.dfg.insts[i] {
        InstructionData::Load { arg, offset, .. } if crate::loadfwd::notrap(func, i) => {
            let ty = func.dfg.value_type(func.dfg.first_result(i));
            let (base, off) = base_off(func, *arg);
            let lo = off.wrapping_add(i64::from(i32::from(*offset)));
            Some((base, lo, lo.wrapping_add(i64::from(ty.bytes()))))
        }
        InstructionData::Store { args, offset, .. } => {
            let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
            let (base, off) = base_off(func, args[1]);
            let lo = off.wrapping_add(i64::from(i32::from(*offset)));
            Some((base, lo, lo.wrapping_add(i64::from(ty.bytes()))))
        }
        _ => None,
    }
}

/// `v` as a chain-fusible compare: an `icmp` of 32/64-bit integer
/// operands (the `ccmp` reg/reg form; the backend fuses any condition
/// code and mixed leaf widths, but nothing narrower).
fn fusible_cmp(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return false;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        args,
        ..
    } = func.dfg.insts[i]
    else {
        return false;
    };
    matches!(
        func.dfg.value_type(func.dfg.resolve_aliases(args[0])).bytes(),
        4 | 8
    )
}

/// The two brif edges as `(block, args)`; equality of both decides
/// whether two edges are the same continuation.
fn edge(func: &Function, bc: BlockCall) -> (Block, Vec<BlockArg>) {
    (
        bc.block(&func.dfg.value_lists),
        bc.args(&func.dfg.value_lists).collect(),
    )
}

/// `b`'s brif terminator as `(cond, edge0, edge1)`.
fn as_brif(func: &Function, b: Block) -> Option<(Value, BlockCall, BlockCall)> {
    let ti = func.layout.last_inst(b)?;
    let InstructionData::Brif {
        arg: cond, blocks, ..
    } = func.dfg.insts[ti]
    else {
        return None;
    };
    Some((cond, blocks[0], blocks[1]))
}

/// Chain-block eligibility: `b` continues the chain from `pred` in
/// the `cont_slot` orientation with the shared edge `shared`. Returns
/// the block's compare value and its two edges on success.
fn chain_link(
    func: &Function,
    cfg: &ControlFlowGraph,
    b: Block,
    pred: Block,
    cont_slot: usize,
    shared: &(Block, Vec<BlockArg>),
    cover: &mut Cover,
    spec: &mut usize,
) -> Option<(Value, BlockCall, BlockCall)> {
    // Linear single-pred chain: `pred` only.
    let mut preds = cfg.pred_iter(b);
    if !(preds.next().is_some_and(|bp| bp.block == pred) && preds.next().is_none()) {
        return None;
    }
    // Params would vanish with the block.
    if !func.dfg.block_params(b).is_empty() {
        return None;
    }
    let (cond, e0, e1) = as_brif(func, b)?;
    if !fusible_cmp(func, cond) {
        return None;
    }
    // Same shared edge on the shared slot, block and args identical.
    if edge(func, if cont_slot == 1 { e0 } else { e1 }) != *shared {
        return None;
    }
    // Every non-terminator instruction must be safe to speculate:
    // pure arithmetic, or a covered notrap load. Induction: the
    // block's own accesses extend the cover once accepted. Anything
    // but the compare itself is speculated work and spends the
    // chain's budget (see MAX_SPEC).
    let cmpi = {
        let c = func.dfg.resolve_aliases(cond);
        match func.dfg.value_def(c) {
            ValueDef::Result(i, 0) => Some(i),
            _ => None,
        }
    };
    let mut adds = Vec::new();
    let mut n = 0;
    for i in func.layout.block_insts(b) {
        if Some(i) == func.layout.last_inst(b) {
            continue;
        }
        n += 1;
        if n > MAX_INSTS {
            return None;
        }
        if Some(i) != cmpi {
            if *spec + 1 > MAX_SPEC {
                return None;
            }
            *spec += 1;
        }
        if pure_speculatable(func, i) {
            continue;
        }
        let op = func.dfg.insts[i].opcode();
        if op == Opcode::Load && crate::loadfwd::notrap(func, i) {
            let (base, lo, hi) = access(func, i)?;
            if !cover.covers(base, lo, hi) {
                return None;
            }
            adds.push((base, lo, hi));
            continue;
        }
        return None;
    }
    for (base, lo, hi) in adds {
        cover.add(base, lo, hi);
    }
    Some((cond, e0, e1))
}

/// `h` as the head of a mergeable compare chain.
fn analyze(func: &Function, cfg: &ControlFlowGraph, h: Block) -> Option<Plan> {
    let (cond, e0, e1) = as_brif(func, h)?;
    if !fusible_cmp(func, cond) {
        return None;
    }
    // The head must not contain a call: coverage would not survive it.
    for i in func.layout.block_insts(h) {
        if func.dfg.insts[i].opcode().is_call() {
            return None;
        }
    }
    // Head coverage: unconditional accesses in the head itself.
    let mut base_cover = Cover::default();
    for i in func.layout.block_insts(h) {
        if let Some((base, lo, hi)) = access(func, i) {
            base_cover.add(base, lo, hi);
        }
    }
    // Try the or-orientation (true edge shared) first, then and.
    for cont_slot in [1usize, 0] {
        let shared = edge(func, if cont_slot == 1 { e0 } else { e1 });
        let mut cover = Cover::default();
        cover.ivs = base_cover.ivs.clone();
        let mut cmps = vec![cond];
        let mut blocks = Vec::new();
        let mut pred = h;
        let mut cur = if cont_slot == 1 {
            e1.block(&func.dfg.value_lists)
        } else {
            e0.block(&func.dfg.value_lists)
        };
        // The walk stops at the first ineligible block; whatever
        // merged so far is still a valid partial merge — the last
        // merged block's continue edge points at the block that
        // rejected, which stays untouched.
        let mut spec = 0usize;
        while cmps.len() < MAX_CMPS {
            if cur == h || cur == shared.0 || blocks.contains(&cur) {
                break;
            }
            let Some((cc, ee0, ee1)) =
                chain_link(func, cfg, cur, pred, cont_slot, &shared, &mut cover, &mut spec)
            else {
                break;
            };
            cmps.push(cc);
            blocks.push(cur);
            pred = cur;
            cur = if cont_slot == 1 {
                ee1.block(&func.dfg.value_lists)
            } else {
                ee0.block(&func.dfg.value_lists)
            };
        }
        if !blocks.is_empty() {
            return Some(Plan {
                h,
                cont_slot,
                cmps,
                blocks,
            });
        }
    }
    None
}

/// Apply one plan: move the chain blocks' instructions into the head,
/// build the `bor`/`band` chain, retarget the terminator, drop the
/// chain blocks.
fn apply(func: &mut Function, plan: &Plan) {
    let hterm = func.layout.last_inst(plan.h).unwrap();
    // Move every non-terminator instruction of the chain blocks into
    // the head, chain order preserved (a valid topological order along
    // the linear chain).
    for &b in &plan.blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        let term = func.layout.last_inst(b).unwrap();
        for i in insts {
            if i == term {
                continue;
            }
            func.layout.remove_inst(i);
            func.layout.insert_inst(i, hterm);
        }
    }
    // The combine chain, built just before the head terminator.
    let or = plan.cont_slot == 1;
    let mut acc = plan.cmps[0];
    {
        let mut pos = FuncCursor::new(func).at_inst(hterm);
        for &c in &plan.cmps[1..] {
            acc = if or {
                pos.ins().bor(acc, c)
            } else {
                pos.ins().band(acc, c)
            };
        }
    }
    // Retarget: the shared edge stays; the continue edge becomes the
    // last merged block's continue edge. For an or-chain the merged
    // condition true means "some test matched" (the shared target);
    // for an and-chain true means "all tests passed" (continue).
    let last = *plan.blocks.last().unwrap();
    let lterm = func.layout.last_inst(last).unwrap();
    let (_, le0, le1) = as_brif(func, last).unwrap();
    let _ = lterm;
    let cont_edge = if plan.cont_slot == 1 { le1 } else { le0 };
    let dfg = &mut func.dfg;
    let InstructionData::Brif { arg, blocks, .. } = &mut dfg.insts[hterm] else {
        unreachable!()
    };
    *arg = acc;
    blocks[plan.cont_slot] = cont_edge;
    // The chain blocks are unreachable now.
    for &b in &plan.blocks {
        func.layout.remove_block_and_insts(b);
    }
}

pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    let cfg = an.cfg(func);
    // Greedy per head, in layout order. Chain blocks nest (a chain
    // block is itself the head of the remaining chain), so consumed
    // blocks are tracked and skipped — applying the outermost chain
    // first subsumes the inner plans. The cfg is stale after the
    // first merge, which is safe for the single-pred check: merges
    // only remove edges, so a stale single-pred answer can only be
    // conservative (a block that gains preds in reality had them in
    // the stale cfg too), and heads re-analyze against the current —
    // already merged — function.
    let heads: Vec<Block> = func.layout.blocks().collect();
    let mut consumed = rustc_hash::FxHashSet::default();
    let mut n = 0;
    for h in heads {
        if consumed.contains(&h) {
            continue;
        }
        if let Some(plan) = analyze(func, cfg, h) {
            // A block already consumed by an outer chain can't merge
            // again; re-analyzing the remainder one link down still
            // yields its own valid chain, so skip nothing else.
            if plan.blocks.iter().any(|b| consumed.contains(b)) {
                continue;
            }
            for &b in &plan.blocks {
                consumed.insert(b);
            }
            apply(func, &plan);
            n += 1;
        }
    }
    n
}
