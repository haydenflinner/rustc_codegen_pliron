//! `PLIRON_INLINE_CLEAN=1`: a cheap per-function cleanup of the pliron IR,
//! run on every body before inlining and on each caller right after the
//! inliner finishes with it (bottom-up, so a callee is cleaned before it is
//! cloned into its callers). Two rewrites, both linear:
//!
//! - **DCE**: an op with results, none of them used, and no side effect
//!   (arithmetic, compares, casts, GEPs, aggregates, non-volatile loads) is
//!   erased; operands that become dead follow through a worklist. rustc's
//!   `assume(cond)` leaves its `icmp` dead (`intrinsic.rs` drops the
//!   assume), and inlining cloned every such op into every caller: 7.7k
//!   dead ops before inlining became 71k after on syn.
//! - **Block merge**: a block whose only predecessor edge is an
//!   unconditional `br` is spliced onto that predecessor (its arguments
//!   replaced by the branch operands), like LLVM's SimplifyCFG. Inlining
//!   leaves exactly this shape at every site (`br entry(args)`, `return`
//!   → `br cont(v)`), and rustc's MIR blocks are tiny: after inlining, 54%
//!   of syn's 422k blocks were single-`br`-predecessor blocks and 24% of
//!   all ops were `br`s.
//!
//! Skipped shapes: the entry block, landing pads (entered by unwinding, not
//! an edge), a block after an invoke (`call; br` must end the block), and
//! anything the frozen-region tables pin: a clone's entry (the region id)
//! or a block tagged with another region than its predecessor's.

use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{Op, OpId};
use pliron::operation::Operation;
use pliron::value::{DefiningEntity, Value};
use pliron_llvm::ops::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::has_body;
use crate::inline::{blocks, blocks_iter};
use crate::state::State;

/// Ops erasable when none of their results is used.
pub struct Pure {
    ids: FxHashSet<OpId>,
    load: OpId,
    br: OpId,
}

impl Pure {
    pub fn new() -> Self {
        let ids: FxHashSet<OpId> = [
            AddOp::get_opid_static(),
            SubOp::get_opid_static(),
            MulOp::get_opid_static(),
            ShlOp::get_opid_static(),
            LShrOp::get_opid_static(),
            AShrOp::get_opid_static(),
            AndOp::get_opid_static(),
            OrOp::get_opid_static(),
            XorOp::get_opid_static(),
            ICmpOp::get_opid_static(),
            FCmpOp::get_opid_static(),
            SelectOp::get_opid_static(),
            BitcastOp::get_opid_static(),
            ZExtOp::get_opid_static(),
            SExtOp::get_opid_static(),
            TruncOp::get_opid_static(),
            PtrToIntOp::get_opid_static(),
            IntToPtrOp::get_opid_static(),
            AddrSpaceCastOp::get_opid_static(),
            GetElementPtrOp::get_opid_static(),
            ExtractValueOp::get_opid_static(),
            InsertValueOp::get_opid_static(),
            FreezeOp::get_opid_static(),
            FAddOp::get_opid_static(),
            FSubOp::get_opid_static(),
            FMulOp::get_opid_static(),
            FDivOp::get_opid_static(),
            FNegOp::get_opid_static(),
            FPExtOp::get_opid_static(),
            FPTruncOp::get_opid_static(),
            SIToFPOp::get_opid_static(),
            UIToFPOp::get_opid_static(),
            FPToSIOp::get_opid_static(),
            FPToUIOp::get_opid_static(),
            InsertElementOp::get_opid_static(),
            ExtractElementOp::get_opid_static(),
            ShuffleVectorOp::get_opid_static(),
        ]
        .into_iter()
        .collect();
        Pure {
            ids,
            load: LoadOp::get_opid_static(),
            br: BrOp::get_opid_static(),
        }
    }

    pub(crate) fn erasable(&self, ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
        let id = Operation::get_opid(op, ctx);
        self.ids.contains(&id) || (id == self.load && !st.volatile.contains(op))
    }
}

impl Default for Pure {
    fn default() -> Self {
        Self::new()
    }
}

/// Counts of what one `clean_fn` removed.
#[derive(Default, Clone, Copy)]
pub struct Cleaned {
    pub ops: usize,
    pub blocks: usize,
}

/// Erase unused side-effect-free ops of `f`, then merge single-`br`-pred
/// blocks. Runs identically with and without debug info (`Location::Dbg` lives
/// on ops/blocks and `alloca_decls` keys allocas, which `pinned_val` skips).
// r[impl iropt.cleanup]
pub fn clean_fn(ctx: &mut Context, st: &mut State, pure: &Pure, f: Ptr<Operation>) -> Cleaned {
    let mut c = Cleaned::default();
    c.ops = dce(ctx, st, pure, f);
    c.blocks = merge_blocks(ctx, st, pure, f);
    c
}

/// The constant bits of `v` (a `Bits` or `Zero` constant).
fn const_bits(st: &State, v: Value) -> Option<u128> {
    match st.consts.get(v)? {
        crate::state::ConstVal::Bits(b) => Some(*b),
        crate::state::ConstVal::Zero => Some(0),
        _ => None,
    }
}

thread_local! {
    static TEST_DEADBACK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Work units one [`fold_dead_backedges`] call may spend.
const DEADBACK_WORK: usize = 1 << 16;

fn deadback_on() -> bool {
    TEST_DEADBACK
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_DEADBACK", "1"))
}

/// Override `PLIRON_DEADBACK` on the current thread for `f` (tests).
pub fn with_deadback_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_DEADBACK.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_DEADBACK.with(|c| c.replace(Some(on))));
    f()
}

