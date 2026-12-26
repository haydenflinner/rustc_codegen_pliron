//! Heap-to-stack allocation elision (`PLIRON_H2S=1`, default-off).
//!
//! Promotes a constant-size, constant-align `__rust_alloc` /
//! `__rust_alloc_zeroed` call paired with matching `__rust_dealloc` call(s)
//! in the same function to an entry-block `llvm.alloca`.
//!
//! Soundness invariants (all required; any failure rejects the candidate):
//! 1. **Plain calls only**: neither the alloc nor any matched dealloc is in
//!    `st.invokes`, `st.volatile`, or `st.rmw`.
//! 2. **Constant layout**: `size` is a compile-time constant in
//!    `1..=PLIRON_H2S_MAX` (default 4096) and `align` is a power of two in
//!    `1..=PLIRON_H2S_ALIGN_MAX` (default 64). Every matched `__rust_dealloc`
//!    must carry the exact same constant `size` and `align`.
//! 3. **Non-escaping exact-object closure**: derived values may only flow
//!    through `gep` (base operand), `bitcast` (ptr -> ptr), `freeze`
//!    (ptr -> ptr), and block params whose *every* reachable incoming edge
//!    already supplies an `exact_base` value. Allowed leaf uses are:
//!    - `load` (address operand 0)
//!    - `store` (address operand 1 only — never operand 0!)
//!    - non-volatile `llvm.memcpy`/`llvm.memmove` (dst/src 0 or 1),
//!      `llvm.memset` (dst 0), `llvm.lifetime.start`/`end` (ptr 1)
//!    - null checks on `exact_base` (`icmp eq/ne x, 0`, or `ptrtoint` whose
//!      *every* use is such an `icmp eq/ne _, 0`)
//!    - matched `__rust_dealloc(exact_base, size, align)` (operand 0)
//!    Everything else (calls, returns, selects, pointer-value stores,
//!    non-null comparisons, `ptrtoint` escaping, `gep` indices, volatiles,
//!    atomics, inline asm, unknown ops) is conservatively treated as an escape.
//! 4. **Paired, dominating dealloc**: at least one matched `__rust_dealloc`
//!    exists, and `alloc_op` dominates every matched `__rust_dealloc`.
//! 5. **No exit/unwind leak divergence**: no `return` or `resume` is reachable
//!    from `alloc_op` without passing through a matched `__rust_dealloc`.
//!    (If an unwind path lacks a matching cleanup `dealloc`, it would leak
//!    differently after stack promotion, so the candidate is rejected.)
//! 6. **No overlapping live instances (loop safety)**: `alloc_op` cannot reach
//!    itself without passing through a matched `__rust_dealloc`, and no
//!    non-`dealloc` use of any derived value is reachable after a matched
//!    `dealloc` without first passing through `alloc_op` again.
//! 7. **Zeroed semantics**: `__rust_alloc_zeroed` emits `llvm.memset(alloca, 0,
//!    size)` at the original `alloc_op` site (not only in the entry block),
//!    so loop iterations see fresh zeroed bytes.
//!
//! Complexity: linear in the function body per candidate; CFG and dominators
//! are built lazily at most once per function containing a candidate alloc.

use pliron::basic_block::BasicBlock;
use pliron::builtin::attributes::StringAttr;
use pliron::builtin::op_interfaces::BranchOpInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{Op, op_cast};
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::ICmpPredicateAttr;
use pliron_llvm::ops::{
    AllocaOp, BitcastOp, BrOp, CallIntrinsicOp, CallOp, CondBrOp, ExtractValueOp, FreezeOp,
    GetElementPtrOp, ICmpOp, InsertValueOp, LoadOp, PtrToIntOp, ReturnOp, StoreOp,
};
use pliron_llvm::types::{ArrayType, FuncType, PointerType, VoidType};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::domcheck::{self, Dom};
use crate::inline::{blocks, direct_callee, ops_into};
use crate::sroa::mk_const;
use crate::state::{ConstVal, State};
use crate::opt_body;

/// Exact-suffix match matching `nocapture::alloc_shim` (`__rust_alloc` etc.,
/// plain or v0-mangled under `__rustc`).
fn is_sym(sym: &str, name: &str) -> bool {
    sym == name || sym.strip_suffix(name).is_some_and(|p| p.ends_with('_'))
}

fn alloc_kind(sym: &str) -> Option<bool> {
    if is_sym(sym, "__rust_alloc") {
        Some(false)
    } else if is_sym(sym, "__rust_alloc_zeroed") {
        Some(true)
    } else {
        None
    }
}

fn is_unwind_resume(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    Operation::is_op::<CallOp>(op, ctx)
        && direct_callee(ctx, st, op).is_some_and(|c| c == "_Unwind_Resume" || c.ends_with("__Unwind_Resume"))
}

fn is_dealloc(sym: &str) -> bool {
    is_sym(sym, "__rust_dealloc")
}

fn const_bits(st: &State, v: Value) -> Option<u128> {
    match st.consts.get(v) {
        Some(ConstVal::Bits(b)) => Some(*b),
        _ => None,
    }
}

fn is_ptr_ty(ctx: &Context, v: Value) -> bool {
    v.get_type(ctx).deref(ctx).is::<PointerType>()
}

fn is_null_const(st: &State, v: Value) -> bool {
    matches!(st.consts.get(v), Some(ConstVal::Bits(0) | ConstVal::Zero))
}

fn null_cmp_kind(ctx: &Context, st: &State, op: Ptr<Operation>, lhs_or_rhs: Value) -> Option<bool> {
    let ic = Operation::get_op::<ICmpOp>(op, ctx)?;
    let pred = ic.predicate(ctx);
    let is_eq = match pred {
        ICmpPredicateAttr::EQ => true,
        ICmpPredicateAttr::NE => false,
        _ => return None,
    };
    let d = op.deref(ctx);
    if d.get_num_operands() != 2 {
        return None;
    }
    let a = d.get_operand(ctx, 0);
    let b = d.get_operand(ctx, 1);
    let other = if a == lhs_or_rhs {
        b
    } else if b == lhs_or_rhs {
        a
    } else {
        return None;
    };
    is_null_const(st, other).then_some(is_eq)
}

