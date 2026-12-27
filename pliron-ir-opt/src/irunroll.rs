//! Bounded full unrolling of small constant-trip natural loops on pliron IR
//! (`PLIRON_IRUNROLL=1`).
//!
//! Runs right after `sroa::run` (and before `constload::run`), so local
//! iterator structs (`core::slice::Iter` over fixed literal arrays such as
//! `proc_macro2`'s 10-element raw/byte/c-string prefix table in `ident`) have
//! already been split into promoted scalar pointer/integer slots, while
//! unrolling before `constload` exposes constant global addresses
//! (`@table + k * stride`) whose pointer relocations and lengths `constload`
//! immediately folds into `@str_k` and constant lengths for `guardelim` and
//! Cranelift `memcmpk`.

use cranelift_module::Linkage;
use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::BranchOpInterface;
use pliron::context::{Context, Ptr};
use pliron::irbuild::cloning::{IrMapping, clone_blocks_into};
use pliron::irbuild::listener::DummyListener;
use pliron::irbuild::rewriter::IRRewriter;
use pliron::op::op_cast;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::ICmpPredicateAttr as P;
use pliron_llvm::ops::{
    AddOp, AllocaOp, BrOp, CallIntrinsicOp, CondBrOp, GetElementPtrOp, ICmpOp, LoadOp, MulOp,
    ReturnOp, SExtOp, ShlOp, StoreOp, SubOp, SwitchOp, TruncOp, UnreachableOp, XorOp, ZExtOp,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::cleanup::Pure;
use crate::domcheck::Dom;
use crate::inline::{blocks, ops};
use crate::sroa::{const_int, gep_offset, mk_const, ptr_plus};
use crate::state::{ConstVal, State};
use crate::types::{TyK, classify, size_align};

const MAX_TRIPS: usize = 16;
const MAX_LOOP_BLOCKS: usize = 48;
const MAX_BODY_OPS: usize = 56;
const MAX_TOTAL_CLONED_OPS: usize = 640;
const MAX_LOOPS_PER_FN: usize = 8;
const MAX_CONE_BLOCKS: usize = 64;

/// Root object of a constant-offset pointer expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PtrBase {
    Global(String),
    Alloca(Value),
}

