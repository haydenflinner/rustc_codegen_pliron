//! Scalar pointer-slot forwarding / pruned-SSA mem2reg (`PLIRON_PTRFWD=1`,
//! default-off).
//!
//! Promotes single-object, non-escaping, pointer-sized `llvm.alloca` slots
//! whose only accesses are `PointerType` loads and stores (plus zero-offset
//! GEPs and `llvm.lifetime.start`/`end` markers) into SSA values and block
//! parameters (Cytron et al. iterated dominance frontier + dominator-tree
//! renaming).
//!
//! Motivation: Rust's `Global::alloc_impl_runtime`, `Option<NonNull<T>>`, and
//! `Result<NonNull<T>, E>` lower through local pointer-sized carrier allocas
//! with 2+ stores (e.g. `null` on the `None`/OOM branch, `ptr` on the `Some`
//! branch). `sroa::forward_single_store` only handles single-store allocas,
//! leaving downstream IR passes (`nocapture`, `h2s`, `constload`, `guardelim`)
//! blind to pointers flowing through those slots until Cranelift's `slotprom`
//! runs after lowering.
//!
//! Soundness invariants (all required; any failure leaves the slot untouched):
//! 1. **Single-object pointer slot**: `st.allocas.get(slot) == Some(&(ptr_bytes, _))`.
//!    Transitive uses through zero-offset GEPs may only be `PointerType` loads,
//!    `PointerType` stores (address operand 1 only — never stored value 0),
//!    and `llvm.lifetime.start`/`end` markers (operand 1). All loads and stores
//!    must share the exact same `TypeHandle` (address space included).
//! 2. **No escapes, volatiles, or atomics**: any call, return, `ptrtoint`,
//!    `icmp`, `bitcast`, `memcpy`/`memset`, non-zero GEP, volatile, or RMW op
//!    disqualifies the slot.
//! 3. **No uninitialized reads**: pruned-SSA backward liveness (`live_in`)
//!    over all reachable edges (including `st.invokes` unwind edges) must NOT
//!    contain the entry block. Every reachable load is therefore covered by a
//!    store on every path from entry (no speculative `undef` values).
//! 4. **Safe phi edges**: block parameters are only inserted at
//!    `IDF(def_blocks) ∩ live_in`. If any such block is an entry block, an
//!    `invoke` landing-pad target, has any unreachable predecessor, or has any
//!    non-`BrOp`/`CondBrOp` incoming terminator, the slot is skipped cleanly.
//! 5. **Unreachable loads**: loads in unreachable blocks are replaced with
//!    `llvm.undef` (matching `sroa::forward_single_store`).

use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::BranchOpInterface;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{Op, op_cast};
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron::builtin::types::IntegerType;
use pliron_llvm::ops::{
    BrOp, CondBrOp, GetElementPtrOp, LoadOp, StoreOp, UndefOp,
};
use pliron_llvm::types::PointerType;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::domcheck::{self, Dom};
use crate::inline::{blocks, ops_into};
use crate::opt_body;
use crate::sroa::{self, gep_offset};
use crate::state::State;

/// Per-function CFG + dominator frontier built lazily once when a function has
/// at least one qualifying pointer-carrier alloca.
struct FnSsa {
    entry: Ptr<BasicBlock>,
    blocks: Vec<Ptr<BasicBlock>>,
    blk_idx: FxHashMap<Ptr<BasicBlock>, usize>,
    dom: Dom,
    /// Reachable CFG predecessors (including `st.invokes` unwind edges).
    preds: Vec<Vec<usize>>,
    /// All predecessors of `b` (including unreachable blocks) for phi-edge checks.
    all_preds_count: Vec<usize>,
    /// Terminator-only incoming edges `(pred_bi, term, succ_slot)`.
    term_preds: Vec<Vec<(usize, Ptr<Operation>, usize)>>,
    /// Blocks targeted by at least one `st.invokes` unwind edge.
    invoke_targets: FxHashSet<usize>,
    /// Immediate dominator children (for iterative preorder renaming).
    dom_children: Vec<Vec<usize>>,
    /// Dominance frontier (Cytron et al.).
    df: Vec<Vec<usize>>,
    /// Block op lists cached once (safe while only erasing/pushing args).
    blk_ops: Vec<Vec<Ptr<Operation>>>,
    /// op -> (blk_idx, pos_in_blk).
    op_pos: FxHashMap<Ptr<Operation>, (usize, usize)>,
}