/// Fold natural-loop exit guards that deterministically exit on iteration 0 so
/// no backedge to `h` can ever execute (`PLIRON_DEADBACK=1`). For example,
/// inlining `syn::token::parsing::peek_punct(cursor, ",")` (`token.len() == 1`)
/// into `<Comma as Token>::peek` produces a `.chars().enumerate()` loop whose
/// entry sets `i = 0` and whose match block tests `if i == 0 { return true }`
/// ahead of the `i + 1` latch, leaving a dead 180-byte UTF-8 loop body that
/// blocked `constload` from folding `@comma[0]` and blocked `inline2` from
/// inlining `<Comma as Token>::peek`.
///
/// One call spends at most [`DEADBACK_WORK`] units across all loop headers
/// (loop bodies walked, slot uses read, blocks scanned) and gives up when
/// they run out: nested loops and many entry slots would otherwise make the
/// per-header scans quadratic on a large function.
fn fold_dead_backedges(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    use crate::inline::ops;
    use crate::types::{TyK, classify};
    use pliron::builtin::op_interfaces::BranchOpInterface;
    use pliron::op::op_cast;
    use pliron::r#type::Typed;
    use pliron_llvm::attributes::ICmpPredicateAttr as P;

    let bs = blocks(ctx, f);
    if bs.len() < 1 {
        return 0;
    }
    let Some(dom) = crate::domcheck::Dom::new(ctx, st, f) else {
        return 0;
    };
    let mut work = DEADBACK_WORK;
    macro_rules! spend {
        ($n:expr) => {{
            let n: usize = $n;
            if work < n {
                return 0;
            }
            work -= n;
        }};
    }
    // Entry-block slots, read once: every header's scan walks this list.
    let entry_slots: Vec<Value> = ops(ctx, bs[0])
        .into_iter()
        .filter(|&o| Operation::is_op::<AllocaOp>(o, ctx))
        .map(|o| o.deref(ctx).get_result(ctx, 0))
        .collect();
    let pads: FxHashSet<Ptr<BasicBlock>> = st.invokes.values_unordered().map(|&(lp, _)| lp).collect();
    let mut preds: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    for &b in &dom.order {
        for s in crate::domcheck::succs(ctx, st, b) {
            if dom.contains(s) {
                let ps = preds.entry(s).or_default();
                if !ps.contains(&b) {
                    ps.push(b);
                }
            }
        }
    }

    let mask = |w: u32| if w >= 128 { u128::MAX } else { (1u128 << w) - 1 };
    let sext = |b: u128, w: u32| -> i128 {
        if w >= 128 {
            b as i128
        } else {
            ((b << (128 - w)) as i128) >> (128 - w)
        }
    };
    let width = |ctx: &Context, v: Value| match classify(ctx, v.get_type(ctx)) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        _ => None,
    };

    for &h in &dom.order {
        if pads.contains(&h) {
            continue;
        }
        let Some(hps) = preds.get(&h) else {
            continue;
        };
        let back_preds: Vec<Ptr<BasicBlock>> = hps
            .iter()
            .copied()
            .filter(|&p| dom.dominates(h, p))
            .collect();
        if back_preds.is_empty() {
            continue;
        }
        let mut bset: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
        bset.insert(h);
        let mut wl = back_preds.clone();
        while let Some(u) = wl.pop() {
            if bset.insert(u)
                && let Some(ups) = preds.get(&u)
            {
                wl.extend(ups.iter().copied());
            }
        }
        spend!(bset.len());
        if !bset.iter().all(|&x| dom.dominates(h, x)) {
            continue;
        }
        let entry_preds: Vec<Ptr<BasicBlock>> = hps
            .iter()
            .copied()
            .filter(|p| !bset.contains(p))
            .collect();
        if entry_preds.is_empty() {
            continue;
        }

        let mut iter0: FxHashMap<Value, u128> = FxHashMap::default();
        // 1. Header integer block parameters constant on all entry edges.
        let na = h.deref(ctx).get_num_arguments();
        for pi in 0..na {
            let arg = h.deref(ctx).get_argument(ctx, pi);
            let Some(w) = width(ctx, arg) else {
                continue;
            };
            let m = mask(w);
            let mut k0: Option<u128> = None;
            let mut ok = true;
            'ep: for &ep in &entry_preds {
                let Some(t) = ep.deref(ctx).get_terminator(ctx) else {
                    ok = false;
                    break;
                };
                let dyn_op = Operation::get_op_dyn(t, ctx);
                let Some(br) = op_cast::<dyn BranchOpInterface>(&*dyn_op) else {
                    ok = false;
                    break;
                };
                let mut found = false;
                for (si, s) in t.deref(ctx).successors(ctx).enumerate() {
                    if s == h {
                        found = true;
                        let opds = br.successor_operands(ctx, si);
                        let Some(&v) = opds.get(pi) else {
                            ok = false;
                            break 'ep;
                        };
                        let Some(bits) = const_bits(st, v) else {
                            ok = false;
                            break 'ep;
                        };
                        let kb = bits & m;
                        if k0.is_some_and(|prev| prev != kb) {
                            ok = false;
                            break 'ep;
                        }
                        k0 = Some(kb);
                    }
                }
                if !found {
                    ok = false;
                    break;
                }
            }
            if ok && let Some(kb) = k0 {
                iter0.insert(arg, kb);
            }
        }

        // 2. Unescaped scalar integer allocas in `bs[0]` with a constant entry value.
        for &slot in &entry_slots {
            spend!(1);
            let mut slot_ty: Option<pliron::r#type::TypeHandle> = None;
            let mut outside_stores: Vec<Ptr<Operation>> = Vec::new();
            let mut in_stores: Vec<Ptr<Operation>> = Vec::new();
            let mut in_loads: Vec<Ptr<Operation>> = Vec::new();
            let mut clean = true;
            for u in slot.uses_iter(ctx) {
                spend!(1);
                let uo = u.user_op();
                let Some(ub) = uo.deref(ctx).get_parent_block() else {
                    clean = false;
                    break;
                };
                if !dom.contains(ub) || st.volatile.contains(uo) {
                    clean = false;
                    break;
                }
                if Operation::is_op::<LoadOp>(uo, ctx) && u.find_index(ctx) == 0 {
                    let rty = uo.deref(ctx).get_result(ctx, 0).get_type(ctx);
                    if *slot_ty.get_or_insert(rty) != rty {
                        clean = false;
                        break;
                    }
                    if bset.contains(&ub) {
                        in_loads.push(uo);
                    }
                } else if Operation::is_op::<StoreOp>(uo, ctx) && u.find_index(ctx) == 1 {
                    let vty = uo.deref(ctx).get_operand(ctx, 0).get_type(ctx);
                    if *slot_ty.get_or_insert(vty) != vty {
                        clean = false;
                        break;
                    }
                    if bset.contains(&ub) {
                        in_stores.push(uo);
                    } else {
                        outside_stores.push(uo);
                    }
                } else if matches!(
                    st.intrinsics.get(uo).map(|s| s.as_str()),
                    Some("llvm.lifetime.start" | "llvm.lifetime.end")
                ) && !bset.contains(&ub)
                {
                    continue;
                } else {
                    clean = false;
                    break;
                }
            }
            if !clean || in_loads.is_empty() {
                continue;
            }
            let Some(sty) = slot_ty else {
                continue;
            };
            let TyK::Int(w) = classify(ctx, sty) else {
                continue;
            };
            if !(1..=128).contains(&w) {
                continue;
            }
            // Resolve entry value of `slot` on entry to `h`.
            let init_val = if let [ph] = entry_preds.as_slice()
                && outside_stores.iter().any(|o| o.deref(ctx).get_parent_block() == Some(*ph))
                && let Some(last_st) = {
                    let phops = ops(ctx, *ph);
                    spend!(phops.len());
                    phops.into_iter().rev().find(|o| outside_stores.contains(o))
                }
            {
                Some(last_st.deref(ctx).get_operand(ctx, 0))
            } else if outside_stores.len() == 1 {
                let ist = outside_stores[0];
                let iblk = ist.deref(ctx).get_parent_block().unwrap();
                if !bset.contains(&iblk) && dom.dominates(iblk, h) {
                    let ep_set: FxHashSet<Ptr<BasicBlock>> = entry_preds.iter().copied().collect();
                    let mut seen_ex: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
                    let mut wl_ex: Vec<Ptr<BasicBlock>> = Vec::new();
                    for &lb in &bset {
                        for s in crate::domcheck::succs(ctx, st, lb) {
                            if !bset.contains(&s) {
                                wl_ex.push(s);
                            }
                        }
                    }
                    let mut bypass = false;
                    while let Some(x) = wl_ex.pop() {
                        spend!(1);
                        if !seen_ex.insert(x) || x == iblk {
                            continue;
                        }
                        if ep_set.contains(&x) {
                            bypass = true;
                            break;
                        }
                        wl_ex.extend(crate::domcheck::succs(ctx, st, x));
                    }
                    (!bypass).then(|| ist.deref(ctx).get_operand(ctx, 0))
                } else {
                    None
                }
            } else {
                None
            };
            let Some(bits) = init_val.and_then(|v| const_bits(st, v)) else {
                continue;
            };
            let kb = bits & mask(w);
            let store_blks: FxHashSet<Ptr<BasicBlock>> = in_stores
                .iter()
                .filter_map(|&o| o.deref(ctx).get_parent_block())
                .collect();
            let mut after_store: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
            let mut swl: Vec<Ptr<BasicBlock>> = Vec::new();
            for &sb in &store_blks {
                for s in crate::domcheck::succs(ctx, st, sb) {
                    if bset.contains(&s) && s != h && after_store.insert(s) {
                        swl.push(s);
                    }
                }
            }
            while let Some(u) = swl.pop() {
                spend!(1);
                for s in crate::domcheck::succs(ctx, st, u) {
                    if bset.contains(&s) && s != h && after_store.insert(s) {
                        swl.push(s);
                    }
                }
            }
            for ld in in_loads {
                let lb = ld.deref(ctx).get_parent_block().unwrap();
                if after_store.contains(&lb) {
                    continue;
                }
                if store_blks.contains(&lb) {
                    let bops = ops(ctx, lb);
                    spend!(bops.len());
                    let lpos = bops.iter().position(|&o| o == ld).unwrap();
                    let spos = bops
                        .iter()
                        .position(|o| in_stores.contains(o))
                        .unwrap_or(usize::MAX);
                    if lpos >= spos {
                        continue;
                    }
                }
                iter0.insert(ld.deref(ctx).get_result(ctx, 0), kb);
            }
        }

        if iter0.is_empty() {
            continue;
        }

        // Propagate pure single-result integer ops across `bset` in RPO order.
        spend!(dom.order.len());
        for &b in &dom.order {
            if !bset.contains(&b) {
                continue;
            }
            for op in b.deref(ctx).iter(ctx) {
                if op.deref(ctx).get_num_results() != 1 {
                    continue;
                }
                let r = op.deref(ctx).get_result(ctx, 0);
                if iter0.contains_key(&r) {
                    continue;
                }
                let Some(rw) = width(ctx, r) else {
                    continue;
                };
                let rm = mask(rw);
                let a: Vec<Value> = op.deref(ctx).operands(ctx).collect();
                let get_k = |v: Value, iter0: &FxHashMap<Value, u128>| {
                    iter0.get(&v).copied().or_else(|| const_bits(st, v))
                };
                let val = if Operation::is_op::<SelectOp>(op, ctx) && a.len() == 3 {
                    get_k(a[0], &iter0).and_then(|c| {
                        get_k(if c & 1 != 0 { a[1] } else { a[2] }, &iter0).map(|x| x & rm)
                    })
                } else if (Operation::is_op::<ZExtOp>(op, ctx)
                    || Operation::is_op::<TruncOp>(op, ctx)
                    || Operation::is_op::<SExtOp>(op, ctx))
                    && a.len() == 1
                {
                    width(ctx, a[0]).and_then(|aw| {
                        get_k(a[0], &iter0).map(|x| {
                            let xm = x & mask(aw);
                            if Operation::is_op::<SExtOp>(op, ctx) {
                                (sext(xm, aw) as u128) & rm
                            } else {
                                xm & rm
                            }
                        })
                    })
                } else if let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx)
                    && a.len() == 2
                {
                    width(ctx, a[0]).and_then(|aw| {
                        let m = mask(aw);
                        let x = get_k(a[0], &iter0)? & m;
                        let y = get_k(a[1], &iter0)? & m;
                        let (sx, sy) = (sext(x, aw), sext(y, aw));
                        Some(u128::from(match ic.predicate(ctx) {
                            P::EQ => x == y,
                            P::NE => x != y,
                            P::ULT => x < y,
                            P::ULE => x <= y,
                            P::UGT => x > y,
                            P::UGE => x >= y,
                            P::SLT => sx < sy,
                            P::SLE => sx <= sy,
                            P::SGT => sx > sy,
                            P::SGE => sx >= sy,
                        }))
                    })
                } else if a.len() == 2 {
                    let x = get_k(a[0], &iter0).map(|v| v & rm);
                    let y = get_k(a[1], &iter0).map(|v| v & rm);
                    if Operation::is_op::<AndOp>(op, ctx) && (x == Some(0) || y == Some(0)) {
                        Some(0)
                    } else if Operation::is_op::<OrOp>(op, ctx)
                        && (x == Some(rm) || y == Some(rm))
                    {
                        Some(rm)
                    } else if let (Some(x), Some(y)) = (x, y) {
                        if Operation::is_op::<AddOp>(op, ctx) {
                            Some(x.wrapping_add(y) & rm)
                        } else if Operation::is_op::<SubOp>(op, ctx) {
                            Some(x.wrapping_sub(y) & rm)
                        } else if Operation::is_op::<AndOp>(op, ctx) {
                            Some((x & y) & rm)
                        } else if Operation::is_op::<OrOp>(op, ctx) {
                            Some((x | y) & rm)
                        } else if Operation::is_op::<XorOp>(op, ctx) {
                            Some((x ^ y) & rm)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(v) = val {
                    iter0.insert(r, v);
                }
            }
        }

        // Check if any `CondBrOp` inside `bset` with an iteration-0 constant
        // condition cuts all paths from `h` back to `h`.
        for &gb in &dom.order {
            if !bset.contains(&gb) {
                continue;
            }
            let Some(term) = gb.deref(ctx).get_terminator(ctx) else {
                continue;
            };
            let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) else {
                continue;
            };
            let cond = term.deref(ctx).get_operand(ctx, 0);
            let Some(&k) = iter0.get(&cond) else {
                continue;
            };
            let take_true = (k & 1) != 0;
            let dead_si = if take_true { 1usize } else { 0usize };
            let live_si = 1usize - dead_si;

            let mut seen_b: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
            seen_b.insert(h);
            let mut rwl = vec![h];
            let mut reaches_h = false;
            'bfs: while let Some(u) = rwl.pop() {
                spend!(1);
                for op in u.deref(ctx).iter(ctx) {
                    if let Some(&(lp, _)) = st.invokes.get(op) {
                        if lp == h {
                            reaches_h = true;
                            break 'bfs;
                        }
                        if bset.contains(&lp) && seen_b.insert(lp) {
                            rwl.push(lp);
                        }
                    }
                }
                if let Some(ut) = u.deref(ctx).get_terminator(ctx) {
                    for (si, s) in ut.deref(ctx).successors(ctx).enumerate() {
                        if u == gb && si == dead_si {
                            continue;
                        }
                        if s == h {
                            reaches_h = true;
                            break 'bfs;
                        }
                        if bset.contains(&s) && seen_b.insert(s) {
                            rwl.push(s);
                        }
                    }
                }
            }
            if !reaches_h && crate::bisect_in("deadback", "") {
                let dst = term.deref(ctx).get_successor(ctx, live_si);
                let ods = if take_true {
                    cb.get_true_dest_operands(ctx)
                } else {
                    cb.get_false_dest_operands(ctx)
                };
                let br = BrOp::new(ctx, dst, ods).get_operation();
                br.insert_before(ctx, term);
                Operation::erase(term, ctx);
                let bs_now = blocks(ctx, f);
                let om: FxHashMap<_, _> = bs_now
                    .iter()
                    .map(|&b| (b, b.deref(ctx).collect_vec(ctx)))
                    .collect();
                crate::helpers::erase_unreachable(ctx, st, &bs_now, &|b| om[&b].clone());
                return 1;
            }
        }
    }
    0
}