/// Precomputed per-function CFG data built once when a function has at least
/// one constant-size `__rust_alloc` / `__rust_alloc_zeroed` candidate.
struct FnCfg {
    entry: Ptr<BasicBlock>,
    blocks: Vec<Ptr<BasicBlock>>,
    blk_idx: FxHashMap<Ptr<BasicBlock>, usize>,
    succs: Vec<Vec<usize>>,
    preds: Vec<Vec<(usize, Ptr<Operation>, usize)>>, // (pred_bi, term_op, succ_slot)
    op_pos: FxHashMap<Ptr<Operation>, (usize, usize)>, // op -> (blk_idx, pos_in_blk)
    blk_ops: Vec<Vec<Ptr<Operation>>>,
    dom: Dom,
}

impl FnCfg {
    fn build(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<Self> {
        let dom = Dom::new(ctx, st, f)?;
        let bs = blocks(ctx, f);
        let entry = *bs.first()?;
        let mut blk_idx = FxHashMap::default();
        for (i, &b) in bs.iter().enumerate() {
            blk_idx.insert(b, i);
        }
        let n = bs.len();
        let mut succs = vec![Vec::new(); n];
        let mut preds = vec![Vec::new(); n];
        let mut blk_ops = vec![Vec::new(); n];
        let mut op_pos = FxHashMap::default();
        let mut sbuf = Vec::new();
        for (bi, &b) in bs.iter().enumerate() {
            ops_into(ctx, b, &mut blk_ops[bi]);
            for (pi, &op) in blk_ops[bi].iter().enumerate() {
                op_pos.insert(op, (bi, pi));
            }
            if !dom.contains(b) {
                continue;
            }
            sbuf.clear();
            domcheck::succs_into(ctx, st, b, &mut sbuf);
            for &s in &sbuf {
                if let Some(&si) = blk_idx.get(&s) {
                    succs[bi].push(si);
                }
            }
            if let Some(term) = b.deref(ctx).get_tail() {
                let d = term.deref(ctx);
                for (slot, s) in d.successors(ctx).enumerate() {
                    if let Some(&si) = blk_idx.get(&s) {
                        preds[si].push((bi, term, slot));
                    }
                }
            }
        }
        Some(FnCfg {
            entry,
            blocks: bs,
            blk_idx,
            succs,
            preds,
            op_pos,
            blk_ops,
            dom,
        })
    }

    fn op_dominates(&self, a: Ptr<Operation>, b: Ptr<Operation>) -> bool {
        let (Some(&(ab, ap)), Some(&(bb, bp))) = (self.op_pos.get(&a), self.op_pos.get(&b)) else {
            return false;
        };
        if ab == bb {
            ap < bp
        } else {
            self.dom.dominates(self.blocks[ab], self.blocks[bb])
        }
    }
}

struct Plan {
    alloc_op: Ptr<Operation>,
    alloc_val: Value,
    size: u64,
    align: u64,
    zeroed: bool,
    deallocs: Vec<Ptr<Operation>>,
    null_cmps: Vec<(Ptr<Operation>, bool)>, // (icmp_op, is_eq)
    dead_ptis: Vec<Ptr<Operation>>,
}

/// Analyze one `__rust_alloc` / `__rust_alloc_zeroed` candidate.
fn analyze_alloc(
    ctx: &Context,
    st: &State,
    cfg: &FnCfg,
    alloc_op: Ptr<Operation>,
    size: u64,
    align: u64,
    zeroed: bool,
) -> Option<Plan> {
    let alloc_val = alloc_op.deref(ctx).get_result(ctx, 0);
    if !is_ptr_ty(ctx, alloc_val) {
        return None;
    }

    let mut exact_base: FxHashSet<Value> = FxHashSet::default();
    let mut derived: FxHashSet<Value> = FxHashSet::default();
    let mut work: Vec<Value> = vec![alloc_val];
    let mut deallocs: Vec<Ptr<Operation>> = Vec::new();
    let mut dealloc_set: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    let mut null_cmps: Vec<(Ptr<Operation>, bool)> = Vec::new();
    let mut null_cmp_set: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    let mut dead_ptis: Vec<Ptr<Operation>> = Vec::new();
    let mut dead_pti_set: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    // Derived-use ops (excluding matched deallocs) for post-dealloc liveness check.
    let mut use_ops: Vec<Ptr<Operation>> = Vec::new();
    let mut use_op_set: FxHashSet<Ptr<Operation>> = FxHashSet::default();

    exact_base.insert(alloc_val);
    derived.insert(alloc_val);

    // Track pending block params so dead-null-arm checks are independent of
    // use-list iteration order.
    let mut queued_bps: FxHashSet<Value> = FxHashSet::default();
    let mut pending_bps: Vec<(Value, usize, usize)> = Vec::new(); // (bp, sbi, arg_idx)
    // Blocks provably unreachable once `alloc_op` is replaced by a non-null
    // `alloca` (only the unique target of a `cond_br` on `exact_base == 0`
    // or `exact_base != 0`, and blocks it dominates).
    let mut dead_roots: FxHashSet<usize> = FxHashSet::default();
    let is_dead_blk = |cfg: &FnCfg, dead_roots: &FxHashSet<usize>, bi: usize| -> bool {
        dead_roots
            .iter()
            .any(|&r| cfg.dom.dominates(cfg.blocks[r], cfg.blocks[bi]))
    };
    let record_dead_arm =
        |dead_roots: &mut FxHashSet<usize>, cmp_op: Ptr<Operation>, is_eq: bool| {
        if cmp_op.deref(ctx).get_num_results() != 1 {
            return;
        }
        let cr = cmp_op.deref(ctx).get_result(ctx, 0);
        for u in cr.uses_iter(ctx) {
            let cu = u.user_op();
            if u.find_index(ctx) != 0 || !Operation::is_op::<CondBrOp>(cu, ctx) {
                continue;
            }
            // If `is_eq` (`p == 0`), the true arm (succ 0) is dead.
            // If `!is_eq` (`p != 0`), the false arm (succ 1) is dead.
            let dead_slot = if is_eq { 0 } else { 1 };
            let Some(dest) = cu.deref(ctx).successors(ctx).nth(dead_slot) else {
                continue;
            };
            let Some(&dbi) = cfg.blk_idx.get(&dest) else {
                continue;
            };
            // Only provably dead if `dest`'s sole predecessor is `cu`
            // (and not a duplicate arm of the same `cond_br`).
            if cfg.preds[dbi].len() == 1 && cfg.preds[dbi][0].1 == cu {
                dead_roots.insert(dbi);
            }
        }
    };
    // Track exact-base values stored into aggregates via `insert_value`:
    // agg_val -> index path carrying an `exact_base` value.
    let mut agg_fields: FxHashMap<Value, Vec<u32>> = FxHashMap::default();
    let mut agg_work: Vec<Value> = Vec::new();
    let mut agg_seen: FxHashSet<Value> = FxHashSet::default();

    while !work.is_empty() || !pending_bps.is_empty() {
        let Some(v) = work.pop() else {
            // Re-try deferred block params once all currently known `null_cmps`
            // (and their provably-dead OOM arms) have been recorded.
            let mut next_pending = Vec::new();
            let mut progress = false;
            for (bp, sbi, k) in std::mem::take(&mut pending_bps) {
                if exact_base.contains(&bp) {
                    continue;
                }
                let mut all_ok = true;
                for &(pbi, term, slot) in &cfg.preds[sbi] {
                    if !cfg.dom.contains(cfg.blocks[pbi])
                        || is_dead_blk(cfg, &dead_roots, pbi)
                    {
                        continue;
                    }
                    let pdyn = Operation::get_op_dyn(term, ctx);
                    let Some(pbr) = op_cast::<dyn BranchOpInterface>(&*pdyn) else {
                        return None;
                    };
                    let pargs = pbr.successor_operands(ctx, slot);
                    let Some(&pa) = pargs.get(k) else {
                        return None;
                    };
                    if !exact_base.contains(&pa) {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    exact_base.insert(bp);
                    if derived.insert(bp) {
                        work.push(bp);
                    }
                    progress = true;
                } else {
                    next_pending.push((bp, sbi, k));
                }
            }
            if !progress {
                // At least one live predecessor passes a non-exact_base value.
                return None;
            }
            pending_bps = next_pending;
            continue;
        };
        let is_exact = exact_base.contains(&v);
        for uref in v.uses_iter(ctx) {
            let u = uref.user_op();
            let idx = uref.find_index(ctx);
            if st.volatile.contains(u) || st.rmw.get(u).is_some() {
                return None;
            }
            if !cfg.op_pos.contains_key(&u) {
                return None;
            }

            if Operation::is_op::<GetElementPtrOp>(u, ctx) {
                if idx != 0 {
                    return None;
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                if u.deref(ctx).get_num_results() == 1 {
                    let r = u.deref(ctx).get_result(ctx, 0);
                    if derived.insert(r) {
                        work.push(r);
                    }
                }
                continue;
            }

            if Operation::is_op::<BitcastOp>(u, ctx) || Operation::is_op::<FreezeOp>(u, ctx) {
                if idx != 0 || u.deref(ctx).get_num_results() != 1 {
                    return None;
                }
                let r = u.deref(ctx).get_result(ctx, 0);
                if !is_ptr_ty(ctx, r) {
                    return None;
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                if is_exact {
                    exact_base.insert(r);
                }
                if derived.insert(r) {
                    work.push(r);
                }
                continue;
            }

            if Operation::is_op::<LoadOp>(u, ctx) {
                if idx != 0 {
                    return None;
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                continue;
            }

            if Operation::is_op::<StoreOp>(u, ctx) {
                // Only safe as destination address (operand 1), never stored value (0)!
                if idx != 1 {
                    return None;
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                continue;
            }

            if let Some(intr) = st.intrinsics.get(u) {
                let ok = match intr.as_str() {
                    "llvm.memcpy" | "llvm.memmove" => idx == 0 || idx == 1,
                    "llvm.memset" => idx == 0,
                    "llvm.lifetime.start" | "llvm.lifetime.end" => {
                        u.deref(ctx).get_num_operands() == 2 && idx == 1
                    }
                    _ => false,
                };
                if !ok {
                    return None;
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                continue;
            }

            if Operation::is_op::<ICmpOp>(u, ctx) {
                if !is_exact {
                    return None;
                }
                let is_eq = null_cmp_kind(ctx, st, u, v)?;
                if null_cmp_set.insert(u) {
                    null_cmps.push((u, is_eq));
                    record_dead_arm(&mut dead_roots, u, is_eq);
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                continue;
            }

            if Operation::is_op::<PtrToIntOp>(u, ctx) {
                if !is_exact || idx != 0 || u.deref(ctx).get_num_results() != 1 {
                    return None;
                }
                let iv = u.deref(ctx).get_result(ctx, 0);
                // Every use of the integer result must be an equality check against 0.
                for iuse in iv.uses_iter(ctx) {
                    let iu = iuse.user_op();
                    if !cfg.op_pos.contains_key(&iu) {
                        return None;
                    }
                    let is_eq = null_cmp_kind(ctx, st, iu, iv)?;
                    if null_cmp_set.insert(iu) {
                        null_cmps.push((iu, is_eq));
                        record_dead_arm(&mut dead_roots, iu, is_eq);
                    }
                    if use_op_set.insert(iu) {
                        use_ops.push(iu);
                    }
                }
                if dead_pti_set.insert(u) {
                    dead_ptis.push(u);
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                continue;
            }

            // Track `exact_base` inserted into an aggregate when every use of
            // the aggregate is either another `insert_value` (at a disjoint
            // index path) or `extract_value`.
            if let Some(ins) = Operation::get_op::<InsertValueOp>(u, ctx) {
                if !is_exact || idx != 1 || u.deref(ctx).get_num_results() != 1 {
                    return None;
                }
                let path = ins.indices(ctx);
                let agg_r = u.deref(ctx).get_result(ctx, 0);
                agg_fields.insert(agg_r, path);
                if agg_seen.insert(agg_r) {
                    agg_work.push(agg_r);
                }
                if use_op_set.insert(u) {
                    use_ops.push(u);
                }
                // Walk aggregate uses inline so extracted fields join `work`
                // and `exact_base` before checking `preds` of any block params!
                while let Some(av) = agg_work.pop() {
                    let apath = agg_fields[&av].clone();
                    for ause in av.uses_iter(ctx) {
                        let au = ause.user_op();
                        let aidx = ause.find_index(ctx);
                        if !cfg.op_pos.contains_key(&au) {
                            return None;
                        }
                        if let Some(ex) = Operation::get_op::<ExtractValueOp>(au, ctx) {
                            if aidx != 0 || au.deref(ctx).get_num_results() != 1 {
                                return None;
                            }
                            let epath = ex.indices(ctx);
                            if epath == apath {
                                let ev = au.deref(ctx).get_result(ctx, 0);
                                if !is_ptr_ty(ctx, ev) {
                                    return None;
                                }
                                exact_base.insert(ev);
                                if derived.insert(ev) {
                                    work.push(ev);
                                }
                                if use_op_set.insert(au) {
                                    use_ops.push(au);
                                }
                            } else if epath.starts_with(&apath) || apath.starts_with(&epath) {
                                // Partial overlap on nested aggregate: refuse.
                                return None;
                            }
                        } else if let Some(ins2) = Operation::get_op::<InsertValueOp>(au, ctx) {
                            if aidx != 0 || au.deref(ctx).get_num_results() != 1 {
                                return None;
                            }
                            let p2 = ins2.indices(ctx);
                            // Reject overwriting or partially overlapping our field.
                            if p2.starts_with(&apath) || apath.starts_with(&p2) {
                                return None;
                            }
                            let ar2 = au.deref(ctx).get_result(ctx, 0);
                            agg_fields.insert(ar2, apath.clone());
                            if agg_seen.insert(ar2) {
                                agg_work.push(ar2);
                            }
                        } else if Operation::is_op::<BrOp>(au, ctx)
                            && let Some(dst) = au.deref(ctx).successors(ctx).next()
                            && aidx < dst.deref(ctx).get_num_arguments()
                            && !dst.deref(ctx).get_argument(ctx, aidx).is_used(ctx)
                        {
                            // Passed into an unused block parameter: cannot escape.
                        } else {
                            // Aggregate escapes!
                            return None;
                        }
                    }
                }
                continue;
            }

            if Operation::is_op::<CallOp>(u, ctx) {
                if st.invokes.get(u).is_some() {
                    return None;
                }
                let Some(callee) = direct_callee(ctx, st, u) else {
                    return None;
                };
                if !is_dealloc(&callee) || !is_exact || idx != 0 {
                    return None;
                }
                let d = u.deref(ctx);
                if d.get_num_operands() != 3 {
                    return None;
                }
                let ds = const_bits(st, d.get_operand(ctx, 1))?;
                let da = const_bits(st, d.get_operand(ctx, 2))?;
                if ds != size as u128 || da != align as u128 {
                    return None;
                }
                if dealloc_set.insert(u) {
                    deallocs.push(u);
                }
                continue;
            }

            // Safe block-param propagation only when EVERY reachable predecessor
            // edge passes an exact_base value (never merging with null or another alloc!).
            let d = u.deref(ctx);
            if d.successors(ctx).next().is_some()
                && let Some(br) =
                    op_cast::<dyn BranchOpInterface>(&*Operation::get_op_dyn(u, ctx))
            {
                let mut matched_any = false;
                for (si, s) in d.successors(ctx).enumerate() {
                    let args = br.successor_operands(ctx, si);
                    for (k, &a) in args.iter().enumerate() {
                        if a != v {
                            continue;
                        }
                        if k < s.deref(ctx).get_num_arguments()
                            && !s.deref(ctx).get_argument(ctx, k).is_used(ctx)
                        {
                            // Passed into an unused block parameter: cannot escape.
                            matched_any = true;
                            continue;
                        }
                        if !is_exact {
                            return None;
                        }
                        matched_any = true;
                        let bp = s.deref(ctx).get_argument(ctx, k);
                        if !is_ptr_ty(ctx, bp) {
                            return None;
                        }
                        if exact_base.contains(&bp) {
                            continue;
                        }
                        if !queued_bps.insert(bp) {
                            continue;
                        }
                        let Some(&sbi) = cfg.blk_idx.get(&s) else {
                            return None;
                        };
                        if cfg.preds[sbi].is_empty() {
                            return None;
                        }
                        // Defer verification until all `null_cmps` on current
                        // `work` items have recorded their provably-dead arms.
                        pending_bps.push((bp, sbi, k));
                    }
                }
                if matched_any {
                    if use_op_set.insert(u) {
                        use_ops.push(u);
                    }
                    continue;
                }
                return None;
            }

            if pliron_cfg::tracing_on() {
                let opname = pliron::operation::OpDbg { op: u, ctx };
                let why = if Operation::is_op::<StoreOp>(u, ctx) {
                    format!("store idx={idx}")
                } else if Operation::is_op::<CallOp>(u, ctx) {
                    format!("call {:?} idx={idx} exact={is_exact}", direct_callee(ctx, st, u))
                } else {
                    format!("{opname} idx={idx} exact={is_exact}")
                };
                tracing::debug!(target: "pliron::h2s", "reject alloc sz={size} al={align}: {why}");
            }
            // Everything else conservatively escapes.
            return None;
        }
    }

    // Must have at least one matched `__rust_dealloc` in this function.
    if deallocs.is_empty() {
        return None;
    }

    // Every matched `dealloc` must be dominated by `alloc_op`.
    for &dop in &deallocs {
        if !cfg.op_dominates(alloc_op, dop) {
            return None;
        }
    }

    // Map each block to its earliest matched `dealloc` position (if any).
    let &(abi, apos) = cfg.op_pos.get(&alloc_op)?;
    let mut dealloc_pos: FxHashMap<usize, usize> = FxHashMap::default();
    let mut dealloc_max_pos: FxHashMap<usize, usize> = FxHashMap::default();
    for &dop in &deallocs {
        let &(dbi, dpos) = cfg.op_pos.get(&dop)?;
        dealloc_pos
            .entry(dbi)
            .and_modify(|m| *m = (*m).min(dpos))
            .or_insert(dpos);
        dealloc_max_pos
            .entry(dbi)
            .and_modify(|m| *m = (*m).max(dpos))
            .or_insert(dpos);
    }

    // Check 5 & 6a: Forward walk from right after `alloc_op` without crossing
    // any matched `dealloc`:
    //   - must NOT reach any `return` or `resume` (no leak divergence),
    //   - must NOT reach `alloc_op` again (no overlapping live instances).
    let is_exit = |op: Ptr<Operation>| {
        Operation::is_op::<ReturnOp>(op, ctx) || is_unwind_resume(ctx, st, op)
    };
    let mut wl: Vec<usize> = Vec::new();
    let mut seen_nf: FxHashSet<usize> = FxHashSet::default();
    let alloc_blk_stops = match dealloc_pos.get(&abi) {
        Some(&dpos) => {
            // Check no exit between alloc_op and dealloc.
            for &op in &cfg.blk_ops[abi][apos + 1..dpos] {
                if is_exit(op) {
                    return None;
                }
            }
            true
        }
        None => {
            for &op in &cfg.blk_ops[abi][apos + 1..] {
                if is_exit(op) {
                    return None;
                }
            }
            false
        }
    };
        if !alloc_blk_stops {
        for &si in &cfg.succs[abi] {
            if !is_dead_blk(cfg, &dead_roots, si) && seen_nf.insert(si) {
                wl.push(si);
            }
        }
    }
    while let Some(bi) = wl.pop() {
        if is_dead_blk(cfg, &dead_roots, bi) {
            continue;
        }
        if bi == abi {
            // Re-entered `alloc_op`'s block without crossing a matched dealloc!
            return None;
        }
        if let Some(&dpos) = dealloc_pos.get(&bi) {
            for &op in &cfg.blk_ops[bi][..dpos] {
                if is_exit(op) {
                    return None;
                }
            }
            continue;
        }
        for &op in &cfg.blk_ops[bi] {
            if is_exit(op) {
                return None;
            }
        }
        for &si in &cfg.succs[bi] {
            if !is_dead_blk(cfg, &dead_roots, si) && seen_nf.insert(si) {
                wl.push(si);
            }
        }
    }

    // Check 6b: No non-`dealloc` use of any derived value may be reachable after
    // a matched `dealloc` without first passing through `alloc_op` again.
    let mut uses_in_blk: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for &uop in &use_ops {
        let &(ubi, upos) = cfg.op_pos.get(&uop)?;
        uses_in_blk.entry(ubi).or_default().push(upos);
    }
    let mut after_wl: Vec<usize> = Vec::new();
    let mut seen_af: FxHashSet<usize> = FxHashSet::default();
    for (&dbi, &dpos) in &dealloc_pos {
        if let Some(us) = uses_in_blk.get(&dbi)
            && us.iter().any(|&p| p > dpos)
        {
            return None;
        }
        for &si in &cfg.succs[dbi] {
            if seen_af.insert(si) {
                after_wl.push(si);
            }
        }
    }
    while let Some(bi) = after_wl.pop() {
        if bi == abi {
            // Reached alloc_block: check no derived use occurs BEFORE alloc_op.
            if let Some(us) = uses_in_blk.get(&bi)
                && us.iter().any(|&p| p < apos)
            {
                return None;
            }
            // Stops at alloc_op (fresh instance starts here).
            continue;
        }
        if uses_in_blk.contains_key(&bi) {
            return None;
        }
        for &si in &cfg.succs[bi] {
            if seen_af.insert(si) {
                after_wl.push(si);
            }
        }
    }

    // Also guard against multiple matched deallocs where a derived use sits
    // between two deallocs in the same block (already covered by `dealloc_pos`
    // min above!). Keep `dealloc_max_pos` unused warning out:
    let _ = dealloc_max_pos;

    Some(Plan {
        alloc_op,
        alloc_val,
        size,
        align,
        zeroed,
        deallocs,
        null_cmps,
        dead_ptis,
    })
}

fn apply_plan(ctx: &mut Context, st: &mut State, entry: Ptr<BasicBlock>, plan: Plan) {
    let i8t: TypeHandle = IntegerType::get(ctx, 8, Signedness::Signless).into();
    let i1t: TypeHandle = IntegerType::get(ctx, 1, Signedness::Signless).into();
    let ptr_bits = st.target.ptr_bits;
    let szt: TypeHandle = IntegerType::get(ctx, ptr_bits, Signedness::Signless).into();
    let count = mk_const(ctx, st, szt, ConstVal::Bits(1));
    let arr: TypeHandle = ArrayType::get(ctx, i8t, plan.size).into();
    let alloca_op = AllocaOp::new(ctx, arr, count, 0).get_operation();
    let head = entry.deref(ctx).get_head();
    match head {
        Some(head) => alloca_op.insert_before(ctx, head),
        None => alloca_op.insert_at_back(entry, ctx),
    }
    let alloca_v = alloca_op.deref(ctx).get_result(ctx, 0);
    st.allocas.insert(alloca_v, (plan.size, plan.align));

    if plan.zeroed {
        let fill = mk_const(ctx, st, i8t, ConstVal::Bits(0));
        let sz = mk_const(ctx, st, szt, ConstVal::Bits(plan.size as u128));
        let pty: TypeHandle = PointerType::get(ctx, 0).into();
        let vty: TypeHandle = VoidType::get(ctx).into();
        let fty = FuncType::get(ctx, vty, vec![pty, i8t, szt], false);
        let ms = CallIntrinsicOp::new(
            ctx,
            StringAttr::new("llvm.memset".to_string()),
            fty,
            vec![alloca_v, fill, sz],
        )
        .get_operation();
        st.intrinsics.insert(ms, "llvm.memset".to_string());
        ms.insert_before(ctx, plan.alloc_op);
    }

    plan.alloc_val.replace_all_uses_with(ctx, &alloca_v);

    for (cmp_op, is_eq) in plan.null_cmps {
        if cmp_op.deref(ctx).get_num_results() == 1 {
            let cv = mk_const(ctx, st, i1t, ConstVal::Bits(if is_eq { 0 } else { 1 }));
            let r = cmp_op.deref(ctx).get_result(ctx, 0);
            r.replace_all_uses_with(ctx, &cv);
        }
        st.ne_null.remove(cmp_op);
        st.eq_null.remove(cmp_op);
        Operation::erase(cmp_op, ctx);
    }

    for pti in plan.dead_ptis {
        let no_uses = pti.deref(ctx).get_num_results() == 1
            && !pti.deref(ctx).get_result(ctx, 0).is_used(ctx);
        if no_uses {
            Operation::erase(pti, ctx);
        }
    }

    st.calls.remove(plan.alloc_op);
    st.nonnull.remove(plan.alloc_op);
    Operation::erase(plan.alloc_op, ctx);

    for dop in plan.deallocs {
        st.calls.remove(dop);
        st.nonnull.remove(dop);
        Operation::erase(dop, ctx);
    }
}

/// Run heap-to-stack allocation elision across all optimizable functions.
/// Gated by `PLIRON_H2S=1` (default-off). Returns the number of promoted
/// allocations.
pub fn run(ctx: &mut Context, st: &mut State) -> usize {
    if !pliron_cfg::env_is("PLIRON_H2S", "1") {
        return 0;
    }
    let max_size: u64 = crate::env_get("PLIRON_H2S_MAX")
        .and_then(|s| s.parse().ok())
        .unwrap_or(4096);
    let max_align: u64 = crate::env_get("PLIRON_H2S_ALIGN_MAX")
        .and_then(|s| s.parse().ok())
        .unwrap_or(64);
    run_with_limits(ctx, st, max_size, max_align)
}

pub fn run_with_limits(ctx: &mut Context, st: &mut State, max_size: u64, max_align: u64) -> usize {
    let funcs: Vec<Ptr<Operation>> = st
        .funcs
        .values()
        .map(|f| f.op)
        .filter(|&f| opt_body(ctx, st, f))
        .collect();
    let mut promoted = 0usize;
    let mut scratch = Vec::new();
    for f in funcs {
        let mut cands: Vec<(Ptr<Operation>, u64, u64, bool)> = Vec::new();
        for b in blocks(ctx, f) {
            ops_into(ctx, b, &mut scratch);
            for &op in &scratch {
                if !Operation::is_op::<CallOp>(op, ctx) || st.invokes.get(op).is_some() {
                    continue;
                }
                let Some(callee) = direct_callee(ctx, st, op) else {
                    continue;
                };
                let Some(zeroed) = alloc_kind(&callee) else {
                    continue;
                };
                let d = op.deref(ctx);
                if d.get_num_operands() != 2 || d.get_num_results() != 1 {
                    continue;
                }
                let Some(sz) = const_bits(st, d.get_operand(ctx, 0)) else {
                    continue;
                };
                let Some(al) = const_bits(st, d.get_operand(ctx, 1)) else {
                    continue;
                };
                if sz == 0 || sz > max_size as u128 {
                    continue;
                }
                if al == 0 || al > max_align as u128 || !(al as u64).is_power_of_two() {
                    continue;
                }
                cands.push((op, sz as u64, al as u64, zeroed));
            }
        }
        if cands.is_empty() {
            continue;
        }
        let mut cfg = FnCfg::build(ctx, st, f);
        for (op, sz, al, zeroed) in cands {
            // Skip candidates already erased or not live.
            if op.deref(ctx).get_parent_block().is_none() {
                continue;
            }
            let Some(ref c) = cfg else {
                break;
            };
            let Some(plan) = analyze_alloc(ctx, st, c, op, sz, al, zeroed) else {
                continue;
            };
            if !pliron_cfg::bisect_in("h2s", &crate::bisect_name(st, f)) {
                continue;
            }
            let entry = c.entry;
            apply_plan(ctx, st, entry, plan);
            promoted += 1;
            // Rebuild CFG lazily only if another candidate remains in this fn.
            cfg = FnCfg::build(ctx, st, f);
        }
    }
    if promoted > 0 && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats", "h2s: promoted {promoted}");
    }
    let _ = ModuleOp::get_operation;
    promoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::FuncInfo;
    use pliron::builtin::op_interfaces::{CallOpInterface, SymbolOpInterface};
    use pliron::irfmt::parsers::spaced;
    use pliron::operation::Operation;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::FuncOp;

    fn load_fn(src: &str, const_ops: &[(usize, u128)]) -> (Context, State, Ptr<Operation>) {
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
                    let fi = FuncInfo {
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
                    };
                    let ident = fop.get_symbol_name(&ctx).to_string();
                    st.ident_to_sym.insert(ident, sym.clone());
                    st.funcs.insert(sym, fi);
                    last_fn = Some(op);
                }
            }
        }
        let f = last_fn.unwrap();
        let bs = blocks(&ctx, f);
        let mut eops = Vec::new();
        ops_into(&ctx, bs[0], &mut eops);
        for &(i, val) in const_ops {
            let r = eops[i].deref(&ctx).get_result(&ctx, 0);
            st.consts.insert(r, ConstVal::Bits(val));
        }
        // Populate st.calls for direct CallOp callees (matching builder).
        for b in bs {
            let mut v = Vec::new();
            ops_into(&ctx, b, &mut v);
            for op in v {
                if let Some(c) = Operation::get_op::<CallOp>(op, &ctx)
                    && let pliron::builtin::op_interfaces::CallOpCallable::Direct(sym_id) =
                        c.callee(&ctx)
                {
                    let ident = sym_id.to_string();
                    if let Some(sym) = st.ident_to_sym.get(&ident).cloned() {
                        let fn_ty = c.callee_type(&ctx).into();
                        st.calls.insert(
                            op,
                            crate::state::CallInfo {
                                fn_ty,
                                exts: crate::state::Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                noret: false,
                                callee: Some(sym),
                            },
                        );
                    }
                }
            }
        }
        (ctx, st, f)
    }

    fn count_calls(ctx: &Context, st: &State, f: Ptr<Operation>, needle: &str) -> usize {
        let mut n = 0;
        for b in blocks(ctx, f) {
            let mut v = Vec::new();
            ops_into(ctx, b, &mut v);
            for op in v {
                if Operation::is_op::<CallOp>(op, ctx)
                    && direct_callee(ctx, st, op).is_some_and(|c| c.contains(needle))
                {
                    n += 1;
                }
            }
        }
        n
    }

    fn count_allocas(ctx: &Context, f: Ptr<Operation>) -> usize {
        let mut n = 0;
        for b in blocks(ctx, f) {
            let mut v = Vec::new();
            ops_into(ctx, b, &mut v);
            for op in v {
                if Operation::is_op::<AllocaOp>(op, ctx) {
                    n += 1;
                }
            }
        }
        n
    }

    const DECLS: &str = r#"
  llvm.func @__rust_alloc: llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false> [];
  llvm.func @__rust_alloc_zeroed: llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false> [];
  llvm.func @__rust_dealloc: llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false> [];
  llvm.func @escape_fn: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @may_throw: llvm.func <llvm.void () variadic = false> [];
  llvm.func @_Unwind_Resume: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
"#;

    #[test]
    fn promotes_basic_alloc_dealloc_pair() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.store *p <- x;
    r = llvm.load p : builtin.integer i32;
    _c1 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_dealloc"), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
    }

    #[test]
    fn promotes_zeroed_with_memset_at_site() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc_zeroed (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    r = llvm.load p : builtin.integer i32;
    _c2 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_allocas(&ctx, f), 1);
        let mut memsets = 0;
        for b in blocks(&ctx, f) {
            let mut v = Vec::new();
            ops_into(&ctx, b, &mut v);
            for op in v {
                if st.intrinsics.get(op).is_some_and(|s| s == "llvm.memset") {
                    memsets += 1;
                }
            }
        }
        assert_eq!(memsets, 1);
    }

    #[test]
    fn promotes_in_loop_when_freed_each_iter() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i1, builtin.integer i32) variadic = false> [] {{
  ^entry(cond: builtin.integer i1, x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    llvm.br ^lp()
  ^lp():
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.store *p <- x;
    r = llvm.load p : builtin.integer i32;
    _c3 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.cond_br if cond ^lp() else ^done()
  ^done():
    llvm.return x
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        // Alloca MUST live in entry block, NOT inside ^lp()!
        assert_eq!(count_allocas(&ctx, f), 1);
        let mut entry_ops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut entry_ops);
        assert!(entry_ops.iter().any(|&o| Operation::is_op::<AllocaOp>(o, &ctx)));
    }

    #[test]
    fn promotes_with_ptrtoint_null_check() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    pi = llvm.ptrtoint p to builtin.integer i64;
    is_null = llvm.icmp pi <EQ> zero : builtin.integer i1;
    llvm.cond_br if is_null ^oom() else ^ok()
  ^oom():
    llvm.unreachable
  ^ok():
    llvm.store *p <- x;
    r = llvm.load p : builtin.integer i32;
    _c4 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4), (2, 0)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        // Dead ptrtoint and icmp must be gone (folded to constant 0).
        let mut has_pti = false;
        for b in blocks(&ctx, f) {
            let mut v = Vec::new();
            ops_into(&ctx, b, &mut v);
            has_pti |= v.iter().any(|&o| Operation::is_op::<PtrToIntOp>(o, &ctx));
        }
        assert!(!has_pti);
    }

    #[test]
    fn rejects_escape_via_call() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c5 = llvm.call @escape_fn (p) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    _c6 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 1);
    }

    #[test]
    fn rejects_pointer_stored_to_memory() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {{
  ^entry(slot: llvm.ptr (0)):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.store *slot <- p;
    _c7 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_self_store_escape() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.store *p <- p;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 8)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_non_null_icmp_escape() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i1 (llvm.ptr (0)) variadic = false> [] {{
  ^entry(other: llvm.ptr (0)):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    eq = llvm.icmp p <EQ> other : builtin.integer i1;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return eq
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_invoke_alloc_or_dealloc() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.br ^ok()
  ^ok():
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  ^pad(exc: llvm.ptr (0)):
    _r = llvm.call @_Unwind_Resume (exc) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    llvm.unreachable
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        let bs = blocks(&ctx, f);
        let mut eops = Vec::new();
        ops_into(&ctx, bs[0], &mut eops);
        st.invokes.insert(&mut ctx, eops[2], (bs[2], false));
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_use_after_dealloc_in_next_block() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.br ^next()
  ^next():
    r = llvm.load p : builtin.integer i32;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn promotes_with_single_pred_block_param() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.br ^use(p)
  ^use(q: llvm.ptr (0)):
    llvm.store *q <- x;
    r = llvm.load q : builtin.integer i32;
    _d = llvm.call @__rust_dealloc (q, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_dealloc"), 0);
    }

    #[test]
    fn promotes_with_gep_and_lifetime_markers() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    off = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _ls = llvm.call_intrinsic @"llvm.lifetime.start" (sz, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    q = llvm.gep <builtin.integer i8> (p, off)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *q <- x;
    r = llvm.load q : builtin.integer i32;
    _le = llvm.call_intrinsic @"llvm.lifetime.end" (sz, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4), (2, 4)]);
        let mut eops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut eops);
        st.intrinsics.insert(eops[4], "llvm.lifetime.start".to_string());
        st.intrinsics.insert(eops[8], "llvm.lifetime.end".to_string());
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_dealloc"), 0);
    }

    #[test]
    fn promotes_with_constval_zero_null_check() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    nul = llvm.undef : llvm.ptr (0);
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    is_nn = llvm.icmp p <NE> nul : builtin.integer i1;
    llvm.store *p <- x;
    r = llvm.load p : builtin.integer i32;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        let mut eops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut eops);
        st.consts.insert(eops[2].deref(&ctx).get_result(&ctx, 0), ConstVal::Zero);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_dealloc"), 0);
    }

    #[test]
    fn rejects_undef_null_check() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i1 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    u = llvm.undef : llvm.ptr (0);
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    c = llvm.icmp p <NE> u : builtin.integer i1;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return c
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        let mut eops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut eops);
        st.consts.insert(eops[2].deref(&ctx).get_result(&ctx, 0), ConstVal::Undef);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn promotes_through_null_check_phi_and_insert_extract_value() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    nul = llvm.undef : llvm.ptr (0);
    ud = llvm.undef : llvm.struct <{{ llvm.ptr (0), builtin.integer i64 }} : Unpacked>;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    pi = llvm.ptrtoint p to builtin.integer i64;
    is_null = llvm.icmp pi <EQ> zero : builtin.integer i1;
    llvm.cond_br if is_null ^oom() else ^ok()
  ^oom():
    llvm.br ^merge(nul)
  ^ok():
    llvm.br ^merge(p)
  ^merge(q: llvm.ptr (0)):
    s0 = llvm.insert_value ud[0], q : llvm.struct <{{ llvm.ptr (0), builtin.integer i64 }} : Unpacked>;
    s1 = llvm.insert_value s0[1], sz : llvm.struct <{{ llvm.ptr (0), builtin.integer i64 }} : Unpacked>;
    e0 = llvm.extract_value s1[0] : llvm.ptr (0);
    llvm.store *e0 <- x;
    r = llvm.load e0 : builtin.integer i32;
    _d = llvm.call @__rust_dealloc (e0, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4), (2, 0)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_dealloc"), 0);
    }

    #[test]
    fn rejects_phi_with_non_dead_null_pred() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i1, builtin.integer i32) variadic = false> [] {{
  ^entry(flag: builtin.integer i1, x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    nul = llvm.undef : llvm.ptr (0);
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.cond_br if flag ^oom() else ^chk()
  ^chk():
    pi = llvm.ptrtoint p to builtin.integer i64;
    is_null = llvm.icmp pi <EQ> zero : builtin.integer i1;
    llvm.cond_br if is_null ^oom() else ^ok()
  ^oom():
    llvm.br ^merge(nul)
  ^ok():
    llvm.br ^merge(p)
  ^merge(q: llvm.ptr (0)):
    llvm.store *q <- x;
    r = llvm.load q : builtin.integer i32;
    _d = llvm.call @__rust_dealloc (q, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4), (2, 0)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 1);
    }

    #[test]
    fn rejects_insert_value_aggregate_escape() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.struct <{{ llvm.ptr (0), builtin.integer i64 }} : Unpacked> () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    ud = llvm.undef : llvm.struct <{{ llvm.ptr (0), builtin.integer i64 }} : Unpacked>;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    s0 = llvm.insert_value ud[0], p : llvm.struct <{{ llvm.ptr (0), builtin.integer i64 }} : Unpacked>;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return s0
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 1);
    }

    #[test]
    fn rejects_gep_stored_to_memory() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {{
  ^entry(slot: llvm.ptr (0)):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    off = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    q = llvm.gep <builtin.integer i8> (p, off)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *slot <- q;
    _d = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4), (2, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_return_escape() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.ptr (0) () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return p
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_dynamic_size() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void (builtin.integer i64) variadic = false> [] {{
  ^entry(sz: builtin.integer i64):
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c8 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_mismatched_dealloc_size() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    sz2 = llvm.constant <builtin.integer <32: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c9 = llvm.call @__rust_dealloc (p, sz2, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 32), (2, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_mismatched_dealloc_align() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    al2 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c10 = llvm.call @__rust_dealloc (p, sz, al2) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4), (2, 8)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_leak_on_branch() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {{
  ^entry(cond: builtin.integer i1):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.cond_br if cond ^free() else ^leak()
  ^free():
    _c11 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  ^leak():
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_unwind_path_without_dealloc() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c12 = llvm.call @may_throw () : llvm.func <llvm.void () variadic = false>;
    llvm.br ^ok()
  ^ok():
    _c13 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  ^pad(exc: llvm.ptr (0)):
    _c14 = llvm.call @_Unwind_Resume (exc) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    llvm.unreachable
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        let bs = blocks(&ctx, _f_of(&st));
        let mut eops = Vec::new();
        ops_into(&ctx, bs[0], &mut eops);
        let invoke_op = eops[3]; // may_throw
        st.invokes.insert(&mut ctx, invoke_op, (bs[2], false));
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    fn _f_of(st: &State) -> Ptr<Operation> {
        st.funcs["t"].op
    }

    #[test]
    fn promotes_when_unwind_pad_also_deallocs() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c15 = llvm.call @may_throw () : llvm.func <llvm.void () variadic = false>;
    llvm.br ^ok()
  ^ok():
    _c16 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  ^pad(exc: llvm.ptr (0)):
    _c17 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    _c18 = llvm.call @_Unwind_Resume (exc) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    llvm.unreachable
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        let bs = blocks(&ctx, f);
        let mut eops = Vec::new();
        ops_into(&ctx, bs[0], &mut eops);
        st.invokes.insert(&mut ctx, eops[3], (bs[2], false));
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_alloc"), 0);
        assert_eq!(count_calls(&ctx, &st, f, "__rust_dealloc"), 0);
    }

    #[test]
    fn rejects_loop_reentry_without_dealloc() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {{
  ^entry(cond: builtin.integer i1):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    llvm.br ^lp()
  ^lp():
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.cond_br if cond ^lp() else ^done()
  ^done():
    _c19 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_use_after_dealloc() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c20 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    r = llvm.load p : builtin.integer i32;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_merged_block_param_with_foreign_ptr() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void (builtin.integer i1, llvm.ptr (0)) variadic = false> [] {{
  ^entry(cond: builtin.integer i1, other: llvm.ptr (0)):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.cond_br if cond ^m(p) else ^m(other)
  ^m(q: llvm.ptr (0)):
    _c21 = llvm.call @__rust_dealloc (q, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_ptrtoint_non_null_use() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i64 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    pi = llvm.ptrtoint p to builtin.integer i64;
    _c22 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return pi
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_gep_as_dealloc_arg_or_null_cmp() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    off = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    q = llvm.gep <builtin.integer i8> (p, off)[OperandIdx(1)] : llvm.ptr (0);
    _c23 = llvm.call @__rust_dealloc (q, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4), (2, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_size_over_limit_and_non_pow2_align() {
        let src1 = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <8192: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c24 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src1, &[(0, 8192), (1, 8)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);

        let src2 = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.void () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <6: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    _c25 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src2, &[(0, 16), (1, 6)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_volatile_access() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    r = llvm.load p : builtin.integer i32;
    _c26 = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, f) = load_fn(&src, &[(0, 16), (1, 4)]);
        let mut eops = Vec::new();
        ops_into(&ctx, blocks(&ctx, f)[0], &mut eops);
        st.volatile.insert(eops[3]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn rejects_missing_dealloc() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    r = llvm.load p : builtin.integer i32;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }

    #[test]
    fn promotes_gep_passed_to_unused_block_param() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <builtin.integer i32 (builtin.integer i32) variadic = false> [] {{
  ^entry(x: builtin.integer i32):
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    idx = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    q = llvm.gep <builtin.integer i32> (p, idx)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *q <- x;
    llvm.br ^next(q)
  ^next(dead_bp: llvm.ptr (0)):
    r = llvm.load q : builtin.integer i32;
    _c = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 1);
    }

    #[test]
    fn rejects_gep_passed_to_used_block_param() {
        let src = format!(
            r#"builtin.module @m {{
^block_0_0():
{DECLS}
  llvm.func @t: llvm.func <llvm.ptr (0) () variadic = false> [] {{
  ^entry():
    sz = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    al = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    idx = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    p = llvm.call @__rust_alloc (sz, al) : llvm.func <llvm.ptr (0) (builtin.integer i64, builtin.integer i64) variadic = false>;
    q = llvm.gep <builtin.integer i32> (p, idx)[OperandIdx(1)] : llvm.ptr (0);
    llvm.br ^next(q)
  ^next(live_bp: llvm.ptr (0)):
    _c = llvm.call @__rust_dealloc (p, sz, al) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.return live_bp
  }}
}}"#
        );
        let (mut ctx, mut st, _) = load_fn(&src, &[(0, 16), (1, 4)]);
        assert_eq!(run_with_limits(&mut ctx, &mut st, 4096, 64), 0);
    }
}