impl FnSsa {
    fn build(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<Self> {
        let dom = Dom::new(ctx, st, f)?;
        let bs = blocks(ctx, f);
        let entry = *bs.first()?;
        let n = bs.len();
        let mut blk_idx = FxHashMap::default();
        for (i, &b) in bs.iter().enumerate() {
            blk_idx.insert(b, i);
        }
        let mut preds = vec![Vec::new(); n];
        let mut all_preds_count = vec![0usize; n];
        let mut term_preds = vec![Vec::new(); n];
        let mut invoke_targets = FxHashSet::default();
        let mut blk_ops = vec![Vec::new(); n];
        let mut op_pos = FxHashMap::default();
        let mut sbuf = Vec::new();
        for (bi, &b) in bs.iter().enumerate() {
            ops_into(ctx, b, &mut blk_ops[bi]);
            for (pi, &op) in blk_ops[bi].iter().enumerate() {
                op_pos.insert(op, (bi, pi));
                if let Some(&(l, _)) = st.invokes.get(op)
                    && let Some(&li) = blk_idx.get(&l)
                {
                    invoke_targets.insert(li);
                    all_preds_count[li] += 1;
                }
            }
            if let Some(term) = b.deref(ctx).get_tail() {
                for (slot, s) in term.deref(ctx).successors(ctx).enumerate() {
                    if let Some(&si) = blk_idx.get(&s) {
                        all_preds_count[si] += 1;
                        if dom.contains(b) {
                            term_preds[si].push((bi, term, slot));
                        }
                    }
                }
            }
            if !dom.contains(b) {
                continue;
            }
            sbuf.clear();
            domcheck::succs_into(ctx, st, b, &mut sbuf);
            for &s in &sbuf {
                if let Some(&si) = blk_idx.get(&s) {
                    preds[si].push(bi);
                }
            }
        }
        let mut idom = vec![usize::MAX; n];
        let mut dom_children = vec![Vec::new(); n];
        for (bi, &b) in bs.iter().enumerate() {
            if !dom.contains(b) {
                continue;
            }
            if let Some(ib) = dom.idom(b)
                && let Some(&ii) = blk_idx.get(&ib)
            {
                idom[bi] = ii;
                dom_children[ii].push(bi);
            }
        }
        // Standard Cytron et al. dominance frontier computation.
        let mut df_sets: Vec<FxHashSet<usize>> = vec![FxHashSet::default(); n];
        for bi in 0..n {
            if !dom.contains(bs[bi]) || preds[bi].len() < 2 {
                continue;
            }
            for &p in &preds[bi] {
                let mut runner = p;
                while runner != usize::MAX && runner != idom[bi] {
                    df_sets[runner].insert(bi);
                    runner = idom[runner];
                }
            }
        }
        let df: Vec<Vec<usize>> = df_sets
            .into_iter()
            .map(|s| {
                let mut v: Vec<usize> = s.into_iter().collect();
                v.sort_unstable();
                v
            })
            .collect();
        Some(FnSsa {
            entry,
            blocks: bs,
            blk_idx,
            dom,
            preds,
            all_preds_count,
            term_preds,
            invoke_targets,
            dom_children,
            df,
            blk_ops,
            op_pos,
        })
    }
}

struct Candidate {
    alloca_op: Ptr<Operation>,
    slot: Value,
    ptr_ty: TypeHandle,
    stores: Vec<Ptr<Operation>>,
    loads: Vec<Ptr<Operation>>,
    geps: Vec<Ptr<Operation>>,
    markers: Vec<Ptr<Operation>>,
}

fn scalar_bytes(ctx: &Context, ty: TypeHandle, ptr_bytes: u64, allow_int: bool) -> Option<u64> {
    let t = ty.deref(ctx);
    if t.is::<PointerType>() {
        Some(ptr_bytes)
    } else if allow_int
        && let Some(it) = t.downcast_ref::<IntegerType>()
    {
        let w = it.width();
        matches!(w, 1 | 8 | 16 | 32 | 64 | 128).then_some(((w + 7) / 8) as u64)
    } else {
        None
    }
}

fn collect_candidate(
    ctx: &Context,
    st: &State,
    alloca_op: Ptr<Operation>,
    ptr_bytes: u64,
    allow_int: bool,
) -> Option<Candidate> {
    let slot = alloca_op.deref(ctx).get_result(ctx, 0);
    let &(sz, _) = st.allocas.get(slot)?;
    if !allow_int && sz != ptr_bytes {
        return None;
    }
    if allow_int && !matches!(sz, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    let mut stores = Vec::new();
    let mut loads = Vec::new();
    let mut geps = Vec::new();
    let mut markers = Vec::new();
    let mut ptr_ty: Option<TypeHandle> = None;
    let mut work = vec![slot];
    let mut seen = FxHashSet::default();
    seen.insert(slot);
    let mut ubuf = Vec::new();

    while let Some(p) = work.pop() {
        p.uses_into(ctx, &mut ubuf);
        for u in ubuf.iter().copied() {
            let o = u.user_op();
            let idx = u.find_index(ctx);
            if st.volatile.contains(o) || st.rmw.get(o).is_some() {
                return None;
            }
            if Operation::is_op::<StoreOp>(o, ctx) {
                if idx != 1 {
                    return None;
                }
                let vty = o.deref(ctx).get_operand(ctx, 0).get_type(ctx);
                let Some(vb) = scalar_bytes(ctx, vty, ptr_bytes, allow_int) else {
                    return None;
                };
                if vb != sz {
                    return None;
                }
                match ptr_ty {
                    Some(t) if t != vty => return None,
                    None => ptr_ty = Some(vty),
                    _ => {}
                }
                stores.push(o);
            } else if Operation::is_op::<LoadOp>(o, ctx) {
                if idx != 0 {
                    return None;
                }
                let rty = o.deref(ctx).get_result(ctx, 0).get_type(ctx);
                let Some(rb) = scalar_bytes(ctx, rty, ptr_bytes, allow_int) else {
                    return None;
                };
                if rb != sz {
                    return None;
                }
                match ptr_ty {
                    Some(t) if t != rty => return None,
                    None => ptr_ty = Some(rty),
                    _ => {}
                }
                loads.push(o);
            } else if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                if idx != 0 {
                    return None;
                }
                let r = o.deref(ctx).get_result(ctx, 0);
                if gep_offset(ctx, st, o) != Some(0) && r.is_used(ctx) {
                    return None;
                }
                geps.push(o);
                if r.is_used(ctx) && seen.insert(r) {
                    work.push(r);
                }
            } else if st
                .intrinsics
                .get(o)
                .is_some_and(|s| matches!(s.as_str(), "llvm.lifetime.start" | "llvm.lifetime.end"))
                && o.deref(ctx).get_num_operands() == 2
                && idx == 1
            {
                markers.push(o);
            } else {
                return None;
            }
        }
    }

    if stores.is_empty() || loads.is_empty() {
        return None;
    }
    Some(Candidate {
        alloca_op,
        slot,
        ptr_ty: ptr_ty?,
        stores,
        loads,
        geps,
        markers,
    })
}

fn try_promote(ctx: &mut Context, st: &mut State, ssa: &FnSsa, cand: Candidate) -> bool {
    let entry_bi = ssa.blk_idx[&ssa.entry];
    let mut store_set: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    let mut load_set: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    let mut def_blocks: FxHashSet<usize> = FxHashSet::default();
    let mut first_store: FxHashMap<usize, usize> = FxHashMap::default();
    let mut first_load: FxHashMap<usize, usize> = FxHashMap::default();
    let mut unreachable_loads: Vec<Ptr<Operation>> = Vec::new();

    for &sop in &cand.stores {
        let Some(&(bi, pi)) = ssa.op_pos.get(&sop) else {
            return false;
        };
        if !ssa.dom.contains(ssa.blocks[bi]) {
            continue;
        }
        store_set.insert(sop);
        def_blocks.insert(bi);
        first_store
            .entry(bi)
            .and_modify(|m| *m = (*m).min(pi))
            .or_insert(pi);
    }
    for &lop in &cand.loads {
        let Some(&(bi, pi)) = ssa.op_pos.get(&lop) else {
            return false;
        };
        if !ssa.dom.contains(ssa.blocks[bi]) {
            unreachable_loads.push(lop);
            continue;
        }
        load_set.insert(lop);
        first_load
            .entry(bi)
            .and_modify(|m| *m = (*m).min(pi))
            .or_insert(pi);
    }
    if store_set.is_empty() || load_set.is_empty() {
        return false;
    }

    // Pruned-SSA backward liveness: a block is `live_in` if a load can be
    // reached from block entry without first encountering a store.
    let mut live_in: FxHashSet<usize> = FxHashSet::default();
    let mut lwl: Vec<usize> = Vec::new();
    for (&bi, &lpos) in &first_load {
        let killed_before = first_store.get(&bi).is_some_and(|&spos| spos < lpos);
        if !killed_before && live_in.insert(bi) {
            lwl.push(bi);
        }
    }
    while let Some(bi) = lwl.pop() {
        for &pbi in &ssa.preds[bi] {
            if !def_blocks.contains(&pbi) && live_in.insert(pbi) {
                lwl.push(pbi);
            }
        }
    }
    // Never invent an `undef` for a load reachable from entry without a store.
    if live_in.contains(&entry_bi) {
        return false;
    }

    // Iterated dominance frontier intersected with `live_in` (pruned SSA).
    let mut phi_blocks: FxHashSet<usize> = FxHashSet::default();
    let mut fwl: Vec<usize> = def_blocks.iter().copied().collect();
    let mut seen_df: FxHashSet<usize> = def_blocks.clone();
    while let Some(x) = fwl.pop() {
        for &y in &ssa.df[x] {
            if live_in.contains(&y) && phi_blocks.insert(y) && seen_df.insert(y) {
                fwl.push(y);
            }
        }
    }

    // Verify every phi block can safely accept a new trailing block parameter.
    for &pb in &phi_blocks {
        if pb == entry_bi || ssa.invoke_targets.contains(&pb) {
            return false;
        }
        // Reject if any unreachable predecessor points into `pb`, since its
        // branch operand list would become short.
        if ssa.term_preds[pb].len() != ssa.all_preds_count[pb] {
            return false;
        }
        for &(_, term, _) in &ssa.term_preds[pb] {
            if !(Operation::is_op::<BrOp>(term, ctx) || Operation::is_op::<CondBrOp>(term, ctx)) {
                return false;
            }
        }
    }

    // Preserve DWARF variable info when promoting a declared alloca:
    // - If value locations are disabled (`!d.values`), leave the declared slot
    //   intact so its stack-location DIE remains valid.
    // - Otherwise mirror `dbg::drop_spills`: attach the slot's piece ids to
    //   every stored value and every phi block param that replaces the slot,
    //   and drop `cand.slot` from `alloca_decls`.
    let dbg_piece_ids: Vec<u32> = if let Some(d) = st.dbg.as_deref() {
        if let Some(&g) = d.alloca_decls.get(&cand.slot) {
            if !d.values {
                return false;
            }
            let size = crate::types::size_align(ctx, cand.ptr_ty).0;
            let mut pieces = Vec::new();
            d.group_pieces(g, 0, size, &mut pieces);
            let mut tab = d.pieces.lock().unwrap();
            pieces.into_iter().map(|pc| tab.id(pc)).collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Commit phase (guaranteed sound by dry-run above).
    let mut phi_param: FxHashMap<usize, Value> = FxHashMap::default();
    let mut phi_list: Vec<usize> = phi_blocks.iter().copied().collect();
    phi_list.sort_unstable();
    for pb in phi_list {
        let b = ssa.blocks[pb];
        let idx = BasicBlock::push_argument(b, ctx, cand.ptr_ty);
        let arg = b.deref(ctx).get_argument(ctx, idx);
        if !dbg_piece_ids.is_empty() {
            ctx.dbg_notes
                .borrow_mut()
                .entry(arg)
                .or_default()
                .extend_from_slice(&dbg_piece_ids);
        }
        phi_param.insert(pb, arg);
    }

    // Iterative preorder dominator-tree rename.
    let mut stack: Vec<(usize, Option<Value>)> = vec![(entry_bi, None)];
    let mut to_erase: Vec<Ptr<Operation>> = Vec::new();
    while let Some((bi, incoming)) = stack.pop() {
        let mut cur = phi_param.get(&bi).copied().or(incoming);
        for &op in &ssa.blk_ops[bi] {
            if store_set.contains(&op) {
                let v = op.deref(ctx).get_operand(ctx, 0);
                if !dbg_piece_ids.is_empty() {
                    ctx.dbg_notes
                        .borrow_mut()
                        .entry(v)
                        .or_default()
                        .extend_from_slice(&dbg_piece_ids);
                }
                cur = Some(v);
                to_erase.push(op);
            } else if load_set.contains(&op) {
                let val = cur.expect("live_in excluded entry, so cur must be Some");
                let r = op.deref(ctx).get_result(ctx, 0);
                r.replace_all_uses_with(ctx, &val);
                to_erase.push(op);
            }
        }
        // Populate outgoing branch operands targeting any phi block.
        let tail = ssa.blocks[bi].deref(ctx).get_tail();
        if let Some(term) = tail
            && (Operation::is_op::<BrOp>(term, ctx) || Operation::is_op::<CondBrOp>(term, ctx))
        {
            let succ_list: Vec<Ptr<BasicBlock>> = term.deref(ctx).successors(ctx).collect();
            for (si, s) in succ_list.into_iter().enumerate() {
                if let Some(&sbi) = ssa.blk_idx.get(&s)
                    && phi_blocks.contains(&sbi)
                {
                    let val = cur.expect("pred of live_in phi block must have cur = Some");
                    if let Some(br) = Operation::get_op::<BrOp>(term, ctx) {
                        br.add_successor_operand(ctx, si, val);
                    } else if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
                        cb.add_successor_operand(ctx, si, val);
                    } else {
                        let dyn_op = Operation::get_op_dyn(term, ctx);
                        let br = op_cast::<dyn BranchOpInterface>(&*dyn_op)
                            .expect("checked BrOp/CondBrOp");
                        br.add_successor_operand(ctx, si, val);
                    }
                }
            }
        }
        for &ch in ssa.dom_children[bi].iter().rev() {
            stack.push((ch, cur));
        }
    }

    // Replace unreachable loads with undef, matching `sroa::forward_single_store`.
    for lop in unreachable_loads {
        let u = UndefOp::new(ctx, cand.ptr_ty).get_operation();
        let uv = u.deref(ctx).get_result(ctx, 0);
        u.insert_before(ctx, lop);
        lop.deref(ctx).get_result(ctx, 0).replace_all_uses_with(ctx, &uv);
        to_erase.push(lop);
    }

    // Erase dead stores in unreachable blocks too (slot itself is going away).
    for &sop in &cand.stores {
        if !store_set.contains(&sop) {
            to_erase.push(sop);
        }
    }
    for op in to_erase {
        st.nonnull.remove(op);
        st.ne_null.remove(op);
        st.eq_null.remove(op);
        Operation::erase(op, ctx);
    }
    // Erase zero-offset GEPs deepest-first (reverse discovery order).
    for gop in cand.geps.into_iter().rev() {
        if gop.deref(ctx).get_parent_block().is_some()
            && !gop.deref(ctx).get_result(ctx, 0).is_used(ctx)
        {
            Operation::erase(gop, ctx);
        }
    }
    for mop in cand.markers {
        st.intrinsics.remove(mop);
        Operation::erase(mop, ctx);
    }
    if let Some(d) = st.dbg.as_deref_mut() {
        d.alloca_decls.remove(&cand.slot);
    }
    st.allocas.remove(cand.slot);
    st.lt_root.remove(cand.slot);
    Operation::erase(cand.alloca_op, ctx);
    true
}

/// Run scalar pointer-slot forwarding on all optimizable functions.
/// Gated by `PLIRON_PTRFWD=1` (default-off); `PLIRON_SCALAR_M2R=1` also
/// promotes single-object integer scalar slots (`i1`/`i8`/`i16`/`i32`/`i64`/`i128`).
pub fn run(ctx: &mut Context, st: &mut State) -> usize {
    let allow_int = pliron_cfg::env_is("PLIRON_SCALAR_M2R", "1");
    if !allow_int && !pliron_cfg::env_is("PLIRON_PTRFWD", "1") {
        return 0;
    }
    run_with_mode(ctx, st, allow_int)
}

pub fn run_always(ctx: &mut Context, st: &mut State) -> usize {
    run_with_mode(ctx, st, false)
}

pub fn run_with_mode(ctx: &mut Context, st: &mut State, allow_int: bool) -> usize {
    let ptr_bytes = st.target.ptr_bytes();
    let funcs: Vec<Ptr<Operation>> = st
        .funcs
        .values()
        .map(|f| f.op)
        .filter(|&f| opt_body(ctx, st, f))
        .collect();
    let mut promoted = 0usize;
    for f in funcs {
        let alloca_ops = sroa::allocas(ctx, f);
        let cands: Vec<Ptr<Operation>> = alloca_ops
            .into_iter()
            .filter(|&op| {
                let slot = op.deref(ctx).get_result(ctx, 0);
                st.allocas.get(slot).is_some_and(|&(sz, _)| {
                    if allow_int {
                        matches!(sz, 1 | 2 | 4 | 8 | 16)
                    } else {
                        sz == ptr_bytes
                    }
                })
            })
            .collect();
        if cands.is_empty() {
            continue;
        }
        // Build CFG/SSA only after finding at least one qualifying candidate.
        let mut ssa: Option<FnSsa> = None;
        for aop in cands {
            if aop.deref(ctx).get_parent_block().is_none() {
                continue;
            }
            let Some(cand) = collect_candidate(ctx, st, aop, ptr_bytes, allow_int) else {
                continue;
            };
            if ssa.is_none() {
                ssa = FnSsa::build(ctx, st, f);
            }
            let Some(ref s) = ssa else {
                break;
            };
            if !pliron_cfg::bisect_in("ptrfwd", &crate::bisect_name(st, f)) {
                continue;
            }
            if try_promote(ctx, st, s, cand) {
                promoted += 1;
                // Rebuild lazily on next candidate so op_pos/blk_ops stay exact.
                ssa = None;
            }
        }
    }
    if promoted > 0 && pliron_cfg::tracing_on() {
        let label = if allow_int { "scalar-m2r" } else { "ptrfwd" };
        tracing::info!(target: "pliron::stats", "{label}: promoted {promoted}");
    }
    promoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::FuncInfo;
    use pliron::builtin::op_interfaces::SymbolOpInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::FuncOp;

    fn load_fn(src: &str) -> (Context, State, Ptr<Operation>) {
        let mut ctx = Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, src)
            .expect("parse module");
        let mop = Operation::get_op::<ModuleOp>(m, &ctx).unwrap().get_operation();
        let mut st = State::default();
        let mut last_fn = None;
        for b in blocks(&ctx, mop) {
            let mut v = Vec::new();
            ops_into(&ctx, b, &mut v);
            for op in v {
                if let Some(fop) = Operation::get_op::<FuncOp>(op, &ctx) {
                    let sym = fop.get_symbol_name(&ctx).to_string();
                    let ty = fop.get_type(&ctx).into();
                    let nparams = fop
                        .get_entry_block(&ctx)
                        .map_or(0, |eb| eb.deref(&ctx).get_num_arguments());
                    st.ident_to_sym.insert(sym.clone(), sym.clone());
                    st.funcs.insert(
                        sym,
                        FuncInfo {
                            op,
                            ty,
                            linkage: cranelift_module::Linkage::Export,
                            exts: crate::state::Exts::default(),
                            no_inline: false,
                            always_inline: false,
                            inline_hint: false,
                            cold: false,
                            nounwind: false,
                            odr: false,
                            sret_ty: None,
                            frozen: vec![],
                            noalias: vec![],
                            nonnull: vec![],
                            ret_nonnull: 0,
                            nparams,
                            tail_cc: false,
                            target_features: 0,
                        },
                    );
                    last_fn = Some(op);
                }
            }
        }
        let f = last_fn.unwrap();
        let ptr_bytes = st.target.ptr_bytes();
        for aop in sroa::allocas(&ctx, f) {
            let slot = aop.deref(&ctx).get_result(&ctx, 0);
            st.allocas.insert(slot, (ptr_bytes, ptr_bytes));
        }
        (ctx, st, f)
    }

    fn count_allocas(ctx: &Context, f: Ptr<Operation>) -> usize {
        sroa::allocas(ctx, f).len()
    }

    #[test]
    fn promotes_single_store_across_blocks() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- p;
    llvm.br ^next()
  ^next():
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 1);
        assert_eq!(count_allocas(&ctx, f), 0);
    }

    #[test]
    fn promotes_diamond_option_niche_carrier() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i1, llvm.ptr (0)) variadic = false> [] {
  ^entry(cond: builtin.integer i1, p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.undef : llvm.ptr (0);
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.cond_br if cond ^some() else ^none()
  ^some():
    llvm.store *slot <- p;
    llvm.br ^merge()
  ^none():
    llvm.store *slot <- nul;
    llvm.br ^merge()
  ^merge():
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 1);
        assert_eq!(count_allocas(&ctx, f), 0);
        let bs = blocks(&ctx, f);
        // ^merge must now carry 1 block parameter (the merged pointer/null).
        assert_eq!(bs[3].deref(&ctx).get_num_arguments(), 1);
    }

    #[test]
    fn promotes_chained_carrier_slots() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i1, llvm.ptr (0)) variadic = false> [] {
  ^entry(cond: builtin.integer i1, p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.undef : llvm.ptr (0);
    s1 = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    s2 = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *s1 <- p;
    llvm.cond_br if cond ^ok() else ^oom()
  ^ok():
    v1 = llvm.load s1 : llvm.ptr (0);
    llvm.store *s2 <- v1;
    llvm.br ^merge()
  ^oom():
    llvm.store *s2 <- nul;
    llvm.br ^merge()
  ^merge():
    r = llvm.load s2 : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 2);
        assert_eq!(count_allocas(&ctx, f), 0);
    }

    #[test]
    fn promotes_loop_carried_pointer_slot() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i1, llvm.ptr (0), llvm.ptr (0)) variadic = false> [] {
  ^entry(cond: builtin.integer i1, p0: llvm.ptr (0), p1: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- p0;
    llvm.br ^lp()
  ^lp():
    cur = llvm.load slot : llvm.ptr (0);
    llvm.store *slot <- p1;
    llvm.cond_br if cond ^lp() else ^done()
  ^done():
    llvm.return cur
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 1);
        assert_eq!(count_allocas(&ctx, f), 0);
        assert_eq!(blocks(&ctx, f)[1].deref(&ctx).get_num_arguments(), 1);
    }

    #[test]
    fn promotes_with_lifetime_markers() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    _ls = llvm.call_intrinsic @"llvm.lifetime.start" (eight, slot) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.store *slot <- p;
    r = llvm.load slot : llvm.ptr (0);
    _le = llvm.call_intrinsic @"llvm.lifetime.end" (eight, slot) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let mut eops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut eops);
        st.intrinsics.insert(eops[3], "llvm.lifetime.start".to_string());
        st.intrinsics.insert(eops[6], "llvm.lifetime.end".to_string());
        assert_eq!(run_always(&mut ctx, &mut st), 1);
        assert_eq!(count_allocas(&ctx, f), 0);
    }

    #[test]
    fn promotes_cond_br_duplicate_succ_phi() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i1, llvm.ptr (0)) variadic = false> [] {
  ^entry(cond: builtin.integer i1, p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.undef : llvm.ptr (0);
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.cond_br if cond ^a() else ^b()
  ^a():
    llvm.store *slot <- p;
    llvm.cond_br if cond ^merge() else ^merge()
  ^b():
    llvm.store *slot <- nul;
    llvm.br ^merge()
  ^merge():
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 1);
        assert_eq!(count_allocas(&ctx, f), 0);
        let bs = blocks(&ctx, f);
        let term = bs[1].deref(&ctx).get_tail().unwrap();
        let cb = Operation::get_op::<CondBrOp>(term, &ctx).unwrap();
        assert_eq!(cb.get_true_dest_operands(&ctx).len(), 1);
        assert_eq!(cb.get_false_dest_operands(&ctx).len(), 1);
    }

    #[test]
    fn rejects_address_taken_call_escape() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @use_slot: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @t: llvm.func <llvm.ptr (0) (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- p;
    _c = llvm.call @use_slot (slot) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn rejects_uninitialized_path_load() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i1, llvm.ptr (0)) variadic = false> [] {
  ^entry(cond: builtin.integer i1, p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.cond_br if cond ^init() else ^merge()
  ^init():
    llvm.store *slot <- p;
    llvm.br ^merge()
  ^merge():
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn rejects_non_pointer_type_store() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- x;
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn rejects_volatile_slot() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- p;
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let mut eops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut eops);
        st.volatile.insert(eops[3]);
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn rejects_phi_at_invoke_landing_pad() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @may_throw: llvm.func <llvm.void () variadic = false> [];
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i1, llvm.ptr (0), llvm.ptr (0)) variadic = false> [] {
  ^entry(cond: builtin.integer i1, p1: llvm.ptr (0), p2: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- p1;
    llvm.cond_br if cond ^a() else ^b()
  ^a():
    _c1 = llvm.call @may_throw () : llvm.func <llvm.void () variadic = false>;
    llvm.br ^ok()
  ^b():
    llvm.store *slot <- p2;
    _c2 = llvm.call @may_throw () : llvm.func <llvm.void () variadic = false>;
    llvm.br ^ok()
  ^ok():
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  ^pad(exc: llvm.ptr (0)):
    r2 = llvm.load slot : llvm.ptr (0);
    llvm.return r2
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let bs = blocks(&ctx, f);
        let mut aops = Vec::new();
        let mut bops = Vec::new();
        ops_into(&ctx, bs[1], &mut aops);
        ops_into(&ctx, bs[2], &mut bops);
        st.invokes.insert(&mut ctx, aops[0], (bs[4], false));
        st.invokes.insert(&mut ctx, bops[1], (bs[4], false));
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn rejects_stored_slot_address() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {
  ^entry(out: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *out <- slot;
    llvm.return
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn rejects_non_ptr_sized_alloca() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- p;
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let aop = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(aop.deref(&ctx).get_result(&ctx, 0), (16, 8));
        assert_eq!(run_always(&mut ctx, &mut st), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn scalar_m2r_promotes_int_diamond_and_preserves_ptrfwd_default() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <builtin.integer i64 (builtin.integer i1, builtin.integer i64, builtin.integer i64) variadic = false> [] {
  ^entry(cond: builtin.integer i1, a: builtin.integer i64, b: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.cond_br if cond ^l() else ^r()
  ^l():
    llvm.store *slot <- a;
    llvm.br ^m()
  ^r():
    llvm.store *slot <- b;
    llvm.br ^m()
  ^m():
    r = llvm.load slot : builtin.integer i64;
    llvm.return r
  }
}"#;
        // Pointer-only mode rejects integer slot.
        let (mut ctx0, mut st0, f0) = load_fn(src);
        assert_eq!(run_with_mode(&mut ctx0, &mut st0, false), 0);
        assert_eq!(count_allocas(&ctx0, f0), 1);
        // Scalar mode promotes it cleanly with a block param.
        let (mut ctx1, mut st1, f1) = load_fn(src);
        assert_eq!(run_with_mode(&mut ctx1, &mut st1, true), 1);
        assert_eq!(count_allocas(&ctx1, f1), 0);
        assert_eq!(blocks(&ctx1, f1)[3].deref(&ctx1).get_num_arguments(), 1);
    }

    #[test]
    fn scalar_m2r_rejects_mixed_int_and_ptr_types() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <llvm.ptr (0) (builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- x;
    r = llvm.load slot : llvm.ptr (0);
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_with_mode(&mut ctx, &mut st, true), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn scalar_m2r_rejects_width_mismatch_store() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {
  ^entry(x: builtin.integer i32):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *slot <- x;
    r = llvm.load slot : builtin.integer i32;
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        assert_eq!(run_with_mode(&mut ctx, &mut st, true), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn scalar_m2r_preserves_dbg_notes_on_promote() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @t: llvm.func <builtin.integer i64 (builtin.integer i1, builtin.integer i64, builtin.integer i64) variadic = false> [] {
  ^entry(c: builtin.integer i1, a: builtin.integer i64, b: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.cond_br if c ^l() else ^r()
  ^l():
    llvm.store *slot <- a;
    llvm.br ^m()
  ^r():
    llvm.store *slot <- b;
    llvm.br ^m()
  ^m():
    r = llvm.load slot : builtin.integer i64;
    llvm.return r
  }
}"#;
        let seed_dbg = |ctx: &Context, st: &mut State, f: Ptr<Operation>, values: bool| {
            let entry = blocks(ctx, f)[0];
            let slot = entry
                .deref(ctx)
                .iter(ctx)
                .find(|&op| Operation::is_op::<pliron_llvm::ops::AllocaOp>(op, ctx))
                .unwrap()
                .deref(ctx)
                .get_result(ctx, 0);
            let mut d = crate::dbg::DbgInfo::default();
            d.values = values;
            d.types.push(crate::dbg::Type::Base {
                name: "i64".into(),
                size: 8,
                enc: 5,
            });
            d.vars.push(crate::dbg::Var {
                name: "acc".into(),
                ty: 0,
                scope: 0,
                block: 0,
                arg: 0,
                file: 0,
                line: 1,
            });
            d.declare(
                slot,
                crate::dbg::Decl {
                    var: 0,
                    loc: 0,
                    offset: 0,
                    derefs: Vec::new(),
                    size: 8,
                },
            );
            st.dbg = Some(Box::new(d));
            slot
        };

        // Without value locations (`!d.values`), declared slot must stay intact.
        let (mut ctx0, mut st0, f0) = load_fn(src);
        let slot0 = seed_dbg(&ctx0, &mut st0, f0, false);
        assert_eq!(run_with_mode(&mut ctx0, &mut st0, true), 0);
        assert_eq!(count_allocas(&ctx0, f0), 1);
        assert!(st0.dbg.as_deref().unwrap().alloca_decls.contains_key(&slot0));

        // With value locations (`d.values`), stored values and created phi
        // params inherit the variable's `dbg_notes` piece ids.
        let (mut ctx1, mut st1, f1) = load_fn(src);
        let slot1 = seed_dbg(&ctx1, &mut st1, f1, true);
        let entry = blocks(&ctx1, f1)[0];
        let a = entry.deref(&ctx1).get_argument(&ctx1, 1);
        let b = entry.deref(&ctx1).get_argument(&ctx1, 2);
        assert_eq!(run_with_mode(&mut ctx1, &mut st1, true), 1);
        assert_eq!(count_allocas(&ctx1, f1), 0);
        assert!(!st1.dbg.as_deref().unwrap().alloca_decls.contains_key(&slot1));
        let phi = blocks(&ctx1, f1)[3].deref(&ctx1).get_argument(&ctx1, 0);
        let notes = ctx1.dbg_notes.borrow();
        assert!(!notes.get(&a).is_none_or(|v| v.is_empty()), "store arg a missing dbg_notes");
        assert!(!notes.get(&b).is_none_or(|v| v.is_empty()), "store arg b missing dbg_notes");
        assert!(!notes.get(&phi).is_none_or(|v| v.is_empty()), "phi param missing dbg_notes");
    }
}