/// `PLIRON_INLINE_SIMP`: a `cond_br` or `switch` on a constant becomes a
/// `br` to the taken edge, and the blocks no longer reachable go
/// (`erase_unreachable`). Returns the number of folded branches.
pub fn fold_branches(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    use pliron::r#type::Typed;
    let mut folds: Vec<(Ptr<Operation>, Ptr<BasicBlock>, Vec<Value>)> = vec![];
    for b in blocks(ctx, f) {
        let Some(term) = b.deref(ctx).get_terminator(ctx) else { continue };
        if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
            let Some(k) = const_bits(st, term.deref(ctx).get_operand(ctx, 0)) else { continue };
            let (i, ods) = if k & 1 != 0 {
                (0, cb.get_true_dest_operands(ctx))
            } else {
                (1, cb.get_false_dest_operands(ctx))
            };
            folds.push((term, term.deref(ctx).get_successor(ctx, i), ods));
        } else if let Some(sw) = Operation::get_op::<SwitchOp>(term, ctx) {
            let c = term.deref(ctx).get_operand(ctx, 0);
            let Some(k) = const_bits(st, c) else { continue };
            let crate::types::TyK::Int(w) = crate::types::classify(ctx, c.get_type(ctx)) else { continue };
            if w == 0 || w > 128 {
                continue;
            }
            let m = if w == 128 { u128::MAX } else { (1u128 << w) - 1 };
            let cases = sw.cases(ctx);
            match cases.iter().position(|x| x.value.value().to_u128() & m == k & m) {
                Some(j) => folds.push((term, cases[j].dest, cases[j].dest_opds.clone())),
                None => folds.push((term, sw.default_dest(ctx), sw.default_dest_operands(ctx))),
            }
        }
    }
    let n = folds.len();
    for (term, dst, ods) in folds {
        let br = BrOp::new(ctx, dst, ods).get_operation();
        br.insert_before(ctx, term);
        Operation::erase(term, ctx);
    }
    if n > 0 {
        let bs = blocks(ctx, f);
        let om: FxHashMap<_, _> = bs.iter().map(|&b| (b, b.deref(ctx).collect_vec(ctx))).collect();
        crate::helpers::erase_unreachable(ctx, st, &bs, &|b| om[&b].clone());
    }
    let db = if deadback_on() && has_loop(ctx, f) {
        fold_dead_backedges(ctx, st, f)
    } else {
        0
    };
    n + db
}