/// Resolve `p` to `(base_object, byte_offset, object_byte_size)` when `p`
/// points at a defined non-preemptible non-TLS global or a local `AllocaOp`
/// through constant-offset `GetElementPtrOp`s.
pub(crate) fn ptr_obj_off(ctx: &Context, st: &State, mut p: Value) -> Option<(PtrBase, i64, u64)> {
    let mut acc: i64 = 0;
    for _ in 0..16 {
        if let Some(ConstVal::Sym { sym, off }) = st.consts.get(p) {
            let g = st.globals.get(sym)?;
            if g.tls || matches!(g.linkage, Linkage::Import | Linkage::Preemptible) {
                return None;
            }
            let ty_sz = size_align(ctx, g.ty).0;
            let init_sz = g.init.map(|v| size_align(ctx, v.get_type(ctx)).0).unwrap_or(0);
            let sz = ty_sz.max(init_sz);
            return Some((PtrBase::Global(sym.clone()), off.checked_add(acc)?, sz));
        }
        let op = p.defining_op()?;
        if Operation::is_op::<AllocaOp>(op, ctx) {
            let &(sz, _) = st.allocas.get(p)?;
            return Some((PtrBase::Alloca(p), acc, sz));
        }
        if Operation::is_op::<GetElementPtrOp>(op, ctx) {
            acc = acc.checked_add(gep_offset(ctx, st, op)?)?;
            p = op.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        return None;
    }
    None
}

/// Fold a constant pointer `ICmpOp` when both operands are null or address
/// the same bounded object within `[0, obj_size]`, or compare a defined
/// in-bounds object against null.
pub(crate) fn fold_ptr_icmp(ctx: &Context, st: &State, pred: &P, a: Value, b: Value) -> Option<bool> {
    let a_zero = matches!(st.consts.get(a), Some(ConstVal::Zero));
    let b_zero = matches!(st.consts.get(b), Some(ConstVal::Zero));
    if a_zero && b_zero {
        return match pred {
            P::EQ | P::ULE | P::UGE | P::SLE | P::SGE => Some(true),
            P::NE | P::ULT | P::UGT | P::SLT | P::SGT => Some(false),
        };
    }
    let ao = ptr_obj_off(ctx, st, a);
    let bo = ptr_obj_off(ctx, st, b);
    if let (Some((ba, oa, sza)), true) = (&ao, b_zero)
        && *oa >= 0
        && (*oa as u64) <= *sza
        && matches!(ba, PtrBase::Global(_) | PtrBase::Alloca(_))
    {
        return match pred {
            P::EQ | P::ULT | P::ULE => Some(false),
            P::NE | P::UGT | P::UGE => Some(true),
            _ => None,
        };
    }
    if let (true, Some((bb, ob, szb))) = (a_zero, &bo)
        && *ob >= 0
        && (*ob as u64) <= *szb
        && matches!(bb, PtrBase::Global(_) | PtrBase::Alloca(_))
    {
        return match pred {
            P::EQ | P::UGT | P::UGE => Some(false),
            P::NE | P::ULT | P::ULE => Some(true),
            _ => None,
        };
    }
    let (Some((ba, oa, sza)), Some((bb, ob, _))) = (ao, bo) else {
        return None;
    };
    if ba != bb || oa < 0 || ob < 0 || (oa as u64) > sza || (ob as u64) > sza {
        return None;
    }
    match pred {
        P::EQ => Some(oa == ob),
        P::NE => Some(oa != ob),
        P::ULT => Some(oa < ob),
        P::ULE => Some(oa <= ob),
        P::UGT => Some(oa > ob),
        P::UGE => Some(oa >= ob),
        _ => None,
    }
}

#[derive(Clone, Debug)]
enum IvDomain {
    Int {
        w: u32,
        v0: i128,
        step: i128,
    },
    Ptr {
        base: PtrBase,
        off0: i64,
        step: i64,
        obj_size: u64,
    },
}

#[derive(Clone, Debug)]
enum IvKind {
    /// Promoted scalar `AllocaOp` slot updated once per trip.
    Slot {
        ty: TypeHandle,
        pre_loads: Vec<Ptr<Operation>>,
        post_loads: Vec<Ptr<Operation>>,
    },
    /// Header block argument `h.get_argument(param_idx)`.
    HeaderArg {
        param_idx: usize,
        ty: TypeHandle,
    },
}

struct LoopPlan {
    h: Ptr<BasicBlock>,
    body: Vec<Ptr<BasicBlock>>,
    entry_preds: Vec<Ptr<BasicBlock>>,
    back_preds: Vec<Ptr<BasicBlock>>,
    iv_kind: IvKind,
    domain: IvDomain,
    /// Number of loop copies to emit (`trips + 1`), chained into `h` as tail.
    clones: usize,
    /// LCSSA exit-cone blocks and ordered in-loop values to thread as args.
    repair: Vec<(Ptr<BasicBlock>, Vec<Value>)>,
    /// Predecessor edges `(term_op, succ_idx, target_blk)` into repaired cone blocks.
    repair_edges: Vec<(Ptr<Operation>, usize, Ptr<BasicBlock>)>,
}

fn eval_int_icmp(pred: &P, lhs: i128, rhs: i128, w: u32) -> bool {
    let m = if w >= 128 { u128::MAX } else { (1u128 << w) - 1 };
    let ux = (lhs as u128) & m;
    let uy = (rhs as u128) & m;
    let sext = |b: u128| -> i128 {
        if w >= 128 {
            b as i128
        } else {
            ((b << (128 - w)) as i128) >> (128 - w)
        }
    };
    let (sx, sy) = (sext(ux), sext(uy));
    match pred {
        P::EQ => ux == uy,
        P::NE => ux != uy,
        P::ULT => ux < uy,
        P::ULE => ux <= uy,
        P::UGT => ux > uy,
        P::UGE => ux >= uy,
        P::SLT => sx < sy,
        P::SLE => sx <= sy,
        P::SGT => sx > sy,
        P::SGE => sx >= sy,
    }
}

fn eval_ptr_icmp(pred: &P, lhs_off: i64, rhs_off: i64, obj_size: u64) -> Option<bool> {
    if lhs_off < 0
        || rhs_off < 0
        || (lhs_off as u64) > obj_size
        || (rhs_off as u64) > obj_size
    {
        return None;
    }
    match pred {
        P::EQ => Some(lhs_off == rhs_off),
        P::NE => Some(lhs_off != rhs_off),
        P::ULT => Some(lhs_off < rhs_off),
        P::ULE => Some(lhs_off <= rhs_off),
        P::UGT => Some(lhs_off > rhs_off),
        P::UGE => Some(lhs_off >= rhs_off),
        _ => None,
    }
}

fn is_lifetime_intrinsic(st: &State, op: Ptr<Operation>) -> bool {
    matches!(
        st.intrinsics.get(op).map(|s| s.as_str()),
        Some("llvm.lifetime.start" | "llvm.lifetime.end")
    )
}

/// Extract `(root_val, constant_delta)` from `v` through `gep`, `add`, `sub`.
fn peel_affine(ctx: &Context, st: &State, mut v: Value) -> Option<(Value, i128)> {
    let mut delta: i128 = 0;
    for _ in 0..8 {
        let Some(op) = v.defining_op() else {
            return Some((v, delta));
        };
        if Operation::is_op::<GetElementPtrOp>(op, ctx) {
            let d = gep_offset(ctx, st, op)? as i128;
            delta = delta.checked_add(d)?;
            v = op.deref(ctx).get_operand(ctx, 0);
        } else if Operation::is_op::<AddOp>(op, ctx) {
            let a = op.deref(ctx).get_operand(ctx, 0);
            let b = op.deref(ctx).get_operand(ctx, 1);
            if let Some(k) = const_int(ctx, st, b) {
                delta = delta.checked_add(k)?;
                v = a;
            } else if let Some(k) = const_int(ctx, st, a) {
                delta = delta.checked_add(k)?;
                v = b;
            } else {
                return Some((v, delta));
            }
        } else if Operation::is_op::<SubOp>(op, ctx) {
            let a = op.deref(ctx).get_operand(ctx, 0);
            let b = op.deref(ctx).get_operand(ctx, 1);
            if let Some(k) = const_int(ctx, st, b) {
                delta = delta.checked_sub(k)?;
                v = a;
            } else {
                return Some((v, delta));
            }
        } else {
            return Some((v, delta));
        }
    }
    Some((v, delta))
}

/// Check that `body` ignoring back-edges `* -> h` is an acyclic DAG, and
/// return blocks reachable from `start` within that intra-iteration DAG.
fn dag_check_and_order(
    ctx: &Context,
    h: Ptr<BasicBlock>,
    bset: &FxHashSet<Ptr<BasicBlock>>,
) -> Option<Vec<Ptr<BasicBlock>>> {
    let mut indeg: FxHashMap<Ptr<BasicBlock>, usize> = bset.iter().map(|&b| (b, 0)).collect();
    let mut adj: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    for &b in bset {
        let term = b.deref(ctx).get_terminator(ctx)?;
        for s in term.deref(ctx).successors(ctx) {
            if bset.contains(&s) && s != h {
                adj.entry(b).or_default().push(s);
                *indeg.get_mut(&s).unwrap() += 1;
            }
        }
    }
    let mut q: Vec<Ptr<BasicBlock>> = vec![h];
    let mut topo = Vec::with_capacity(bset.len());
    let mut head = 0;
    while head < q.len() {
        let u = q[head];
        head += 1;
        topo.push(u);
        if let Some(ns) = adj.get(&u) {
            for &v in ns {
                let d = indeg.get_mut(&v).unwrap();
                *d -= 1;
                if *d == 0 {
                    q.push(v);
                }
            }
        }
    }
    (topo.len() == bset.len()).then_some(topo)
}

fn dag_reachable_from(
    ctx: &Context,
    h: Ptr<BasicBlock>,
    bset: &FxHashSet<Ptr<BasicBlock>>,
    start: Ptr<BasicBlock>,
) -> FxHashSet<Ptr<BasicBlock>> {
    let mut seen = FxHashSet::default();
    let mut wl = vec![start];
    while let Some(u) = wl.pop() {
        if !seen.insert(u) {
            continue;
        }
        if let Some(t) = u.deref(ctx).get_terminator(ctx) {
            for s in t.deref(ctx).successors(ctx) {
                if bset.contains(&s) && s != h && !seen.contains(&s) {
                    wl.push(s);
                }
            }
        }
    }
    seen
}

/// Resolve an initial value stored into promoted scalar `slot` before entering
/// `h`, proving that every entry into `h` via `entry_preds` sees that value.
fn slot_entry_init(
    ctx: &Context,
    st: &State,
    dom: &Dom,
    h: Ptr<BasicBlock>,
    bset: &FxHashSet<Ptr<BasicBlock>>,
    entry_preds: &[Ptr<BasicBlock>],
    outside_stores: &[Ptr<Operation>],
) -> Option<Value> {
    // Subcase A: single preheader block containing the last store to `slot`.
    if let [ph] = entry_preds {
        let mut last_in_ph = None;
        for op in ops(ctx, *ph) {
            if outside_stores.contains(&op) {
                last_in_ph = Some(op);
            }
        }
        if let Some(st_op) = last_in_ph {
            return Some(st_op.deref(ctx).get_operand(ctx, 0));
        }
    }
    // Subcase B: unique store outside `body` whose block dominates `h`, and no
    // path from any exit of `body` can reach an `entry_pred` without first
    // re-entering `init_blk` (which re-executes `init_store`).
    if outside_stores.len() != 1 {
        return None;
    }
    let init_store = outside_stores[0];
    let init_blk = init_store.deref(ctx).get_parent_block()?;
    if bset.contains(&init_blk) || !dom.dominates(init_blk, h) {
        return None;
    }
    let ep_set: FxHashSet<Ptr<BasicBlock>> = entry_preds.iter().copied().collect();
    let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut wl: Vec<Ptr<BasicBlock>> = Vec::new();
    for &b in bset {
        if let Some(t) = b.deref(ctx).get_terminator(ctx) {
            for s in t.deref(ctx).successors(ctx) {
                if !bset.contains(&s) {
                    wl.push(s);
                }
            }
        }
    }
    while let Some(x) = wl.pop() {
        if !seen.insert(x) {
            continue;
        }
        // Entering `init_blk` at its top executes `init_store` before its
        // terminator, resetting `slot` to the initial value.
        if x == init_blk {
            continue;
        }
        if ep_set.contains(&x) {
            return None;
        }
        for s in crate::domcheck::succs(ctx, st, x) {
            if !seen.contains(&s) {
                wl.push(s);
            }
        }
    }
    Some(init_store.deref(ctx).get_operand(ctx, 0))
}

/// Resolve a loop-invariant value (either `v` directly, or a load of a
/// promoted scalar slot that has zero stores in `bset` and a unique dominating
/// / preheader store outside `bset`).
fn resolve_bound_val(
    ctx: &Context,
    st: &State,
    dom: &Dom,
    h: Ptr<BasicBlock>,
    bset: &FxHashSet<Ptr<BasicBlock>>,
    entry_preds: &[Ptr<BasicBlock>],
    v: Value,
) -> Value {
    let Some(op) = v.defining_op() else {
        return v;
    };
    if !Operation::is_op::<LoadOp>(op, ctx) || st.volatile.contains(op) {
        return v;
    }
    let slot = op.deref(ctx).get_operand(ctx, 0);
    let Some(&slot_ty) = st.promoted.get(slot) else {
        return v;
    };
    if v.get_type(ctx) != slot_ty {
        return v;
    }
    let mut outside_stores = Vec::new();
    for u in slot.uses_iter(ctx) {
        let uo = u.user_op();
        let Some(ub) = uo.deref(ctx).get_parent_block() else {
            return v;
        };
        if st.volatile.contains(uo) {
            return v;
        }
        if Operation::is_op::<LoadOp>(uo, ctx) && u.find_index(ctx) == 0 {
            continue;
        }
        if Operation::is_op::<StoreOp>(uo, ctx) && u.find_index(ctx) == 1 {
            if bset.contains(&ub) || uo.deref(ctx).get_operand(ctx, 0).get_type(ctx) != slot_ty {
                return v;
            }
            outside_stores.push(uo);
            continue;
        }
        if Operation::is_op::<CallIntrinsicOp>(uo, ctx) && is_lifetime_intrinsic(st, uo) {
            if bset.contains(&ub) {
                return v;
            }
            continue;
        }
        return v;
    }
    slot_entry_init(ctx, st, dom, h, bset, entry_preds, &outside_stores).unwrap_or(v)
}

/// Check if promoted scalar `slot` is an induction variable of `body`.
#[allow(clippy::too_many_arguments)]
fn detect_slot_iv(
    ctx: &Context,
    st: &State,
    dom: &Dom,
    h: Ptr<BasicBlock>,
    bset: &FxHashSet<Ptr<BasicBlock>>,
    entry_preds: &[Ptr<BasicBlock>],
    back_preds: &[Ptr<BasicBlock>],
    slot: Value,
) -> Option<(IvKind, IvDomain)> {
    let &slot_ty = st.promoted.get(slot)?;
    // Ensure no lifetime marker on `slot` (or its `lt_root`) sits inside `body`.
    if let Some(&root) = st.lt_root.get(slot) {
        for u in root.uses_iter(ctx) {
            let uo = u.user_op();
            if is_lifetime_intrinsic(st, uo)
                && uo.deref(ctx).get_parent_block().is_some_and(|b| bset.contains(&b))
            {
                return None;
            }
        }
    }
    let mut outside_stores = Vec::new();
    let mut in_stores = Vec::new();
    let mut in_loads = Vec::new();
    for u in slot.uses_iter(ctx) {
        let uo = u.user_op();
        let ub = uo.deref(ctx).get_parent_block()?;
        if !dom.contains(ub) {
            // Unreachable block referencing `slot`: bail conservatively.
            return None;
        }
        if st.volatile.contains(uo) {
            return None;
        }
        if Operation::is_op::<LoadOp>(uo, ctx) && u.find_index(ctx) == 0 {
            if uo.deref(ctx).get_result(ctx, 0).get_type(ctx) != slot_ty {
                return None;
            }
            if bset.contains(&ub) {
                in_loads.push(uo);
            }
        } else if Operation::is_op::<StoreOp>(uo, ctx) && u.find_index(ctx) == 1 {
            if uo.deref(ctx).get_operand(ctx, 0).get_type(ctx) != slot_ty {
                return None;
            }
            if bset.contains(&ub) {
                in_stores.push(uo);
            } else {
                outside_stores.push(uo);
            }
        } else if Operation::is_op::<CallIntrinsicOp>(uo, ctx) && is_lifetime_intrinsic(st, uo) {
            if bset.contains(&ub) {
                return None;
            }
        } else {
            return None;
        }
    }
    if in_stores.len() != 1 || in_loads.is_empty() {
        return None;
    }
    let step_store = in_stores[0];
    let step_blk = step_store.deref(ctx).get_parent_block()?;
    if !back_preds.iter().all(|&bp| dom.dominates(step_blk, bp)) {
        return None;
    }
    // Partition in-loop loads into pre-step and post-step loads.
    let after_step_blks = dag_reachable_from(ctx, h, bset, step_blk);
    let step_ops = ops(ctx, step_blk);
    let step_pos = step_ops.iter().position(|&o| o == step_store)?;
    let mut pre_loads = Vec::new();
    let mut post_loads = Vec::new();
    for ld in in_loads {
        let lb = ld.deref(ctx).get_parent_block()?;
        if lb == step_blk {
            let lpos = step_ops.iter().position(|&o| o == ld)?;
            if lpos < step_pos {
                pre_loads.push(ld);
            } else {
                post_loads.push(ld);
            }
        } else if !after_step_blks.contains(&lb) {
            pre_loads.push(ld);
        } else if dom.dominates(step_blk, lb) {
            post_loads.push(ld);
        } else {
            return None;
        }
    }
    // Verify `step_store` stores `pre_load + step` with `step != 0`.
    let stored_val = step_store.deref(ctx).get_operand(ctx, 0);
    let (root, step) = peel_affine(ctx, st, stored_val)?;
    if step == 0 {
        return None;
    }
    let root_op = root.defining_op()?;
    if !pre_loads.contains(&root_op) {
        return None;
    }
    let init_val = slot_entry_init(ctx, st, dom, h, bset, entry_preds, &outside_stores)?;
    let domain = match classify(ctx, slot_ty) {
        TyK::Int(w) if (1..=128).contains(&w) => {
            let v0 = const_int(ctx, st, init_val)?;
            IvDomain::Int { w, v0, step }
        }
        TyK::Ptr => {
            let (base, off0, obj_size) = ptr_obj_off(ctx, st, init_val)?;
            let step_i64 = i64::try_from(step).ok()?;
            IvDomain::Ptr {
                base,
                off0,
                step: step_i64,
                obj_size,
            }
        }
        _ => return None,
    };
    Some((
        IvKind::Slot {
            ty: slot_ty,
            pre_loads,
            post_loads,
        },
        domain,
    ))
}

fn edge_arg_for(
    ctx: &Context,
    pred_blk: Ptr<BasicBlock>,
    target: Ptr<BasicBlock>,
    param_idx: usize,
) -> Option<Value> {
    let term = pred_blk.deref(ctx).get_terminator(ctx)?;
    let dyn_op = Operation::get_op_dyn(term, ctx);
    let br = op_cast::<dyn BranchOpInterface>(&*dyn_op)?;
    let mut val = None;
    for (si, s) in term.deref(ctx).successors(ctx).enumerate() {
        if s == target {
            let opds = br.successor_operands(ctx, si);
            let v = *opds.get(param_idx)?;
            if val.is_some_and(|prev| prev != v) {
                return None;
            }
            val = Some(v);
        }
    }
    val
}

/// Check if header block argument `h.get_argument(pi)` is an induction variable.
fn detect_header_arg_iv(
    ctx: &Context,
    st: &State,
    h: Ptr<BasicBlock>,
    entry_preds: &[Ptr<BasicBlock>],
    back_preds: &[Ptr<BasicBlock>],
    pi: usize,
) -> Option<(IvKind, IvDomain)> {
    let arg = h.deref(ctx).get_argument(ctx, pi);
    let ty = arg.get_type(ctx);
    match classify(ctx, ty) {
        TyK::Int(w) if (1..=128).contains(&w) => {
            let mut v0 = None;
            for &ep in entry_preds {
                let ev = edge_arg_for(ctx, ep, h, pi)?;
                let k = const_int(ctx, st, ev)?;
                if v0.is_some_and(|prev| prev != k) {
                    return None;
                }
                v0 = Some(k);
            }
            let v0 = v0?;
            let mut step = None;
            for &bp in back_preds {
                let bv = edge_arg_for(ctx, bp, h, pi)?;
                let (root, d) = peel_affine(ctx, st, bv)?;
                if root != arg || d == 0 || step.is_some_and(|prev| prev != d) {
                    return None;
                }
                step = Some(d);
            }
            Some((
                IvKind::HeaderArg { param_idx: pi, ty },
                IvDomain::Int {
                    w,
                    v0,
                    step: step?,
                },
            ))
        }
        TyK::Ptr => {
            let mut init: Option<(PtrBase, i64, u64)> = None;
            for &ep in entry_preds {
                let ev = edge_arg_for(ctx, ep, h, pi)?;
                let (base, off, sz) = ptr_obj_off(ctx, st, ev)?;
                if let Some((ref b0, o0, _)) = init
                    && (*b0 != base || o0 != off)
                {
                    return None;
                }
                init = Some((base, off, sz));
            }
            let (base, off0, obj_size) = init?;
            let mut step = None;
            for &bp in back_preds {
                let bv = edge_arg_for(ctx, bp, h, pi)?;
                let (root, d) = peel_affine(ctx, st, bv)?;
                let d = i64::try_from(d).ok()?;
                if root != arg || d == 0 || step.is_some_and(|prev| prev != d) {
                    return None;
                }
                step = Some(d);
            }
            Some((
                IvKind::HeaderArg { param_idx: pi, ty },
                IvDomain::Ptr {
                    base,
                    off0,
                    step: step?,
                    obj_size,
                },
            ))
        }
        _ => None,
    }
}

/// If `v` is an affine offset from the IV on iteration `c`, return the constant
/// delta added to `iv(c)`.
fn iv_delta_of(ctx: &Context, st: &State, iv_kind: &IvKind, domain: &IvDomain, v: Value) -> Option<i128> {
    let (root, delta) = peel_affine(ctx, st, v)?;
    match iv_kind {
        IvKind::HeaderArg { param_idx: _, .. } => {
            // `root` must be the header argument itself.
            let b = root.defining_block()?;
            let _ = b;
            None // handled by caller passing `h_arg`
        }
        IvKind::Slot {
            pre_loads,
            post_loads,
            ..
        } => {
            let op = root.defining_op()?;
            if pre_loads.contains(&op) {
                Some(delta)
            } else if post_loads.contains(&op) {
                let step = match domain {
                    IvDomain::Int { step, .. } => *step,
                    IvDomain::Ptr { step, .. } => *step as i128,
                };
                step.checked_add(delta)
            } else {
                None
            }
        }
    }
}

/// Find the exact trip count (`0..=MAX_TRIPS`) from a dominating exit branch
/// in `body`, returning `clones = trips + 1`.
#[allow(clippy::too_many_arguments)]
fn find_trip_clones(
    ctx: &Context,
    st: &State,
    dom: &Dom,
    h: Ptr<BasicBlock>,
    body: &[Ptr<BasicBlock>],
    bset: &FxHashSet<Ptr<BasicBlock>>,
    entry_preds: &[Ptr<BasicBlock>],
    back_preds: &[Ptr<BasicBlock>],
    iv_kind: &IvKind,
    domain: &IvDomain,
) -> Option<usize> {
    let h_arg = match iv_kind {
        IvKind::HeaderArg { param_idx, .. } => Some(h.deref(ctx).get_argument(ctx, *param_idx)),
        IvKind::Slot { .. } => None,
    };
    let delta_of = |v: Value| -> Option<i128> {
        if let Some(ha) = h_arg {
            let (root, d) = peel_affine(ctx, st, v)?;
            (root == ha).then_some(d)
        } else {
            iv_delta_of(ctx, st, iv_kind, domain, v)
        }
    };

    for &eb in body {
        if !back_preds.iter().all(|&bp| dom.dominates(eb, bp)) {
            continue;
        }
        let Some(term) = eb.deref(ctx).get_terminator(ctx) else {
            continue;
        };
        if !Operation::is_op::<CondBrOp>(term, ctx) {
            continue;
        }
        let t_dst = term.deref(ctx).get_successor(ctx, 0);
        let f_dst = term.deref(ctx).get_successor(ctx, 1);
        let in_t = bset.contains(&t_dst);
        let in_f = bset.contains(&f_dst);
        if in_t == in_f {
            continue;
        }
        let mut cond = term.deref(ctx).get_operand(ctx, 0);
        let mut invert = false;
        if let Some(xop) = cond.defining_op()
            && Operation::is_op::<XorOp>(xop, ctx)
        {
            let a = xop.deref(ctx).get_operand(ctx, 0);
            let b = xop.deref(ctx).get_operand(ctx, 1);
            if const_int(ctx, st, b).is_some_and(|k| k & 1 == 1) {
                cond = a;
                invert = !invert;
            } else if const_int(ctx, st, a).is_some_and(|k| k & 1 == 1) {
                cond = b;
                invert = !invert;
            }
        }
        let Some(cop) = cond.defining_op() else {
            continue;
        };
        let Some(icmp) = Operation::get_op::<ICmpOp>(cop, ctx) else {
            continue;
        };
        let pred = icmp.predicate(ctx);
        let lhs = cop.deref(ctx).get_operand(ctx, 0);
        let rhs = cop.deref(ctx).get_operand(ctx, 1);

        let (iv_on_left, cmp_delta, bound_raw) = if let Some(d) = delta_of(lhs) {
            (true, d, rhs)
        } else if let Some(d) = delta_of(rhs) {
            (false, d, lhs)
        } else {
            continue;
        };
        let bound_v = resolve_bound_val(ctx, st, dom, h, bset, entry_preds, bound_raw);

        match domain {
            IvDomain::Int { w, v0, step } => {
                let Some(bound) = const_int(ctx, st, bound_v) else {
                    continue;
                };
                let mut n = 0usize;
                let mut found = false;
                while n <= MAX_TRIPS {
                    let Some(cur) = (n as i128)
                        .checked_mul(*step)
                        .and_then(|s| v0.checked_add(s))
                        .and_then(|x| x.checked_add(cmp_delta))
                    else {
                        break;
                    };
                    let (lx, rx) = if iv_on_left { (cur, bound) } else { (bound, cur) };
                    let mut bit = eval_int_icmp(&pred, lx, rx, *w);
                    if invert {
                        bit = !bit;
                    }
                    let cont = if bit { in_t } else { in_f };
                    if !cont {
                        found = true;
                        break;
                    }
                    n += 1;
                }
                if found {
                    return Some(n + 1);
                }
            }
            IvDomain::Ptr {
                base,
                off0,
                step,
                obj_size,
            } => {
                let Ok(cmp_d64) = i64::try_from(cmp_delta) else {
                    continue;
                };
                let Some((b_base, bound_off, _)) = ptr_obj_off(ctx, st, bound_v) else {
                    continue;
                };
                if b_base != *base || bound_off < 0 || (bound_off as u64) > *obj_size {
                    continue;
                }
                let mut n = 0usize;
                let mut ok = true;
                let mut found = false;
                while n <= MAX_TRIPS {
                    let Some(raw_off) = (n as i64)
                        .checked_mul(*step)
                        .and_then(|s| off0.checked_add(s))
                    else {
                        ok = false;
                        break;
                    };
                    if raw_off < 0 || (raw_off as u64) > *obj_size {
                        ok = false;
                        break;
                    }
                    let Some(cmp_off) = raw_off.checked_add(cmp_d64) else {
                        ok = false;
                        break;
                    };
                    let (lx, rx) = if iv_on_left {
                        (cmp_off, bound_off)
                    } else {
                        (bound_off, cmp_off)
                    };
                    let Some(mut bit) = eval_ptr_icmp(&pred, lx, rx, *obj_size) else {
                        ok = false;
                        break;
                    };
                    if invert {
                        bit = !bit;
                    }
                    let cont = if bit { in_t } else { in_f };
                    if !cont {
                        found = true;
                        break;
                    }
                    n += 1;
                }
                if ok && found {
                    return Some(n + 1);
                }
            }
        }
    }
    None
}

fn def_block_of(ctx: &Context, v: Value) -> Option<Ptr<BasicBlock>> {
    if let Some(op) = v.defining_op() {
        return op.deref(ctx).get_parent_block();
    }
    v.defining_block()
}

/// Plan LCSSA exit-cone threading for any SSA value defined inside `bset`
/// that has direct uses in reachable blocks outside `bset`.
fn plan_lcssa_repair(
    ctx: &Context,
    st: &State,
    dom: &Dom,
    f: Ptr<Operation>,
    body: &[Ptr<BasicBlock>],
    bset: &FxHashSet<Ptr<BasicBlock>>,
    landing: &FxHashSet<Ptr<BasicBlock>>,
) -> Option<(
    Vec<(Ptr<BasicBlock>, Vec<Value>)>,
    Vec<(Ptr<Operation>, usize, Ptr<BasicBlock>)>,
)> {
    let mut uses: FxHashMap<Ptr<BasicBlock>, FxHashSet<Value>> = FxHashMap::default();
    let mut preds_map: FxHashMap<Ptr<BasicBlock>, Vec<(Ptr<BasicBlock>, Ptr<Operation>, usize)>> =
        FxHashMap::default();

    for b in blocks(ctx, f) {
        if !dom.contains(b) {
            continue;
        }
        if let Some(t) = b.deref(ctx).get_terminator(ctx) {
            for (si, s) in t.deref(ctx).successors(ctx).enumerate() {
                preds_map.entry(s).or_default().push((b, t, si));
            }
        }
        if bset.contains(&b) {
            continue;
        }
        for op in ops(ctx, b) {
            for v in op.deref(ctx).operands(ctx) {
                if def_block_of(ctx, v).is_some_and(|db| bset.contains(&db)) {
                    uses.entry(b).or_default().insert(v);
                }
            }
        }
    }
    if uses.is_empty() {
        return Some((Vec::new(), Vec::new()));
    }
    // A promoted slot is SSA variables in lowering, with no address: it
    // cannot ride a block argument out of the loop (image-webp's
    // `predict_4x4`: an inlined callee's slots read again on a panic exit).
    if uses.values().flatten().any(|v| st.promoted.contains(*v)) {
        return None;
    }

    let mut reach_need: FxHashSet<Ptr<BasicBlock>> = uses.keys().copied().collect();
    {
        let mut w: Vec<Ptr<BasicBlock>> = reach_need.iter().copied().collect();
        while let Some(x) = w.pop() {
            if let Some(ps) = preds_map.get(&x) {
                for &(pb, _, _) in ps {
                    if !bset.contains(&pb) && reach_need.insert(pb) {
                        w.push(pb);
                    }
                }
            }
        }
    }

    let mut wl: Vec<Ptr<BasicBlock>> = Vec::new();
    let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    for &b in body {
        if let Some(t) = b.deref(ctx).get_terminator(ctx) {
            for s in t.deref(ctx).successors(ctx) {
                if !bset.contains(&s) && seen.insert(s) {
                    wl.push(s);
                }
            }
        }
    }

    let mut budget = MAX_CONE_BLOCKS;
    let mut cone: Vec<Ptr<BasicBlock>> = Vec::new();
    let mut need: FxHashMap<Ptr<BasicBlock>, FxHashSet<Value>> = FxHashMap::default();
    let mut succs: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    while let Some(x) = wl.pop() {
        if !reach_need.contains(&x) {
            continue;
        }
        if budget == 0 || landing.contains(&x) {
            return None;
        }
        budget -= 1;
        cone.push(x);
        if let Some(us) = uses.get(&x) {
            need.entry(x).or_default().extend(us.iter().copied());
        }
        let mut xsuccs = Vec::new();
        if let Some(t) = x.deref(ctx).get_terminator(ctx) {
            for s in t.deref(ctx).successors(ctx) {
                if !bset.contains(&s) {
                    xsuccs.push(s);
                    if seen.insert(s) {
                        wl.push(s);
                    }
                }
            }
        }
        succs.insert(x, xsuccs);
    }

    // Check every block in `uses` was reached in `cone`.
    if uses.keys().any(|b| !cone.contains(b)) {
        return None;
    }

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

    let mut repair_edges: Vec<(Ptr<Operation>, usize, Ptr<BasicBlock>)> = Vec::new();
    for (&x, ns) in &need {
        if ns.is_empty() {
            continue;
        }
        let Some(ps) = preds_map.get(&x) else {
            return None;
        };
        for &(pb, term, si) in ps {
            let dyn_op = Operation::get_op_dyn(term, ctx);
            if op_cast::<dyn BranchOpInterface>(&*dyn_op).is_none() {
                return None;
            }
            if bset.contains(&pb) {
                for &v in ns {
                    let db = def_block_of(ctx, v)?;
                    if !dom.dominates(db, pb) {
                        return None;
                    }
                }
                repair_edges.push((term, si, x));
            } else if cone.contains(&pb) {
                repair_edges.push((term, si, x));
            } else {
                return None;
            }
        }
    }

    let mut repair = Vec::new();
    for &x in &cone {
        let Some(ns) = need.get(&x) else {
            continue;
        };
        if ns.is_empty() {
            continue;
        }
        let mut list: Vec<Value> = ns.iter().copied().collect();
        list.sort_by_key(|v| v.uid());
        repair.push((x, list));
    }
    Some((repair, repair_edges))
}

fn apply_lcssa_repair(
    ctx: &mut Context,
    bset: &FxHashSet<Ptr<BasicBlock>>,
    repair: &[(Ptr<BasicBlock>, Vec<Value>)],
    repair_edges: &[(Ptr<Operation>, usize, Ptr<BasicBlock>)],
) {
    if repair.is_empty() {
        return;
    }
    let mut pof: FxHashMap<(Ptr<BasicBlock>, Value), Value> = FxHashMap::default();
    for (x, vs) in repair {
        for &v in vs {
            let ty = v.get_type(ctx);
            let idx = BasicBlock::push_argument(*x, ctx, ty);
            let nv = x.deref(ctx).get_argument(ctx, idx);
            pof.insert((*x, v), nv);
        }
    }
    for (x, vs) in repair {
        let targets: FxHashSet<Value> = vs.iter().copied().collect();
        for op in ops(ctx, *x) {
            let old_opds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
            if old_opds.iter().any(|v| targets.contains(v)) {
                let new_opds: Vec<Value> = old_opds
                    .into_iter()
                    .map(|v| {
                        if targets.contains(&v) {
                            pof[&(*x, v)]
                        } else {
                            v
                        }
                    })
                    .collect();
                Operation::set_operands(op, ctx, new_opds);
            }
        }
    }
    let repair_map: FxHashMap<Ptr<BasicBlock>, &[Value]> =
        repair.iter().map(|(b, vs)| (*b, vs.as_slice())).collect();
    for &(term, si, x) in repair_edges {
        let src = term.deref(ctx).get_parent_block().unwrap();
        let vs = repair_map[&x];
        for &v in vs {
            let arg = if bset.contains(&src) {
                v
            } else {
                pof[&(src, v)]
            };
            let dyn_op = Operation::get_op_dyn(term, ctx);
            op_cast::<dyn BranchOpInterface>(&*dyn_op)
                .unwrap()
                .add_successor_operand(ctx, si, arg);
        }
    }
}

/// True when `ptr` — a load/store address inside the loop — is an
/// IV-dependent access into memory that does not resolve to a constant
/// object or alloca: the streaming shape `loopvec` turns into SIMD at the
/// CLIF level. Fully unrolling such a loop scalarizes it past recovery
/// (there is no SLP vectorizer), a measured ~11% loss on a 16-trip f64
/// matmul kernel, while exposing no constant folding: the pass's wins come
/// from loops over constant tables, whose GEP base chain bottoms out in a
/// resolvable object and which this test therefore leaves alone.
fn iv_runtime_stream(
    ctx: &Context,
    st: &State,
    iv_kind: &IvKind,
    domain: &IvDomain,
    h: Ptr<BasicBlock>,
    ptr: Value,
) -> bool {
    // The IV's in-loop manifestation: the header argument, or a
    // pre/post-update slot load.
    let is_iv = |v: Value| -> bool {
        match iv_kind {
            IvKind::HeaderArg { param_idx, .. } => v == h.deref(ctx).get_argument(ctx, *param_idx),
            IvKind::Slot {
                pre_loads,
                post_loads,
                ..
            } => v
                .defining_op()
                .is_some_and(|op| pre_loads.contains(&op) || post_loads.contains(&op)),
        }
    };
    // Walk the GEP base chain to the outermost object expression.
    let mut base = ptr;
    for _ in 0..16 {
        let Some(op) = base.defining_op() else {
            break;
        };
        if Operation::is_op::<GetElementPtrOp>(op, ctx) {
            base = op.deref(ctx).get_operand(ctx, 0);
        } else {
            break;
        }
    }
    if ptr_obj_off(ctx, st, base).is_some() {
        return false;
    }
    // A loop-carried pointer cursor (`for x in table.iter()`) is itself the
    // base of its loads, and its domain only exists when the pass resolved
    // the cursor's initial value to a constant object or alloca — the
    // constload win case, not a runtime stream.
    if matches!(domain, IvDomain::Ptr { .. }) && is_iv(base) {
        return false;
    }
    // Is the address arithmetic IV-dependent? Follow operands of the
    // arithmetic ops that form subscripts, looking for the IV.
    let mut wl = vec![ptr];
    let mut seen: FxHashSet<Value> = FxHashSet::default();
    while let Some(v) = wl.pop() {
        if !seen.insert(v) || seen.len() > 32 {
            continue;
        }
        if is_iv(v) {
            return true;
        }
        let Some(op) = v.defining_op() else {
            continue;
        };
        if Operation::is_op::<GetElementPtrOp>(op, ctx)
            || Operation::is_op::<AddOp>(op, ctx)
            || Operation::is_op::<SubOp>(op, ctx)
            || Operation::is_op::<MulOp>(op, ctx)
            || Operation::is_op::<ShlOp>(op, ctx)
            || Operation::is_op::<SExtOp>(op, ctx)
            || Operation::is_op::<ZExtOp>(op, ctx)
            || Operation::is_op::<TruncOp>(op, ctx)
        {
            for i in 0..op.deref(ctx).get_num_operands() {
                wl.push(op.deref(ctx).get_operand(ctx, i));
            }
        }
    }
    false
}

/// Scan the loop body for IV-dependent streaming memory accesses through
/// runtime memory; unrolling such loops forecloses CLIF vectorization.
fn loop_has_runtime_stream(
    ctx: &Context,
    st: &State,
    iv_kind: &IvKind,
    domain: &IvDomain,
    h: Ptr<BasicBlock>,
    body: &[Ptr<BasicBlock>],
) -> bool {
    for &b in body {
        for op in ops(ctx, b) {
            let addr = if Operation::is_op::<LoadOp>(op, ctx) {
                Some(op.deref(ctx).get_operand(ctx, 0))
            } else if Operation::is_op::<StoreOp>(op, ctx) {
                Some(op.deref(ctx).get_operand(ctx, 1))
            } else {
                None
            };
            if let Some(ptr) = addr
                && iv_runtime_stream(ctx, st, iv_kind, domain, h, ptr)
            {
                return true;
            }
        }
    }
    false
}

fn detect_one_loop(
    ctx: &Context,
    st: &State,
    pure: &Pure,
    f: Ptr<Operation>,
    landing: &FxHashSet<Ptr<BasicBlock>>,
) -> Option<LoopPlan> {
    let bs = blocks(ctx, f);
    let &entry = bs.first()?;
    let dom = Dom::new(ctx, st, f)?;

    let mut preds_map: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    for &b in &bs {
        if !dom.contains(b) {
            continue;
        }
        for s in crate::domcheck::succs(ctx, st, b) {
            preds_map.entry(s).or_default().push(b);
        }
    }

    // Process headers bottom-up in reverse RPO so innermost loops unroll first.
    for &h in dom.order.iter().rev() {
        if h == entry || landing.contains(&h) {
            continue;
        }
        let Some(hpreds) = preds_map.get(&h) else {
            continue;
        };
        let mut back_preds = Vec::new();
        let mut entry_preds = Vec::new();
        for &p in hpreds {
            if dom.dominates(h, p) {
                if !back_preds.contains(&p) {
                    back_preds.push(p);
                }
            } else if !entry_preds.contains(&p) {
                entry_preds.push(p);
            }
        }
        if back_preds.is_empty() || entry_preds.is_empty() {
            continue;
        }
        // Reject if any unreachable block still has a CFG edge into `h`.
        if h.preds(ctx).into_iter().any(|p| !dom.contains(p)) {
            continue;
        }

        // Gather natural loop blocks backward from `back_preds`.
        let mut bset: FxHashSet<Ptr<BasicBlock>> = [h].into_iter().collect();
        let mut wl = back_preds.clone();
        let mut valid_cfg = true;
        while let Some(b) = wl.pop() {
            if bset.len() > MAX_LOOP_BLOCKS {
                valid_cfg = false;
                break;
            }
            if !dom.dominates(h, b) {
                valid_cfg = false;
                break;
            }
            if !bset.insert(b) {
                continue;
            }
            if let Some(ps) = preds_map.get(&b) {
                wl.extend(ps.iter().copied());
            }
        }
        if !valid_cfg || bset.len() > MAX_LOOP_BLOCKS {
            continue;
        }
        // Recompute `entry_preds` / `back_preds` cleanly against `bset`.
        entry_preds.retain(|p| !bset.contains(p));
        if entry_preds.is_empty() {
            continue;
        }
        if bset
            .iter()
            .any(|&b| landing.contains(&b) || b.preds(ctx).into_iter().any(|p| !dom.contains(p)))
        {
            continue;
        }
        for &b in &bset {
            if b != h
                && preds_map
                    .get(&b)
                    .into_iter()
                    .flatten()
                    .any(|p| !bset.contains(p))
            {
                valid_cfg = false;
                break;
            }
        }
        if !valid_cfg {
            continue;
        }

        // Require `body` minus `* -> h` back-edges to be a DAG (innermost,
        // reducible loop with at most one visit per block per trip).
        let Some(body) = dag_check_and_order(ctx, h, &bset) else {
            continue;
        };

        // Validate ops in `body` and count active non-terminator ops.
        let mut body_ops = 0usize;
        let mut candidate_slots: Vec<Value> = Vec::new();
        for &b in &body {
            let bops = ops(ctx, b);
            let Some((&term, rest)) = bops.split_last() else {
                valid_cfg = false;
                break;
            };
            if !(Operation::is_op::<BrOp>(term, ctx)
                || Operation::is_op::<CondBrOp>(term, ctx)
                || Operation::is_op::<SwitchOp>(term, ctx)
                || Operation::is_op::<ReturnOp>(term, ctx)
                || Operation::is_op::<UnreachableOp>(term, ctx))
            {
                valid_cfg = false;
                break;
            }
            for &op in rest {
                if st.invokes.contains(op) || op.deref(ctx).num_regions() != 0 {
                    valid_cfg = false;
                    break;
                }
                if st.intrinsics.get(op).map(|s| s.as_str()) == Some("pliron.eh.rethrow") {
                    valid_cfg = false;
                    break;
                }
                if Operation::is_op::<StoreOp>(op, ctx) {
                    let dst = op.deref(ctx).get_operand(ctx, 1);
                    if st.promoted.contains(dst) && !candidate_slots.contains(&dst) {
                        candidate_slots.push(dst);
                    }
                }
                if is_lifetime_intrinsic(st, op) {
                    continue;
                }
                if op.deref(ctx).get_num_results() == 1
                    && !op.deref(ctx).get_result(ctx, 0).is_used(ctx)
                    && pure.erasable(ctx, st, op)
                {
                    continue;
                }
                body_ops += 1;
            }
            if !valid_cfg || body_ops > MAX_BODY_OPS {
                valid_cfg = false;
                break;
            }
        }
        if !valid_cfg {
            continue;
        }

        // Try promoted-slot IVs first, then SSA header block-argument IVs.
        let mut found_iv: Option<(IvKind, IvDomain, usize)> = None;
        for slot in candidate_slots {
            if let Some((kind, dom_iv)) =
                detect_slot_iv(ctx, st, &dom, h, &bset, &entry_preds, &back_preds, slot)
                && let Some(clones) = find_trip_clones(
                    ctx,
                    st,
                    &dom,
                    h,
                    &body,
                    &bset,
                    &entry_preds,
                    &back_preds,
                    &kind,
                    &dom_iv,
                )
            {
                found_iv = Some((kind, dom_iv, clones));
                break;
            }
        }
        if found_iv.is_none() {
            let nargs = h.deref(ctx).get_num_arguments();
            for pi in 0..nargs {
                if let Some((kind, dom_iv)) =
                    detect_header_arg_iv(ctx, st, h, &entry_preds, &back_preds, pi)
                    && let Some(clones) = find_trip_clones(
                        ctx,
                        st,
                        &dom,
                        h,
                        &body,
                        &bset,
                        &entry_preds,
                        &back_preds,
                        &kind,
                        &dom_iv,
                    )
                {
                    found_iv = Some((kind, dom_iv, clones));
                    break;
                }
            }
        }
        let Some((iv_kind, domain, clones)) = found_iv else {
            continue;
        };
        if body_ops.saturating_mul(clones) > MAX_TOTAL_CLONED_OPS {
            continue;
        }
        if loop_has_runtime_stream(ctx, st, &iv_kind, &domain, h, &body) {
            continue;
        }

        let Some((repair, repair_edges)) = plan_lcssa_repair(ctx, st, &dom, f, &body, &bset, landing) else {
            continue;
        };

        return Some(LoopPlan {
            h,
            body,
            entry_preds,
            back_preds,
            iv_kind,
            domain,
            clones,
            repair,
            repair_edges,
        });
    }
    None
}

fn make_iv_value(
    ctx: &mut Context,
    st: &mut State,
    domain: &IvDomain,
    ty: TypeHandle,
    step_idx: usize,
) -> Value {
    match domain {
        IvDomain::Int { w: _, v0, step } => {
            let val = v0.wrapping_add((step_idx as i128).wrapping_mul(*step));
            mk_const(ctx, st, ty, ConstVal::Bits(val as u128))
        }
        IvDomain::Ptr {
            base,
            off0,
            step,
            obj_size: _,
        } => {
            let off = off0 + (step_idx as i64) * (*step);
            match base {
                PtrBase::Global(sym) => mk_const(
                    ctx,
                    st,
                    ty,
                    ConstVal::Sym {
                        sym: sym.clone(),
                        off,
                    },
                ),
                // Insert immediately after `a`'s defining `AllocaOp` so `a + off`
                // has the exact same dominance scope as `a` even when `a` lives
                // in an inlined non-entry block rather than the function entry.
                PtrBase::Alloca(a) => {
                    let after_a = a
                        .defining_op()
                        .and_then(|op| op.get_next(ctx))
                        .expect("AllocaOp must precede a block terminator");
                    ptr_plus(ctx, st, *a, off as u64, after_a)
                }
            }
        }
    }
}

fn copy_clone_side_tables(
    ctx: &mut Context,
    st: &mut State,
    body: &[Ptr<BasicBlock>],
    body_ops: &[(Ptr<BasicBlock>, Vec<Ptr<Operation>>)],
    map: &IrMapping,
    clones: usize,
) {
    let remap = |r: Ptr<BasicBlock>| map.lookup_block(r).unwrap_or(r);
    let scale = |c: u64| {
        if c == 0 {
            0
        } else {
            (c / clones.max(1) as u64).max(1)
        }
    };

    for &b in body {
        let nb = map.lookup_block(b).unwrap();
        if let Some(&r) = st.region_blocks.get(b) {
            st.region_blocks.insert(nb, remap(r));
        }
        if let Some(&pr) = st.region_parent.get(b) {
            st.region_parent.insert(nb, remap(pr));
        }
        if let Some(&cnt) = st.prof_bcount.get(b) {
            st.prof_bcount.insert(nb, scale(cnt));
        }
        let bargs: Vec<Value> = b.deref(ctx).arguments(ctx).collect();
        for arg in bargs {
            if let Some(narg) = map.lookup_value(arg) {
                copy_value_tables(ctx, st, arg, narg, map);
            }
        }
    }

    // Two passes on values so `lt_slices` can resolve slice `Value`s already
    // mapped in `map`.
    for (_, os) in body_ops {
        for &op in os {
            let nop = map.lookup_op(op).unwrap();
            let res_pairs: Vec<(Value, Value)> =
                op.deref(ctx).results(ctx).zip(nop.deref(ctx).results(ctx)).collect();
            for (v, nv) in res_pairs {
                copy_value_tables(ctx, st, v, nv, map);
            }
            if let Some(ci) = st.calls.get(op).cloned() {
                st.calls.insert(nop, ci);
            }
            if let Some(&node) = st.inline_hist.get(op) {
                st.inline_hist.insert(nop, node);
            }
            if !st.icp_calls.is_empty()
                && let Some(r) = st.icp_calls.get(&op).cloned()
            {
                st.icp_calls.insert(nop, r);
            }
            if let Some(iname) = st.intrinsics.get(op).cloned() {
                st.intrinsics.insert(nop, iname);
            }
            if let Some(k) = st.rmw.get(op).cloned() {
                st.rmw.insert(nop, k);
            }
            if let Some(&e) = st.expect.get(op) {
                st.expect.insert(nop, e);
            }
            if let Some(pe) = st.prof_edges.get(op) {
                let scaled = pe.iter().map(|&c| scale(c)).collect();
                st.prof_edges.insert(nop, scaled);
            }
            if st.volatile.contains(op) {
                st.volatile.insert(nop);
            }
            if st.nonnull.contains(op) {
                st.nonnull.insert(nop);
            }
            if st.inbounds.contains(op) {
                st.inbounds.insert(nop);
            }
            if st.invariant.contains(op) {
                st.invariant.insert(nop);
            }
            if let Some(&r) = st.frozen_loads.get(op) {
                st.frozen_loads.insert(nop, remap(r));
            }
        }
    }
}

fn copy_value_tables(
    ctx: &mut Context,
    st: &mut State,
    v: Value,
    nv: Value,
    map: &IrMapping,
) {
    let remap = |r: Ptr<BasicBlock>| map.lookup_block(r).unwrap_or(r);
    if let Some(&al) = st.allocas.get(v) {
        st.allocas.insert(nv, al);
        if let Some(d) = st.dbg.as_deref_mut()
            && let Some(&g) = d.alloca_decls.get(&v)
        {
            d.alloca_decls.insert(nv, g);
        }
    }
    if let Some(&pty) = st.promoted.get(v) {
        st.promoted.insert(nv, pty);
    }
    if let Some(sl) = st.lt_slices.get(v) {
        let nsl: Vec<Value> = sl.iter().filter_map(|&x| map.lookup_value(x)).collect();
        if !nsl.is_empty() {
            st.lt_slices.insert(nv, nsl);
        }
    }
    if let Some(&root) = st.lt_root.get(v) {
        st.lt_root.insert(nv, map.lookup_value(root).unwrap_or(root));
    }
    if let Some(cv) = st.consts.get(v).cloned() {
        st.consts.insert(nv, cv);
    }
    if let Some(rf) = st.region_frozen.get(v) {
        let nrf: Vec<_> = rf.iter().map(|&(s, b, r)| (s, b, remap(r))).collect();
        st.frozen_regions.extend(nrf.iter().map(|x| x.2));
        st.region_frozen.insert(nv, nrf);
    }
    if let Some(rna) = st.region_noalias.get(v).cloned() {
        st.region_noalias.insert(nv, rna);
    }
    if let Some(rfo) = st.region_frozen_op.get(v) {
        let nrfo: Vec<_> = rfo.iter().map(|&(b, r)| (b, remap(r))).collect();
        st.frozen_regions.extend(nrfo.iter().map(|x| x.1));
        st.region_frozen_op.insert(nv, nrfo);
    }
    if let Some(&m) = st.nnargs.get(v) {
        st.nnargs.insert(nv, m);
    }
    if st.dbg.is_some() {
        let mut notes = ctx.dbg_notes.borrow_mut();
        if let Some(ids) = notes.get(&v).cloned() {
            notes.entry(nv).or_default().extend(ids);
        }
    }
}

fn retarget_block_edges(
    ctx: &mut Context,
    blk: Ptr<BasicBlock>,
    from: Ptr<BasicBlock>,
    to: Ptr<BasicBlock>,
) {
    let Some(term) = blk.deref(ctx).get_terminator(ctx) else {
        return;
    };
    let idxs: Vec<usize> = term
        .deref(ctx)
        .successors(ctx)
        .enumerate()
        .filter_map(|(i, s)| (s == from).then_some(i))
        .collect();
    for i in idxs {
        Operation::replace_successor(term, ctx, i, to);
    }
}

fn apply_loop_plan(ctx: &mut Context, st: &mut State, f: Ptr<Operation>, plan: &LoopPlan) {
    let bset: FxHashSet<Ptr<BasicBlock>> = plan.body.iter().copied().collect();
    apply_lcssa_repair(ctx, &bset, &plan.repair, &plan.repair_edges);

    let region = f.deref(ctx).get_region(ctx, 0);
    let body_ops: Vec<(Ptr<BasicBlock>, Vec<Ptr<Operation>>)> =
        plan.body.iter().map(|&b| (b, ops(ctx, b))).collect();

    let mut maps: Vec<IrMapping> = Vec::with_capacity(plan.clones);
    let mut rw = IRRewriter::<DummyListener>::default();
    for _ in 0..plan.clones {
        let mut map = IrMapping::new();
        clone_blocks_into(&plan.body, region, ctx, &mut rw, &mut map);
        copy_clone_side_tables(ctx, st, &plan.body, &body_ops, &map, plan.clones);
        maps.push(map);
    }

    // Substitute constant IV values per clone.
    for (c, map) in maps.iter().enumerate() {
        match &plan.iv_kind {
            IvKind::Slot {
                ty,
                pre_loads,
                post_loads,
            } => {
                let v_pre = make_iv_value(ctx, st, &plan.domain, *ty, c);
                for &ld in pre_loads {
                    let cld = map.lookup_op(ld).unwrap();
                    let r = cld.deref(ctx).get_result(ctx, 0);
                    r.replace_all_uses_with(ctx, &v_pre);
                    st.nonnull.remove(cld);
                    st.invariant.remove(cld);
                    st.frozen_loads.remove(cld);
                    st.volatile.remove(cld);
                    Operation::erase(cld, ctx);
                }
                if !post_loads.is_empty() {
                    let v_post = make_iv_value(ctx, st, &plan.domain, *ty, c + 1);
                    for &ld in post_loads {
                        let cld = map.lookup_op(ld).unwrap();
                        let r = cld.deref(ctx).get_result(ctx, 0);
                        r.replace_all_uses_with(ctx, &v_post);
                        st.nonnull.remove(cld);
                        st.invariant.remove(cld);
                        st.frozen_loads.remove(cld);
                        st.volatile.remove(cld);
                        Operation::erase(cld, ctx);
                    }
                }
            }
            IvKind::HeaderArg { param_idx, ty } => {
                let kv = make_iv_value(ctx, st, &plan.domain, *ty, c);
                let ch = map.lookup_block(plan.h).unwrap();
                let arg = ch.deref(ctx).get_argument(ctx, *param_idx);
                arg.replace_all_uses_with(ctx, &kv);
            }
        }
    }

    // Chain back-edges: copy_c[back] -> copy_{c+1}[h] (or original `h` for last copy).
    for c in 0..plan.clones {
        let cur_h = maps[c].lookup_block(plan.h).unwrap();
        let next_h = if c + 1 < plan.clones {
            maps[c + 1].lookup_block(plan.h).unwrap()
        } else {
            plan.h
        };
        for &bp in &plan.back_preds {
            let cbp = maps[c].lookup_block(bp).unwrap();
            retarget_block_edges(ctx, cbp, cur_h, next_h);
        }
    }

    // Redirect outside entry predecessors into copy_0[h].
    let first_h = maps[0].lookup_block(plan.h).unwrap();
    for &ep in &plan.entry_preds {
        retarget_block_edges(ctx, ep, plan.h, first_h);
    }
}

/// Erase promoted scalar allocas that have no remaining reads (only
/// non-volatile stores as destination pointer and lifetime markers).
fn erase_write_only_promoted_allocas(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) {
    for al in crate::sroa::allocas(ctx, f) {
        let a = al.deref(ctx).get_result(ctx, 0);
        if !st.promoted.contains(a) {
            continue;
        }
        let mut dead_ops = Vec::new();
        let mut write_only = true;
        for u in a.uses_iter(ctx) {
            let op = u.user_op();
            if st.volatile.contains(op) {
                write_only = false;
                break;
            }
            if Operation::is_op::<StoreOp>(op, ctx) && u.find_index(ctx) == 1 {
                dead_ops.push(op);
            } else if Operation::is_op::<CallIntrinsicOp>(op, ctx) && is_lifetime_intrinsic(st, op)
            {
                dead_ops.push(op);
            } else {
                write_only = false;
                break;
            }
        }
        if !write_only {
            continue;
        }
        for op in dead_ops {
            st.intrinsics.remove(op);
            Operation::erase(op, ctx);
        }
        st.allocas.remove(a);
        st.promoted.remove(a);
        st.lt_root.remove(a);
        Operation::erase(al, ctx);
    }
}

/// Unroll bounded constant-trip natural loops in `f` and simplify the exposed
/// constant loads and branches. Returns the number of unrolled loops.
pub fn run_fn(
    ctx: &mut Context,
    st: &mut State,
    pure: &Pure,
    images: &mut crate::constload::ImageCache,
    f: Ptr<Operation>,
) -> usize {
    run_fn_with(ctx, st, pure, images, f, &mut None)
}

/// [`run_fn`] with the caller's landing-block set.
/// `landing`: every invoke's landing block (`st.invokes`' values), the
/// set the loop scan refuses. It was collected per scan, a pass over all
/// of the CGU's invokes for each function with a loop; now the caller
/// keeps it while `st` is unchanged and `run_fn` drops it once it has
/// rewritten anything (an unroll and its cleanups).
pub fn run_fn_with(
    ctx: &mut Context,
    st: &mut State,
    pure: &Pure,
    images: &mut crate::constload::ImageCache,
    f: Ptr<Operation>,
    landing: &mut Option<FxHashSet<Ptr<BasicBlock>>>,
) -> usize {
    if !crate::cleanup::has_loop(ctx, f) {
        return 0;
    }
    let bname = crate::bisect_name(st, f);
    let mut unrolled = 0usize;
    for _ in 0..MAX_LOOPS_PER_FN {
        let land = landing.get_or_insert_with(|| st.invokes.values_unordered().map(|&(b, _)| b).collect());
        let Some(plan) = detect_one_loop(ctx, st, pure, f, land) else {
            break;
        };
        *landing = None;
        if !crate::bisect_in("irunroll", &bname) {
            break;
        }
        apply_loop_plan(ctx, st, f, &plan);
        unrolled += 1;

        for _ in 0..2 {
            let mut changed = 0;
            if crate::pass_enabled("PLIRON_CONSTLOAD") {
                changed += crate::constload::run_fn(ctx, st, f, images);
            }
            changed += crate::cleanup::fold_const_ops(ctx, st, f);
            if crate::pass_enabled("PLIRON_INSTCOMBINE") {
                changed += crate::instcombine::run_one(ctx, st, f);
            }
            let brs = crate::cleanup::fold_branches(ctx, st, f);
            changed += brs;
            if crate::pass_enabled("PLIRON_PHISIMP") {
                changed += crate::phisimp::run_fn(ctx, st, f);
            }
            if changed == 0 {
                break;
            }
        }
        erase_write_only_promoted_allocas(ctx, st, f);
        // Do not call `cleanup::clean_fn` here: merging single-pred blocks
        // after unrolling previously ran only without debuginfo (because
        // `clean_fn` returned early under `st.dbg.is_some()`), duplicating
        // `Option::next`'s select/iadd/icmp chain into loop entry and latch
        // in `image::horizontal_sample` ahead of `jtr0` and suppressing
        // `jtr1`..`ivstep_derived` (+33.62M / +7.53% on x86-64 `popular-image`;
        // skipping it wins across `popular-10` with only `sha2` +0.21M / +0.19%).
    }
    unrolled
}

/// Run bounded constant-trip loop unrolling across all optimizable functions.
pub fn run(ctx: &mut Context, st: &mut State) -> usize {
    let funcs: Vec<Ptr<Operation>> = st
        .funcs
        .values()
        .map(|f| f.op)
        .filter(|&f| crate::opt_body(ctx, st, f))
        .collect();
    let pure = Pure::new();
    let mut images = crate::constload::ImageCache::default();
    let mut total = 0usize;
    let mut landing = None;
    for f in funcs {
        total += run_fn_with(ctx, st, &pure, &mut images, f, &mut landing);
    }
    if total > 0
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        tracing::info!(target: "pliron::stats", "irunroll {}: {total} loops unrolled", st.cgu);
    }
    total
}