thread_local! {
    static TEST_FOLD_PTRINT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn fold_ptrint_on() -> bool {
    TEST_FOLD_PTRINT
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_FOLD_PTRINT", "1"))
}

/// Override `PLIRON_FOLD_PTRINT` on the current thread for `f` (tests).
pub fn with_fold_ptrint_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FOLD_PTRINT.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_FOLD_PTRINT.with(|c| c.replace(Some(on))));
    f()
}

/// Effective power-of-two alignment of `p` when rooted at a local alloca or
/// global symbol through constant-offset GEPs and pointer casts.
fn known_ptr_align(ctx: &Context, st: &State, mut p: Value) -> Option<u128> {
    let mut off: i64 = 0;
    for _ in 0..16 {
        if let Some(&(_, align)) = st.allocas.get(p) {
            if align >= 2 && align.is_power_of_two() {
                let tz = align
                    .trailing_zeros()
                    .min(off.unsigned_abs().trailing_zeros());
                return Some(1u128 << tz);
            }
            return None;
        }
        if let Some(crate::state::ConstVal::Sym { sym, off: soff }) = st.consts.get(p)
            && let Some(g) = st.globals.get(sym)
            && g.align >= 2
            && g.align.is_power_of_two()
        {
            let tot = off.checked_add(*soff)?;
            let tz = g
                .align
                .trailing_zeros()
                .min(tot.unsigned_abs().trailing_zeros());
            return Some(1u128 << tz);
        }
        let d = p.defining_op()?;
        if Operation::is_op::<GetElementPtrOp>(d, ctx) {
            let go = crate::sroa::gep_offset(ctx, st, d)?;
            off = off.checked_add(go)?;
            p = d.deref(ctx).get_operand(ctx, 0);
        } else if Operation::is_op::<BitcastOp>(d, ctx) || Operation::is_op::<FreezeOp>(d, ctx) {
            p = d.deref(ctx).get_operand(ctx, 0);
        } else {
            return None;
        }
    }
    None
}

/// `PLIRON_INLINE_SIMP` / `PLIRON_SROA_POSTSIMP`: integer casts and compares
/// of constants become constants (instcombine covers only two- and
/// three-operand arithmetic). Under `PLIRON_FOLD_PTRINT=1`, also folds
/// `FreezeOp(const)`, `PtrToIntOp(IntToPtrOp(x))`, `PtrToIntOp(null)`,
/// `AndOp(PtrToIntOp(aligned_ptr), low_mask)` and `ICmpOp` on constant
/// provenance-free pointers (`NonNull::dangling() != null`).
pub fn fold_const_ops(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    use crate::types::{TyK, classify};
    use pliron::r#type::Typed;
    use pliron_llvm::attributes::ICmpPredicateAttr as P;
    let ptrint = fold_ptrint_on();
    let ptr_bits = st.target.ptr_bits;
    let width = |ctx: &Context, v: Value| match classify(ctx, v.get_type(ctx)) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        _ => None,
    };
    let mask = |w: u32| if w >= 128 { u128::MAX } else { (1u128 << w) - 1 };
    let sext = |b: u128, w: u32| -> i128 {
        if w >= 128 {
            b as i128
        } else {
            ((b << (128 - w)) as i128) >> (128 - w)
        }
    };
    let const_ptr_addr = |ctx: &Context, st: &State, v: Value| -> Option<u128> {
        if matches!(st.consts.get(v), Some(crate::state::ConstVal::Zero)) {
            return Some(0);
        }
        let d = v.defining_op()?;
        if Operation::is_op::<IntToPtrOp>(d, ctx) {
            let x = d.deref(ctx).get_operand(ctx, 0);
            let xw = width(ctx, x)?;
            let xb = const_bits(st, x)?;
            return Some((xb & mask(xw)) & mask(ptr_bits));
        }
        None
    };
    let mut n = 0;
    for b in blocks(ctx, f) {
        let ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
        for op in ops {
            if op.deref(ctx).get_num_results() != 1 {
                continue;
            }
            let r = op.deref(ctx).get_result(ctx, 0);
            let Some(rw) = width(ctx, r) else { continue };
            let args: Vec<Value> = op.deref(ctx).operands(ctx).collect();
            let k = if Operation::is_op::<ZExtOp>(op, ctx) || Operation::is_op::<TruncOp>(op, ctx) {
                let ([a], Some(w)) = (args.as_slice(), args.first().and_then(|&a| width(ctx, a))) else { continue };
                let Some(x) = const_bits(st, *a) else { continue };
                (x & mask(w)) & mask(rw)
            } else if Operation::is_op::<SExtOp>(op, ctx) {
                let ([a], Some(w)) = (args.as_slice(), args.first().and_then(|&a| width(ctx, a))) else { continue };
                let Some(x) = const_bits(st, *a) else { continue };
                (sext(x & mask(w), w) as u128) & mask(rw)
            } else if ptrint && Operation::is_op::<FreezeOp>(op, ctx) {
                let ([a], Some(w)) = (args.as_slice(), args.first().and_then(|&a| width(ctx, a))) else { continue };
                let Some(x) = const_bits(st, *a) else { continue };
                (x & mask(w)) & mask(rw)
            } else if ptrint && Operation::is_op::<PtrToIntOp>(op, ctx) {
                let [p] = args.as_slice() else { continue };
                if let Some(addr) = const_ptr_addr(ctx, st, *p) {
                    addr & mask(rw)
                } else if let Some(d) = p.defining_op()
                    && Operation::is_op::<IntToPtrOp>(d, ctx)
                {
                    let x = d.deref(ctx).get_operand(ctx, 0);
                    if width(ctx, x) == Some(ptr_bits)
                        && rw == ptr_bits
                        && x != r
                        && x.get_type(ctx) == r.get_type(ctx)
                    {
                        r.replace_all_uses_with(ctx, &x);
                        Operation::erase(op, ctx);
                        n += 1;
                    }
                    continue;
                } else {
                    continue;
                }
            } else if ptrint && Operation::is_op::<AndOp>(op, ctx) {
                let [lhs, rhs] = args.as_slice() else { continue };
                let mut zero_aligned = false;
                for (pv, mv) in [(*lhs, *rhs), (*rhs, *lhs)] {
                    let Some(m) = const_bits(st, mv).map(|b| b & mask(rw)) else {
                        continue;
                    };
                    let Some(pd) = pv.defining_op() else { continue };
                    if !Operation::is_op::<PtrToIntOp>(pd, ctx) {
                        continue;
                    }
                    if let Some(eff) = known_ptr_align(ctx, st, pd.deref(ctx).get_operand(ctx, 0))
                        && m < eff
                    {
                        zero_aligned = true;
                        break;
                    }
                }
                if !zero_aligned {
                    continue;
                }
                0
            } else if let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx) {
                let [a, c] = args.as_slice() else { continue };
                if let Some(w) = width(ctx, *a) {
                    let (Some(x), Some(y)) = (const_bits(st, *a), const_bits(st, *c)) else { continue };
                    let (x, y) = (x & mask(w), y & mask(w));
                    let (sx, sy) = (sext(x, w), sext(y, w));
                    u128::from(match ic.predicate(ctx) {
                        P::EQ => x == y,
                        P::NE => x != y,
                        P::ULT => x < y,
                        P::ULE => x <= y,
                        P::UGT => x > y,
                        P::UGE => x >= y,
                        P::SLT => sx < sy,
                        P::SLE => sx <= sy,
                        P::SGT => sx > sy,
                        P::SGE => sx >= sy,
                    })
                } else if matches!(classify(ctx, a.get_type(ctx)), TyK::Ptr) {
                    if let Some(bit) = crate::irunroll::fold_ptr_icmp(ctx, st, &ic.predicate(ctx), *a, *c) {
                        u128::from(bit)
                    } else if ptrint
                        && let (Some(x), Some(y)) =
                            (const_ptr_addr(ctx, st, *a), const_ptr_addr(ctx, st, *c))
                    {
                        let (sx, sy) = (sext(x, ptr_bits), sext(y, ptr_bits));
                        u128::from(match ic.predicate(ctx) {
                            P::EQ => x == y,
                            P::NE => x != y,
                            P::ULT => x < y,
                            P::ULE => x <= y,
                            P::UGT => x > y,
                            P::UGE => x >= y,
                            P::SLT => sx < sy,
                            P::SLE => sx <= sy,
                            P::SGT => sx > sy,
                            P::SGE => sx >= sy,
                        })
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let cv = if k == 0 {
                crate::state::ConstVal::Zero
            } else {
                crate::state::ConstVal::Bits(k)
            };
            let kv = crate::sroa::mk_const(ctx, st, r.get_type(ctx), cv);
            r.replace_all_uses_with(ctx, &kv);
            Operation::erase(op, ctx);
            n += 1;
        }
    }
    n
}

/// Late constant-branch sweep: `fold_const_ops` + `fold_branches` on
/// every optimizable body. Exists for the post-inline mid-end: constload
/// turns constant-table rows into side-table constants long after the
/// inliner's per-function `simplify_fn` ran, and nothing later folds the
/// comparisons those constants feed, so constant-decided bounds-check
/// panic blocks survive the whole mid-end — dead code the bottom-up IPO
/// scans (nounwind/nowrite/willreturn) cannot ignore, since they scan
/// every block of a body. Linear: one op pass + one branch pass per body,
/// `erase_unreachable` only where a branch folded.
pub fn sweep_const_branches(ctx: &mut Context, st: &mut State) -> usize {
    let mut n = 0;
    for s in crate::bodied(ctx, st) {
        let fop = st.funcs[&s].op;
        if !crate::opt_body(ctx, st, fop) {
            continue;
        }
        fold_const_ops(ctx, st, fop);
        n += fold_branches(ctx, st, fop);
    }
    n
}

/// Whether `f`'s CFG has a cycle (a back edge in a DFS from the entry).
pub fn has_loop(ctx: &Context, f: Ptr<Operation>) -> bool {
    let bs = blocks(ctx, f);
    let Some(&entry) = bs.first() else { return false };
    // 1 = on the DFS stack, 2 = done.
    let mut state: FxHashMap<Ptr<BasicBlock>, u8> = FxHashMap::default();
    let succs = |b: Ptr<BasicBlock>| -> Vec<Ptr<BasicBlock>> {
        b.deref(ctx).get_terminator(ctx).map(|t| t.deref(ctx).successors(ctx).collect()).unwrap_or_default()
    };
    let mut stack: Vec<(Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>)> = vec![(entry, succs(entry))];
    state.insert(entry, 1);
    while let Some((b, rest)) = stack.last_mut() {
        match rest.pop() {
            Some(s) => match state.get(&s) {
                Some(1) => return true,
                Some(_) => {}
                None => {
                    state.insert(s, 1);
                    let ss = succs(s);
                    stack.push((s, ss));
                }
            },
            None => {
                state.insert(*b, 2);
                stack.pop();
            }
        }
    }
    false
}

/// `PLIRON_INLINE_SIMP=1`: simplify a function the bottom-up inliner has
/// finished with, before its callers score it: SROA, const-global loads,
/// instcombine, constant branches, DCE and block merge. LLVM runs its
/// function simplification pipeline on each SCC before the callers' inline
/// decisions; scoring the unsimplified body charged pulldown's
/// `append_text` for all of a derived `PartialEq::eq` that folds to one
/// compare against its constant operand.
pub fn simplify_fn(
    ctx: &mut Context,
    st: &mut State,
    pure: &Pure,
    images: &mut crate::constload::ImageCache,
    f: Ptr<Operation>,
) {
    if st.dbg.is_some() {
        return;
    }
    // `PLIRON_SIMP_PARTS` (debug bisect mask, default all): 1 phisimp,
    // 2 sroa, 4 constload, 8 const casts/compares, 16 instcombine,
    // 32 constant branches, 64 DCE + block merge.
    let parts: u32 = crate::env_get("PLIRON_SIMP_PARTS").and_then(|v| v.parse().ok()).unwrap_or(127);
    if parts & 1 != 0 {
        crate::phisimp::run_fn(ctx, st, f);
    }
    if parts & 2 != 0 {
        crate::sroa::run_fn(ctx, st, f);
    }
    let rounds = if deadback_on() { 3 } else { 2 };
    for _ in 0..rounds {
        let mut changed = 0;
        if parts & 4 != 0 {
            changed += crate::constload::run_fn(ctx, st, f, images);
        }
        if parts & 8 != 0 {
            changed += fold_const_ops(ctx, st, f);
        }
        if parts & 16 != 0 {
            changed += crate::instcombine::run_one(ctx, st, f);
        }
        let folded = if parts & 32 != 0 { fold_branches(ctx, st, f) } else { 0 };
        changed += folded;
        if folded > 0 && parts & 1 != 0 {
            changed += crate::phisimp::run_fn(ctx, st, f);
        }
        if folded > 0 && deadback_on() && parts & 2 != 0 {
            changed += crate::sroa::forward_single_store(ctx, st, f);
        }
        if changed == 0 {
            break;
        }
    }
    if parts & 64 != 0 {
        clean_fn(ctx, st, pure, f);
    }
}

/// `clean_fn` over every optimizable body of the module.
pub fn clean_all(ctx: &mut Context, st: &mut State) -> Cleaned {
    let pure = Pure::new();
    let fns: Vec<Ptr<Operation>> = st
        .funcs
        .iter()
        .filter(|(n, f)| {
            has_body(ctx, f.op)
                && !st.dead_fns.contains(n.as_str())
                && !st.dead_unopt.contains(n.as_str())
                && !st.opt_skip.contains(&f.op)
        })
        .map(|(_, f)| f.op)
        .collect();
    let mut tot = Cleaned::default();
    for f in fns {
        let c = clean_fn(ctx, st, &pure, f);
        tot.ops += c.ops;
        tot.blocks += c.blocks;
    }
    if (tot.ops > 0 || tot.blocks > 0) && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats", "clean {}: pre-inline erased {} ops, merged {} blocks", st.cgu, tot.ops, tot.blocks);
    }
    tot
}

fn dce(ctx: &mut Context, st: &mut State, pure: &Pure, f: Ptr<Operation>) -> usize {
    let mut work: Vec<Ptr<Operation>> = blocks_iter(ctx, f)
        .flat_map(|b| b.deref(ctx).iter(ctx))
        .collect();
    let mut n = 0;
    while let Some(op) = work.pop() {
        if !op.is_live(ctx) {
            continue;
        }
        {
            let o = op.deref(ctx);
            if o.get_num_results() == 0
                || o.results(ctx).any(|r| r.is_used(ctx))
                || o.get_parent_block().is_none()
            {
                continue;
            }
        }
        if !pure.erasable(ctx, st, op) {
            continue;
        }
        let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
        st.nonnull.remove(op);
        st.inbounds.remove(op);
        st.invariant.remove(op);
        st.frozen_loads.remove(op);
        st.volatile.remove(op);
        Operation::erase(op, ctx);
        n += 1;
        for v in opnds {
            if let DefiningEntity::Op(d) = v.defining_entity()
                && d.is_live(ctx)
                && d.deref(ctx).get_parent_block().is_some()
            {
                work.push(d);
            }
        }
    }
    n
}

fn merge_blocks(ctx: &mut Context, st: &mut State, pure: &Pure, f: Ptr<Operation>) -> usize {
    let bs = blocks(ctx, f);
    let Some(&entry) = bs.first() else {
        return 0;
    };
    // Predecessor edge counts and the one terminator feeding each block.
    let mut npred: FxHashMap<Ptr<BasicBlock>, u32> = FxHashMap::default();
    let mut pred_term: FxHashMap<Ptr<BasicBlock>, Ptr<Operation>> = FxHashMap::default();
    for &b in &bs {
        let Some(t) = b.deref(ctx).get_tail() else {
            continue;
        };
        for s in t.deref(ctx).successors(ctx) {
            *npred.entry(s).or_default() += 1;
            pred_term.insert(s, t);
        }
    }
    let pads: FxHashSet<Ptr<BasicBlock>> = st.invokes.iter_unordered().map(|(_, &(lp, _))| lp).collect();
    let pinned_val = |st: &State, v: Value| {
        st.region_frozen.contains(v)
            || st.region_noalias.contains(v)
            || st.frozen.contains(v)
            || st.noalias.contains(v)
            || st.nnargs.contains(v)
            || st.promoted.contains(v)
            || st.allocas.contains(v)
    };
    let scoped_noalias = crate::env_is("PLIRON_SCOPED_NOALIAS", "1");
    let mut n = 0;
    for &b in &bs {
        if b == entry || !b.is_live(ctx) || pads.contains(&b) {
            continue;
        }
        if npred.get(&b) != Some(&1) {
            continue;
        }
        let t = pred_term[&b];
        if Operation::get_opid(t, ctx) != pure.br {
            continue;
        }
        let Some(a) = t.deref(ctx).get_parent_block() else {
            continue;
        };
        if a == b {
            continue;
        }
        // `call; br` of an invoke must stay a block end.
        if let Some(prev) = t.get_prev(ctx)
            && st.invokes.contains(prev)
        {
            continue;
        }
        // Frozen regions: a clone entry is a region id (`region_parent`
        // key, `frozen_loads`/`region_frozen` target), so it stays. Any
        // other block may join its predecessor and take its region: the
        // merged block is never a loop preheader for a loop holding the
        // clone's tagged loads (a clone is entered only through its entry,
        // from the callsite block), so licm's in-region test can't newly
        // pass; where `b` was the deeper region the test only gets stricter.
        if st.region_parent.contains(b) {
            continue;
        }
        // `PLIRON_SCOPED_NOALIAS=1`: a region tag also scopes a `noalias`
        // fact loadfwd uses against stores and calls, so a block must not
        // take a region it was not cloned into (the caller's continuation
        // joining the clone's last block would run "inside" the callee).
        if scoped_noalias && st.region_blocks.get(b) != st.region_blocks.get(a) {
            continue;
        }
        let args: Vec<Value> = b.deref(ctx).arguments(ctx).collect();
        let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
        if args.len() != opnds.len() {
            continue;
        }
        if args.iter().any(|&v| pinned_val(st, v)) {
            continue;
        }
        // An operand defined by `b` itself (an unreachable self-loop).
        if opnds
            .iter()
            .any(|v| matches!(v.defining_entity(), DefiningEntity::Block(d) if d == b))
        {
            continue;
        }
        st.prof_edges.remove(t);
        Operation::erase(t, ctx);
        for (arg, v) in args.iter().zip(&opnds) {
            arg.replace_all_uses_with(ctx, v);
        }
        let ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
        for op in ops {
            op.unlink(ctx);
            op.insert_at_back(a, ctx);
        }
        st.region_blocks.remove(b);
        st.prof_bcount.remove(b);
        BasicBlock::erase(b, ctx);
        n += 1;
    }
    n
}
