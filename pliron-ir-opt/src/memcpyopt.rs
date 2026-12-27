//! memcpyopt call-slot forwarding: `memcpy(%dst, %tmp, n)`/`memmove`
//! where `%tmp` is an `n`-byte alloca forwards every write the temp's
//! use-cone carries — `store`s, `memset`/`memcpy`/`memmove` destinations
//! and `sret` call arguments — onto `%dst` directly, then drops the copy
//! and the temp. `call f(sret %tmp); memcpy(%dst, %tmp, n)` becomes
//! `call f(sret %dst)`; a struct built field-by-field in a temp then
//! whole-copied (`store`, `memcpy`, `memmove` into a parent field or the
//! caller's `sret` slot) writes the field straight into its home.
//! Unwritten ranges of `[0, n)` refine from the temp's uninit alloca
//! bytes to `%dst`'s old ones; reads of the temp rebase onto `%dst` and
//! see the same bytes or an equally-valid undef refinement. Writers must
//! dominate the copy, each writer's committed range must be clear of
//! `dst` touches until the copy would have run, and copy sources plus
//! non-`sret` call arguments must be provably disjoint from `%dst`.
//! `PLIRON_MEMCPYOPT=0` disables it.

use pliron::{
    builtin::{
        attributes::StringAttr,
        types::{IntegerType, Signedness},
    },
    context::{Context, Ptr},
    linked_list::ContainsLinkedList,
    op::Op,
    operation::Operation,
    r#type::{TypeHandle, Typed},
    value::Value,
};
use pliron::builtin::op_interfaces::BranchOpInterface;
use pliron::op::op_cast;
use pliron_llvm::ops::{
    AllocaOp, AtomicLoadOp, AtomicStoreOp, CallIntrinsicOp, CallOp, GetElementPtrOp, ICmpOp,
    LoadOp, SelectOp, StoreOp,
};
use pliron_llvm::types::{FuncType, VoidType};
use rustc_hash::{FxHashMap, FxHashSet};
use pliron::basic_block::BasicBlock;

use crate::domcheck::Dom;
use crate::opt_body;
use crate::sroa::{const_int, gep_offset};
use crate::state::{ArgExt, ConstVal, State};
use crate::types::size_align;

/// `PLIRON_TRACE=pliron::memcpyopt=debug`: why a copy was not forwarded.
macro_rules! why {
    ($($t:tt)*) => {{
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::memcpyopt", "fwd: {}", format!($($t)*));
        }
        return false;
    }};
}

/// The domtree for `f`, built on first use.
fn dom_of<'a>(
    ctx: &Context,
    st: &State,
    slot: &'a mut Option<Dom>,
    f: Ptr<Operation>,
) -> Option<&'a Dom> {
    if slot.is_none() {
        *slot = Some(Dom::new(ctx, st, f)?);
    }
    slot.as_ref()
}

/// The per-function incoming-edge map for block arguments, built on
/// first need — a parameter the forwards below never resolve never pays
/// for the walk.
fn inc_of<'a>(
    ctx: &Context,
    f: Ptr<Operation>,
    slot: &'a mut Option<IncMap>,
) -> Option<&'a IncMap> {
    if slot.is_none() {
        *slot = Some(incoming_map(ctx, f));
    }
    slot.as_ref()
}

/// `a` strictly dominates `b` — same block settled by op order, others
/// by the domtree.
fn op_dominates(
    ctx: &Context,
    st: &State,
    dom: &mut Option<Dom>,
    f: Ptr<Operation>,
    a: Ptr<Operation>,
    b: Ptr<Operation>,
) -> bool {
    crate::domcheck::op_dominates(ctx, st, dom, f, a, b)
}

/// Is any op in `set` strictly between `prod` and `m`? Ops before `prod`
/// still see `dst`'s old bytes, which the forward doesn't change; ops
/// dominated by `m` see the producer's bytes either way. An op in between
/// could observe the difference. Same-block position is settled by op
/// order, cross-block by the domtree (`m` being strictly dominated by
/// `prod`, a third block is "before prod" only if it dominates `prod`'s).
/// Whether `PLIRON_MEMCPYOPT_PATHWIN` may treat sibling blocks outside
/// `prod..m` paths as clear of touches for this window. Under
/// `PLIRON_MEMCPYOPT_PW_LOOP=1`, partial non-`sret` forwards inside loops
/// stay conservative (forwarding cold error-path partial writes into a
/// hot loop body forces `sroa` to preserve unwritten bytes as loop-carried
/// phis — `lz4_flex`'s `decompress` grew 2 -> 15 header params).
/// Whether the union of `writers` covers every byte in `[0, n)`.
/// Unlike a single `(0, n)` check, this still treats a field-by-field
/// struct init (`[0, 8)` + `[8, 16)`) as full coverage while blocking
/// genuinely partial writes (`Err` tag 8 B into a 24 B `Result` slot).
fn writers_cover(writers: &[(Ptr<Operation>, u64, u64)], n: u64) -> bool {
    let mut ranges: Vec<(u64, u64)> = writers.iter().map(|&(_, a, b)| (a, b)).collect();
    ranges.sort_unstable();
    let mut end = 0u64;
    for (lo, hi) in ranges {
        if lo > end {
            return false;
        }
        end = end.max(hi);
        if end >= n {
            return true;
        }
    }
    end >= n
}

fn pathwin_ok_for(
    ctx: &Context,
    st: &State,
    dom: &mut Option<Dom>,
    loops: &mut Option<FxHashMap<Ptr<BasicBlock>, u32>>,
    f: Ptr<Operation>,
    sret_args: &[Value],
    dbase: Value,
    full_range: bool,
    ops: &[Ptr<Operation>],
) -> bool {
    pathwin_ok_for_with(
        ctx,
        st,
        dom,
        loops,
        f,
        sret_args,
        dbase,
        full_range,
        ops,
        pliron_cfg::env_is("PLIRON_MEMCPYOPT_PW_LOOP", "1"),
    )
}

#[allow(clippy::too_many_arguments)]
fn pathwin_ok_for_with(
    ctx: &Context,
    st: &State,
    dom: &mut Option<Dom>,
    loops: &mut Option<FxHashMap<Ptr<BasicBlock>, u32>>,
    f: Ptr<Operation>,
    sret_args: &[Value],
    dbase: Value,
    full_range: bool,
    ops: &[Ptr<Operation>],
    pw_loop: bool,
) -> bool {
    if !pw_loop {
        return true;
    }
    if sret_args.contains(&dbase) || full_range {
        return true;
    }
    if loops.is_none() {
        let Some(d) = dom_of(ctx, st, dom, f) else {
            return true;
        };
        *loops = Some(d.loop_depths(ctx, st));
    }
    let depths = loops.as_ref().unwrap();
    ops.iter().all(|o| {
        o.deref(ctx)
            .get_parent_block()
            .is_none_or(|b| depths.get(&b).copied().unwrap_or(0) == 0)
    })
}

fn any_between(
    ctx: &Context,
    st: &State,
    dom: &mut Option<Dom>,
    f: Ptr<Operation>,
    m: Ptr<Operation>,
    prod: Ptr<Operation>,
    set: &FxHashSet<Ptr<Operation>>,
    pathwin_ok: bool,
) -> bool {
    let pathwin = pathwin_ok && pliron_cfg::env_is("PLIRON_MEMCPYOPT_PATHWIN", "1");
    any_between_with(ctx, st, dom, f, m, prod, set, pathwin)
}

#[allow(clippy::too_many_arguments)]
fn any_between_with(
    ctx: &Context,
    st: &State,
    dom: &mut Option<Dom>,
    f: Ptr<Operation>,
    m: Ptr<Operation>,
    prod: Ptr<Operation>,
    set: &FxHashSet<Ptr<Operation>>,
    pathwin: bool,
) -> bool {
    let (mb, pb) = (
        m.deref(ctx).get_parent_block().unwrap(),
        prod.deref(ctx).get_parent_block().unwrap(),
    );
    let mut same_m: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    let mut same_p: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    let mut other: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    for &uo in set {
        match uo.deref(ctx).get_parent_block() {
            Some(b) if b == mb => {
                same_m.insert(uo);
            }
            Some(b) if b == pb => {
                same_p.insert(uo);
            }
            Some(b) => {
                other.insert(b);
            }
            None => return true,
        }
    }
    if !same_m.is_empty() {
        // One walk: uses before `prod` (same block only) or after `m`.
        // `prod` in another block dominates this one, so the window is
        // already open at the block head.
        let mut window = pb != mb;
        let mut cur = mb.deref(ctx).iter(ctx).next();
        while let Some(o) = cur {
            if pb == mb && o == prod {
                window = true;
            }
            if o == m {
                window = false;
            }
            if !window {
                same_m.remove(&o);
            }
            cur = o.get_next(ctx);
        }
        if !same_m.is_empty() {
            return true;
        }
    }
    if !same_p.is_empty() {
        let mut cur = pb.deref(ctx).iter(ctx).next();
        while let Some(o) = cur {
            if o == prod {
                break;
            }
            same_p.remove(&o);
            cur = o.get_next(ctx);
        }
        if !same_p.is_empty() {
            return true;
        }
    }
    if let Some(d) = (!other.is_empty()).then(|| dom_of(ctx, st, dom, f)).flatten() {
        let cand: Vec<Ptr<BasicBlock>> = other
            .iter()
            .copied()
            .filter(|&b| !(d.dominates(mb, b) || d.dominates(b, pb)))
            .collect();
        if cand.is_empty() || !pathwin {
            return !cand.is_empty();
        }
        // `PLIRON_MEMCPYOPT_PATHWIN`: the dominator test calls every
        // sibling block "between" — in a function with several `return`
        // sites each `store tmp; memcpy(sret, tmp)` pair was refused for
        // the other sites' copies into the same `sret` (the dsa
        // interpreter's `step_one` copied its 160-byte result on every
        // step). A block is between only if it lies on a path from
        // `prod` to `m`: with both in one block there is none, and
        // otherwise it reaches `m`'s block backwards without crossing
        // `prod`'s (which dominates `m`'s, so such a block is also
        // reachable from it). Routes that leave through `m` and come
        // back are the callers' wrap checks, not this window.
        if pb == mb {
            return false;
        }
        let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
        let mut stack: Vec<Ptr<BasicBlock>> = mb.preds(ctx).into_iter().collect();
        while let Some(b) = stack.pop() {
            if b == pb || !seen.insert(b) {
                continue;
            }
            if seen.len() > 256 {
                return true;
            }
            stack.extend(b.preds(ctx));
        }
        cand.iter().any(|b| seen.contains(b))
    } else {
        !other.is_empty()
    }
}

/// The byte width `op` reads through pointer operand `i` of a chain that
/// started at `tmp`, or `None` when `op` is not a pure reader (stores and
/// copy destinations write; calls, compares and block args can observe
/// `tmp`'s address itself).
fn leaf_read(ctx: &Context, st: &State, op: Ptr<Operation>, i: usize) -> Option<u64> {
    if st.volatile.contains(op) {
        return None;
    }
    if Operation::is_op::<LoadOp>(op, ctx) && i == 0 {
        return Some(size_align(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).0);
    }
    if i == 1
        && matches!(
            st.intrinsics.get(op).map(|s| s.as_str()),
            Some("llvm.memcpy" | "llvm.memmove")
        )
    {
        return op
            .deref(ctx)
            .operands(ctx)
            .nth(2)
            .and_then(|v| const_int(ctx, st, v))
            .and_then(|n| u64::try_from(n).ok());
    }
    // A call operand that is a frozen `&T` (`arg_ro` + `arg_noalias`): the
    // callee reads up to `arg_extent` bytes at the call's position and the
    // borrow's scope ends when it returns — a bounded read. Invokes and
    // black_box barriers stay opaque; `sret`/`ByVal` operands are not
    // reads (leaf_write and escape respectively).
    if st.invokes.contains(op) {
        return None;
    }
    let ci = st.calls.get(op)?;
    if ci.bb {
        return None;
    }
    let nopd = op.deref(ctx).get_num_operands();
    let first_arg = nopd - ci.exts.params.len().min(nopd);
    let ai = i.checked_sub(first_arg)?;
    if ci.exts.params.get(ai) != Some(&ArgExt::None) {
        return None;
    }
    let ro = ci.arg_ro.as_ref().and_then(|v| v.get(ai)).copied() == Some(true);
    let na = ci.arg_noalias.as_ref().and_then(|v| v.get(ai)).copied() == Some(true);
    if !(ro && na) {
        return None;
    }
    ci.arg_extent.as_ref().and_then(|e| e.get(ai)).map(|&(n, _)| n)
}

/// The block argument terminator `op`'s operand `i` forwards, when `i`
/// lies in a successor's operand range. Other operand positions — a
/// `cond_br` condition, a `br_table` index — are scalar uses, not
/// pointer forwarding.
fn succ_param(ctx: &Context, op: Ptr<Operation>, i: usize) -> Option<Value> {
    let o = Operation::get_op_dyn(op, ctx);
    let br = op_cast::<dyn BranchOpInterface>(&*o)?;
    for (si, s) in op.deref(ctx).successors(ctx).enumerate() {
        let r = br.successor_operand_range(ctx, si);
        if r.contains(&i) {
            return Some(s.deref(ctx).get_argument(ctx, i - r.start));
        }
    }
    None
}

/// The byte width `op` writes through a `tmp`-derived pointer at operand
/// `i`, when it is a pure writer: a typed store, a memory intrinsic's
/// destination, or a call's `sret` argument — the whole return region
/// per `arg_extent`. Volatile ops, invokes, and uses that merely carry
/// the pointer (callee operands, non-`sret` args, GEP indices) refuse.
fn leaf_write(ctx: &Context, st: &State, op: Ptr<Operation>, i: usize) -> Option<u64> {
    if st.volatile.contains(op) || st.invokes.contains(op) {
        return None;
    }
    if Operation::is_op::<StoreOp>(op, ctx) {
        return (i == 1)
            .then(|| size_align(ctx, op.deref(ctx).get_operand(ctx, 0).get_type(ctx)).0);
    }
    if i == 0
        && matches!(
            st.intrinsics.get(op).map(|s| s.as_str()),
            Some("llvm.memcpy" | "llvm.memmove" | "llvm.memset")
        )
    {
        return op
            .deref(ctx)
            .operands(ctx)
            .nth(2)
            .and_then(|v| const_int(ctx, st, v))
            .and_then(|n| u64::try_from(n).ok());
    }
    let ci = st.calls.get(op)?;
    let nopd = op.deref(ctx).get_num_operands();
    let first_arg = nopd - ci.exts.params.len().min(nopd);
    let ai = i.checked_sub(first_arg)?;
    if ci.exts.params.get(ai) != Some(&ArgExt::SRet) {
        return None;
    }
    ci.arg_extent
        .as_ref()
        .and_then(|e| e.get(ai))
        .map(|&(n, _)| n)
}

/// `tmp`'s use-cone, classified for forwarding: every path through
/// constant GEPs must end at a pure read or write of `[0, n)` — the
/// copy's extent, which is also `tmp`'s alloca size. Returns the chain
/// roots to rebase (every non-marker direct use), the writer ops with
/// their `[lo, hi)` ranges in `tmp`, the reader ops likewise, and the
/// lifetime markers to erase. Anything that can observe `tmp`'s
/// address — compares, `ptrtoint`, block args, call operands,
/// non-constant GEPs — refuses the cone.
fn tmp_flow(
    ctx: &Context,
    st: &State,
    m: Ptr<Operation>,
    tmp: Value,
    n: u64,
) -> Option<(
    Vec<(Ptr<Operation>, usize)>,
    Vec<(Ptr<Operation>, u64, u64)>,
    Vec<(Ptr<Operation>, u64, u64)>,
    Vec<Ptr<Operation>>,
)> {
    let mut roots: Vec<(Ptr<Operation>, usize)> = Vec::new();
    let mut writers: Vec<(Ptr<Operation>, u64, u64)> = Vec::new();
    let mut readers: Vec<(Ptr<Operation>, u64, u64)> = Vec::new();
    let mut marks: Vec<Ptr<Operation>> = Vec::new();
    let mut seen = 0usize;
    // `(value, offset)` pairs already walked — a block param can carry the
    // temp's pointer back into its own block (loop-carried), so the cone
    // is a graph, not a tree.
    let mut done: FxHashSet<(Value, u64)> = FxHashSet::default();
    let mut work: Vec<(Value, u64, bool)> = vec![(tmp, 0, true)];
    while let Some((p, bo, root)) = work.pop() {
        if !done.insert((p, bo)) {
            continue;
        }
        for u in p.uses_iter(ctx) {
            seen += 1;
            if seen > 512 {
                return None;
            }
            let op = u.user_op();
            let i = u.find_index(ctx);
            if op == m {
                continue;
            }
            if matches!(
                st.intrinsics.get(op).map(|s| s.as_str()),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) {
                if root {
                    marks.push(op);
                }
                continue;
            }
            if root {
                roots.push((op, i));
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) && i == 0 {
                let nb = gep_offset(ctx, st, op).and_then(|o| (bo as i64).checked_add(o))?;
                if nb < 0 {
                    return None;
                }
                work.push((op.deref(ctx).get_result(ctx, 0), nb as u64, false));
            } else if let Some(param) = succ_param(ctx, op, i) {
                // A branch argument carries the derived pointer to the
                // target's parameter — the parameter's own uses classify
                // from there. Only the temp's edge is rebased; other edges
                // keep feeding the param their own pointers, so merged
                // params stay correct.
                work.push((param, bo, false));
            } else if let Some(w) = leaf_read(ctx, st, op, i) {
                if bo + w > n {
                    return None;
                }
                readers.push((op, bo, bo + w));
            } else if let Some(w) = leaf_write(ctx, st, op, i) {
                if bo + w > n {
                    return None;
                }
                writers.push((op, bo, bo + w));
            } else {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(
                        target: "pliron::memcpyopt",
                        "tmp use is opaque: {}",
                        Operation::get_opid(op, ctx)
                    );
                }
                return None;
            }
        }
    }
    Some((roots, writers, readers, marks))
}

#[cfg(test)]
thread_local! {
    /// `Some(on)` overrides `PLIRON_MEMCPYOPT_MOVEMARK` (tests).
    static TEST_MOVEMARK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides `PLIRON_MEMCPYOPT_NOPCOPY` (tests).
    static TEST_NOPCOPY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn movemark() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_MOVEMARK.with(|c| c.get()) {
        return on;
    }
    crate::env_is("PLIRON_MEMCPYOPT_MOVEMARK", "1")
}

/// `PLIRON_MEMCPYOPT_NOPCOPY=1` (opt-in): erase `memcpy`/`memmove` ops
/// whose dst and src resolve to the same `(base, offset)` — a copy onto
/// itself is a no-op. MIR identity moves and block-arg forwarding both
/// leave them (`phisimp` binding `memcpy(p <- a)`'s `p` to `a`), and one
/// surviving copy keeps its alloca out of `sroa` (`accesses` refuses a
/// self-copy outright, so the whole temp — e.g. an `Option<enum>` the
/// caller only discriminates — round-trips through the stack).
fn nopcopy() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_NOPCOPY.with(|c| c.get()) {
        return on;
    }
    crate::env_is("PLIRON_MEMCPYOPT_NOPCOPY", "1")
}

/// `v` as `(base, byte-offset)` with constant-offset GEPs peeled, `None`
/// past 16 links. Base may be any value — an alloca, an entry param, a
/// block argument; only the pair equality matters to the callers.
fn ptr_base(ctx: &Context, st: &State, mut v: Value) -> Option<(Value, i64)> {
    let mut off = 0i64;
    for _ in 0..16 {
        match v.defining_op() {
            Some(g) if Operation::is_op::<GetElementPtrOp>(g, ctx) => {
                off = off.checked_add(gep_offset(ctx, st, g)?)?;
                v = g.deref(ctx).get_operand(ctx, 0);
            }
            _ => return Some((v, off)),
        }
    }
    None
}

/// Erase `m`, a `memcpy`/`memmove` with identical ends. `llvm.memcpy`
/// forbids any other overlap, so equal pointers are the only sound
/// aliasing case; `memmove` self-copies are no-ops the same way.
fn kill_nopcopy(ctx: &mut Context, st: &mut State, m: Ptr<Operation>) -> bool {
    let dst = m.deref(ctx).get_operand(ctx, 0);
    let src = m.deref(ctx).get_operand(ctx, 1);
    // `None` pairs must not compare equal: two unresolvable pointers are
    // not known-identical.
    match (ptr_base(ctx, st, dst), ptr_base(ctx, st, src)) {
        (Some(d), Some(s)) if d == s => {}
        _ => return false,
    }
    st.intrinsics.remove(m);
    Operation::erase(m, ctx);
    true
}

/// True if `op` unconditionally writes every byte of its `[lo, hi)` range in
/// `src` through a direct constant-offset GEP chain (no block-argument pointer
/// merges). `sret` calls are excluded: a callee may write only part of an
/// `sret` slot (e.g. an enum discriminant leaving payload bytes untouched), so
/// they remain in `may_wmask` only.
fn direct_tmp_write(ctx: &Context, st: &State, src: Value, op: Ptr<Operation>) -> bool {
    let ptr = if Operation::is_op::<StoreOp>(op, ctx) {
        Some(op.deref(ctx).get_operand(ctx, 1))
    } else if matches!(
        st.intrinsics.get(op).map(|s| s.as_str()),
        Some("llvm.memcpy" | "llvm.memmove" | "llvm.memset")
    ) {
        Some(op.deref(ctx).get_operand(ctx, 0))
    } else {
        None
    };
    let Some(mut p) = ptr else {
        return false;
    };
    for _ in 0..8 {
        if p == src {
            return true;
        }
        let Some(def) = p.defining_op() else {
            return false;
        };
        if Operation::is_op::<GetElementPtrOp>(def, ctx) {
            p = def.deref(ctx).get_operand(ctx, 0);
        } else {
            return false;
        }
    }
    false
}

/// Move `mk`, a `lifetime.start` of `dbase` that sits between the
/// forwarded writers and their copy, to just ahead of the first writer.
/// Only when every writer is in `mk`'s block ahead of it, no operation
/// from the first writer up to `mk` touches `dbase` (the writers still
/// address the temp here) or is another of its markers, and `mk`'s
/// operands are defined ahead of the new place. `false` leaves it alone.
fn move_start_marker(
    ctx: &mut Context,
    st: &State,
    dbase: Value,
    size: u64,
    mk: Ptr<Operation>,
    wset: &FxHashSet<Ptr<Operation>>,
    dmarks: &FxHashSet<Ptr<Operation>>,
) -> bool {
    if st.intrinsics.get(mk).map(|s| s.as_str()) != Some("llvm.lifetime.start") {
        return false;
    }
    let Some(b) = mk.deref(ctx).get_parent_block() else {
        return false;
    };
    let ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
    let Some(mi) = ops.iter().position(|&o| o == mk) else {
        return false;
    };
    let Some(first) = ops[..mi].iter().position(|o| wset.contains(o)) else {
        return false;
    };
    // Every writer is in this block, ahead of the marker.
    if ops[..mi].iter().filter(|o| wset.contains(o)).count() != wset.len() {
        return false;
    }
    let Some(touch) = base_touches(ctx, st, dbase, size, 0, size) else {
        return false;
    };
    let window: FxHashSet<Ptr<Operation>> = ops[first..mi].iter().copied().collect();
    if window.iter().any(|o| dmarks.contains(o) || touch.contains_key(o)) {
        return false;
    }
    // An operand computed inside the window would be used before its
    // definition.
    let n = mk.deref(ctx).get_num_operands();
    for k in 0..n {
        let v = mk.deref(ctx).get_operand(ctx, k);
        if v.defining_op().is_some_and(|d| window.contains(&d)) {
            return false;
        }
    }
    mk.unlink(ctx);
    mk.insert_before(ctx, ops[first]);
    true
}

/// Insert `[lo, hi)` into a sorted, coalesced half-open interval set.
/// The use-cone walk caps the number of accesses feeding these sets, so
/// the quadratic-looking insertion stays bounded by that same small cap.
fn range_insert(rs: &mut Vec<(u64, u64)>, lo: u64, hi: u64) {
    if lo >= hi {
        return;
    }
    // `rs` is sorted with gaps between its intervals (every set here is
    // built from empty by these functions): the new range absorbs the
    // run of intervals it overlaps or touches, `[i, j)`.
    let i = rs.partition_point(|&(_, b)| b < lo);
    let j = rs.partition_point(|&(a, _)| a <= hi);
    if i == j {
        rs.insert(i, (lo, hi));
        return;
    }
    rs[i] = (lo.min(rs[i].0), hi.max(rs[j - 1].1));
    rs.drain(i + 1..j);
}

/// Does `[lo, hi)` intersect the interval set?
fn range_overlaps(rs: &[(u64, u64)], lo: u64, hi: u64) -> bool {
    rs.iter().any(|&(a, b)| lo < b && a < hi)
}

/// Remove `[lo, hi)` from the sorted, coalesced interval set.
fn range_subtract(rs: &mut Vec<(u64, u64)>, lo: u64, hi: u64) {
    if lo >= hi {
        return;
    }
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(rs.len() + 1);
    for &(a, b) in rs.iter() {
        if hi <= a || b <= lo {
            out.push((a, b));
            continue;
        }
        if a < lo {
            out.push((a, lo.min(b)));
        }
        if hi < b {
            out.push((hi.max(a), b));
        }
    }
    *rs = out;
}

/// A route state's at-risk bytes are exact while they stay small. Past
/// this cap collapse them to their hull: that adds bytes to the scan
/// (conservative — it can only refuse) and keeps one memcpy's route
/// state bounded independent of how fragmentation alternates in a loop.
const MAX_ROUTE_RANGES: usize = 16;

/// Fixed per-copy budget for the mirror dataflow. The cap makes the
/// pass linear in the number of memcpy candidates; 32768 is enough for
/// the large loop-shaped held-out functions to reach their fixed point
/// (the old byte-blind scan used 8192 for a less precise per-route walk).
const DST_SCAN_BUDGET: usize = 32768;

fn cap_route_ranges(rs: &mut Vec<(u64, u64)>) {
    if rs.len() > MAX_ROUTE_RANGES {
        let hull = (rs.first().unwrap().0, rs.last().unwrap().1);
        rs.clear();
        rs.push(hull);
    }
}

/// Union `add` into a normalized interval set; returns whether it grew.
/// A range inside one interval of the (normalized) set adds nothing; any
/// other non-empty range grows it, and the hull a cap may take is larger
/// still. The set is capped on entry, so an unchanged set needs no cap.
fn add_ranges(rs: &mut Vec<(u64, u64)>, add: &[(u64, u64)]) -> bool {
    let mut grew = false;
    for &(lo, hi) in add {
        if lo < hi && !rs.iter().any(|&(a, b)| a <= lo && hi <= b) {
            range_insert(rs, lo, hi);
            grew = true;
        }
    }
    if grew {
        cap_route_ranges(rs);
    }
    grew
}

/// The `dst`-reader mirror scan, shared by the coverage and dominance
/// paths of `try_forward`: the transform drops `m`'s write, so a `dst`
/// read sees the last write among {plain `dst` writes, `m`} before it —
/// after the rebase, among {plain `dst` writes, `tmp` writers}. Walking
/// backward from each op that may read the copy range, a route carries
/// the reader bytes no later `dst` write seen on that route provably
/// hides. `m` writes the whole copy and hides them all; a plain `dst`
/// write subtracts exactly the byte ranges it writes. A `tmp` writer
/// overlapping any byte still at risk means the write sat between the
/// hiding write (or the copy) and the reader — its new bytes would leak
/// into `dst` ahead of schedule. Pure reads are transparent (they change
/// nothing) and `Other` is too — it may not write, so it can't hide a
/// byte — while calls and escapes are seeded like plain readers: their
/// own consistency is proven by their own backward scan. Routes reaching
/// pred-less blocks leave `dst` alloca-undef on both sides. Returns the
/// refusal reason, `None` when every route is clean.
///
/// Byte precision matters in both directions. Treating a one-byte `dst`
/// store as hiding the whole route was unsound: the unhidden bytes of a
/// larger post-loop read still saw rejected-iteration `tmp` writes
/// (`tests/pwritecut`). Subtracting only covered bytes also keeps the
/// old intended precision: a read completely hidden by a later partial
/// write can still forward. Interval subtraction is linear in the tiny
/// interval list, route states are capped by `MAX_ROUTE_RANGES`, and the
/// op budget below is a fixed per-copy constant.
fn dst_reader_scan(
    ctx: &Context,
    touch: &Touches,
    writers: &[(Ptr<Operation>, u64, u64)],
    m: Ptr<Operation>,
    n: u64,
) -> Option<&'static str> {
    let mut wmap: FxHashMap<Ptr<Operation>, Vec<(u64, u64)>> = FxHashMap::default();
    for &(w, lo, hi) in writers {
        range_insert(wmap.entry(w).or_default(), lo, hi);
    }

    // Backward byte dataflow over blocks. `out[b]` is the union, at the
    // end of `b`, of reader bytes not yet provably hidden by a later
    // `dst` write on some suffix. Unioning at control-flow joins is the
    // right precision for this question: the property is existential
    // over routes and bytes, and the transfer through a block applies
    // the writes common to that block's suffix. Scanning backward, a
    // reader adds the bytes it may read, a located write subtracts only
    // the bytes it must write, and `m` clears the whole copy range.
    let mut out: FxHashMap<Ptr<BasicBlock>, Vec<(u64, u64)>> = FxHashMap::default();
    let mut work: Vec<Ptr<BasicBlock>> = Vec::new();
    let mut inwork: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    for (&r, access) in touch {
        if access.kind != TouchKind::Write {
            if let Some(rb) = r.deref(ctx).get_parent_block() {
                if inwork.insert(rb) {
                    work.push(rb);
                }
            }
        }
    }

    // One lookup per op: its `tmp` writer ranges and its `dst` touch.
    type Info<'a> = (Option<&'a [(u64, u64)]>, Option<&'a BaseTouch>);
    let mut info: FxHashMap<Ptr<Operation>, Info<'_>> = FxHashMap::default();
    for (&o, wr) in &wmap {
        info.insert(o, (Some(wr.as_slice()), None));
    }
    for (&o, access) in touch {
        info.entry(o).or_insert((None, None)).1 = Some(access);
    }
    let is_reader = |o: &Ptr<Operation>| {
        info.get(o).and_then(|e| e.1).is_some_and(|a| a.kind != TouchKind::Write)
    };

    let mut steps = 0usize;
    let mut ops: Vec<Ptr<Operation>> = Vec::new();
    let mut bytes: Vec<(u64, u64)> = Vec::new();
    while let Some(b) = work.pop() {
        inwork.remove(&b);
        bytes.clear();
        if let Some(ob) = out.get(&b) {
            bytes.extend_from_slice(ob);
        }
        ops.clear();
        b.deref(ctx).extend_vec(ctx, &mut ops);
        // The block's earliest reader, found when the break below first
        // asks for it.
        let mut first_reader: Option<Option<usize>> = None;
        for (pos, o) in ops.iter().copied().enumerate().rev() {
            steps += 1;
            if steps > DST_SCAN_BUDGET {
                return Some("route scan over budget");
            }
            let e = info.get(&o);
            if let Some(&(Some(wr), _)) = e {
                if wr.iter().any(|&(lo, hi)| range_overlaps(&bytes, lo, hi)) {
                    return Some("tmp write reaches a dst reader after the copy");
                }
            }
            if o == m {
                bytes.clear();
                continue;
            }
            let Some(&(_, Some(access))) = e else {
                continue;
            };
            match access.kind {
                TouchKind::Write => {
                    for &(lo, hi) in &access.ranges {
                        range_subtract(&mut bytes, lo, hi);
                    }
                    cap_route_ranges(&mut bytes);
                }
                TouchKind::Read | TouchKind::Other => {
                    // `Other` may observe through an unlocated or
                    // otherwise unknown extent, so it is a reader of the
                    // whole copy. A pure reader with any unknown access
                    // is conservative in the same way; otherwise use
                    // exactly the ranges `base_touches` placed in it.
                    if access.kind == TouchKind::Other || access.unknown {
                        add_ranges(&mut bytes, &[(0, n)]);
                    } else {
                        add_ranges(&mut bytes, &access.ranges);
                    }
                }
            }
            // Once the propagated bytes are gone and the earliest reader
            // in this block has been seeded, earlier ops cannot affect
            // any reader whose suffix passes through this block.
            if bytes.is_empty()
                && first_reader
                    .get_or_insert_with(|| ops.iter().position(is_reader))
                    .is_none_or(|r| pos <= r)
            {
                break;
            }
        }
        if bytes.is_empty() {
            continue;
        }
        for p in b.preds(ctx) {
            if add_ranges(out.entry(p).or_default(), &bytes) && inwork.insert(p) {
                work.push(p);
            }
        }
    }
    None
}

/// Forward `m = memcpy|memmove(dst, tmp, n)` where `tmp` is an `n`-byte
/// alloca: rebase every `tmp`-rooted pointer to `dbase + doff` and drop
/// `m`, the temp and its markers. Each writer's bytes then land in `dst`
/// at the writer's own position instead of at `m`, which is exact for
/// the ranges any writer covers and a valid undef refinement for the
/// rest (the unwritten tail is `tmp`'s uninit alloca bytes either way).
/// Soundness rests on four checks, all below: every writer dominates `m`
/// (post-`m` `tmp` writes would leak into `dst`); a copy writer's source
/// is provably disjoint from `dst` (an `llvm.memcpy` would otherwise
/// trade guaranteed-disjoint semantics for possibly-overlapping, and an
/// aliased read would observe `dst`'s new bytes early — `memmove` gets
/// the same check); no op touches `dst`'s copy range between a writer
/// and `m` (it would see the write early); and `tmp`'s use-cone is only
/// reads and writes inside `[0, n)` through constant GEPs.
/// `PLIRON_MEMCPYOPT_WALKMEMO`: per-function walks the candidates of one
/// function would otherwise each redo. Every entry is a pure function of
/// the IR, and `try_forward_sret`/`srcfwd_one` change the IR only on the
/// way to `true` (`kill_nopcopy` included), so the callers clear the memo
/// then and an entry is the walk a candidate would make itself.
#[derive(Default)]
struct WalkMemo {
    on: bool,
    /// `base_walk(dbase, size)` of a forward's destination.
    dst: FxHashMap<(Value, u64), Option<Option<BaseWalk>>>,
    /// The function's ops `may_write_nonlocal` accepts.
    nonlocal: Option<Vec<Ptr<Operation>>>,
}

impl WalkMemo {
    fn new() -> Self {
        WalkMemo { on: pliron_cfg::env_is("PLIRON_MEMCPYOPT_WALKMEMO", "1"), ..Default::default() }
    }
    fn clear(&mut self) {
        self.dst.clear();
        self.nonlocal = None;
    }
}

#[cfg(test)]
fn try_forward(
    ctx: &mut Context,
    st: &mut State,
    f: Ptr<Operation>,
    dom: &mut Option<Dom>,
    pin: &mut Option<IncMap>,
    sret_args: &[Value],
    m: Ptr<Operation>,
) -> bool {
    try_forward_sret(ctx, st, f, dom, pin, &mut None, &mut WalkMemo::default(), sret_args, 0, 1, m)
}

#[allow(clippy::too_many_arguments)]
fn try_forward_sret(
    ctx: &mut Context,
    st: &mut State,
    f: Ptr<Operation>,
    dom: &mut Option<Dom>,
    pin: &mut Option<IncMap>,
    loops: &mut Option<FxHashMap<Ptr<BasicBlock>, u32>>,
    memo: &mut WalkMemo,
    sret_args: &[Value],
    sret_size: u64,
    sret_align: u64,
    m: Ptr<Operation>,
) -> bool {
    if st.volatile.contains(m)
        || !matches!(
            st.intrinsics.get(m).map(|s| s.as_str()),
            Some("llvm.memcpy" | "llvm.memmove")
        )
        || st.invokes.contains(m)
    {
        return false;
    }
    let o: Vec<Value> = m.deref(ctx).operands(ctx).collect();
    let (dst, src) = (o[0], o[1]);
    if nopcopy() && kill_nopcopy(ctx, st, m) {
        return true;
    }
    let Some(n) = const_int(ctx, st, o[2]).and_then(|n| u64::try_from(n).ok()) else {
        return false;
    };
    let Some(a) = src.defining_op() else {
        return false;
    };
    if !Operation::is_op::<AllocaOp>(a, ctx) || st.allocas.get(src).map(|x| x.0) != Some(n) {
        return false;
    }
    let Some((roots, writers, readers, marks)) = tmp_flow(ctx, st, m, src, n) else {
        why!("src has opaque or out-of-range uses");
    };
    let all_dom = writers
        .iter()
        .all(|&(w, _, _)| op_dominates(ctx, st, dom, f, w, m));
    // A `memcpy(tmp, tmp)` would rebase into `memcpy(p, p)` — overlap an
    // `llvm.memcpy` forbids. Rare enough to refuse outright.
    if readers.iter().any(|r| writers.iter().any(|w| w.0 == r.0)) {
        why!("self-copy through the temp");
    }
    // Where `tmp`'s range lands in `dst`: the caller's `sret` arg (at
    // offset 0 or a constant-offset aligned field inside it), or a
    // constant-offset field of an alloca it fits inside.
    // `PLIRON_MEMCPYOPT_NOALIASDST=1`: also into the pointee of one of the
    // function's own `noalias` parameters (`&mut T`), see `noalias_dst`.
    let talign = st.allocas.get(src).map(|x| x.1).unwrap_or(1);
    let mut param_dst: Option<u64> = None;
    let mut is_sret_dst = false;
    let (dbase, doff) = if let Some((sb, off)) =
        sret_dst(ctx, st, sret_args, dst, n, talign, sret_size, sret_align)
    {
        is_sret_dst = true;
        (sb, off)
    } else if let Some((p, off, size)) = noalias_dst(ctx, st, f, dst, n) {
        param_dst = Some(size);
        (p, off)
    } else {
        let Some((base, off)) = alloca_base(ctx, st, inc_of(ctx, f, pin), dst) else {
            if pliron_cfg::tracing_on() {
                // What `dst` is, after the GEPs above it (constant or not):
                // the census of 2026-11-17 for `PLIRON_MEMCPYOPT_NOALIASDST`.
                let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head();
                let mut r = dst;
                let mut via = "";
                for _ in 0..16 {
                    match r.defining_op() {
                        Some(d) if Operation::is_op::<GetElementPtrOp>(d, ctx) => {
                            via = if gep_offset(ctx, st, d).is_some() && via != " via var gep" { " via gep" } else { " via var gep" };
                            r = d.deref(ctx).get_operand(ctx, 0);
                        }
                        _ => break,
                    }
                }
                let kind: String = match r.defining_op() {
                    None if r.defining_block().is_some_and(|b| Some(b) == entry) => {
                        match st.noalias.get(r) {
                            Some(&(_, true)) => "entry-param noalias".to_string(),
                            Some(_) => "entry-param noalias readonly".to_string(),
                            None if sret_args.contains(&r) => "entry-param sret".to_string(),
                            None => "entry-param".to_string(),
                        }
                    }
                    None if st.region_noalias.contains(r) => "clone-arg noalias (scoped)".to_string(),
                    None => "block-arg".to_string(),
                    Some(d) if Operation::is_op::<AllocaOp>(d, ctx) => "alloca".to_string(),
                    Some(d) if Operation::is_op::<LoadOp>(d, ctx) => "load".to_string(),
                    Some(d) if st.calls.get(d).is_some() => "call".to_string(),
                    Some(d) => Operation::get_opid(d, ctx).to_string(),
                };
                tracing::debug!(target: "pliron::memcpyopt", "dst unbased: {kind}{via}");
            }
            why!("dst has no provable base");
        };
        if base == src
            || !st
                .allocas
                .get(base)
                .is_some_and(|x| off <= x.0 && n <= x.0 - off)
        {
            why!("dst field out of bounds or based on src");
        }
        (base, off)
    };
    // Writer-specific hazards: a copy writer's source must be provably
    // disjoint from `dst` (and not `tmp`-derived, or the rebase dangles
    // it), and a call writer's pointer arguments must be too — otherwise
    // the callee could observe its own `sret` writes through them once
    // they land in `dst` instead of `tmp`.
    for &(w, _, _) in &writers {
        if st.calls.get(w).is_some() {
            let nopd = w.deref(ctx).get_num_operands();
            let first_arg = nopd - st.calls.get(w).unwrap().exts.params.len().min(nopd);
            for (j, x) in w.deref(ctx).operands(ctx).enumerate() {
                if j < first_arg {
                    continue;
                }
                if crate::types::leaf_is_ptr(ctx, x.get_type(ctx)).contains(&true) {
                    if !(disjoint(ctx, st, inc_of(ctx, f, pin), sret_args, f, x, dst)
                        || (param_dst.is_some() && alloca_bases(ctx, st, inc_of(ctx, f, pin), x).is_some()))
                    {
                        why!("call writer's arg may alias dst");
                    }
                    // `concat = f(concat)`: the arg's alloca holds a byval
                    // copy of `dst` (`memcpy(arg_tmp, dst)`), so forwarding
                    // lands `sret` in `dst` one step too early — `try_byval`
                    // can then no longer home the arg into `dst` without
                    // aliasing `sret` and the byval arg. Keep the copy-back
                    // so the home fires.
                    if let Some(bs) = alloca_bases(ctx, st, inc_of(ctx, f, pin), x) {
                        for xa in bs {
                            let copied = xa.uses_iter(ctx).any(|u| {
                                let cu = u.user_op();
                                u.find_index(ctx) == 0
                                    && matches!(
                                        st.intrinsics.get(cu).map(|s| s.as_str()),
                                        Some("llvm.memcpy" | "llvm.memmove")
                                    )
                                    && {
                                        let s = cu.deref(ctx).get_operand(ctx, 1);
                                        s == dbase
                                            || alloca_base(
                                                ctx,
                                                st,
                                                inc_of(ctx, f, pin),
                                                s,
                                            )
                                            .is_some_and(|(b, _)| b == dbase)
                                            || alloca_bases(
                                                ctx,
                                                st,
                                                inc_of(ctx, f, pin),
                                                s,
                                            )
                                            .is_some_and(|b| b.contains(&dbase))
                                    }
                            });
                            if copied {
                                why!("call arg holds a byval copy of dst");
                            }
                        }
                    }
                }
            }
        } else if matches!(
            st.intrinsics.get(w).map(|s| s.as_str()),
            Some("llvm.memcpy" | "llvm.memmove")
        ) {
            let x = w.deref(ctx).operands(ctx).nth(1).unwrap();
            if alloca_bases(ctx, st, inc_of(ctx, f, pin), x)
                .is_some_and(|bs| bs.contains(&src))
                || !(disjoint(ctx, st, inc_of(ctx, f, pin), sret_args, f, x, dst)
                    || (param_dst.is_some() && alloca_bases(ctx, st, inc_of(ctx, f, pin), x).is_some()))
            {
                why!("copy writer's src may alias dst");
            }
        }
    }
    // `dbase`'s definition must reach every op a rebased pointer is
    // inserted before (allocas are entry-hoisted and the `sret` arg
    // dominates everything, so this only bites for odd IR).
    let dom_ok = dbase
        .defining_op()
        .is_none_or(|bd| roots.iter().all(|&(u, _)| op_dominates(ctx, st, dom, f, bd, u)));
    if !dom_ok {
        why!("dst base does not dominate all rebase sites");
    }
    let size = st.allocas.get(dbase).map(|x| x.0).or(param_dst).unwrap_or(u64::MAX);
    // `dst`'s use-cone, walked once for every range asked about below
    // (nothing changes the IR until the forward commits), and with
    // `PLIRON_MEMCPYOPT_WALKMEMO` once for every candidate into the same
    // `(dbase, size)` until a forward commits.
    let mut dwalk_own: Option<Option<BaseWalk>> = None;
    let dwalk: &mut Option<Option<BaseWalk>> =
        if memo.on { memo.dst.entry((dbase, size)).or_default() } else { &mut dwalk_own };
    // The caller sees a `noalias` parameter's pointee when the function
    // returns or unwinds, which a local slot it cannot reach is not: the
    // rewritten writers must not become visible before the copy would
    // have run. See `exits_between`.
    if param_dst.is_some() {
        for &(w, _, _) in &writers {
            if may_unwind(ctx, st, w) {
                why!("noalias dst: a writer may unwind after a partial write");
            }
        }
        if let Some(e) = exits_between(ctx, st, &writers, m) {
            why!("noalias dst: the caller may see it between a writer and the copy ({e})");
        }
    } else if is_sret_dst {
        // An sret slot is dead on unwind (the caller never reads it unless
        // the callee returns normally), so unwinds between a writer and `m`
        // are unobservable — only normal `return` paths that bypass `m` are
        // forbidden, for BOTH offset 0 and GEP sub-fields and BOTH full-range
        // and partial writers, lest an early write overwrite what another
        // return arm put in `sret` (e.g. `self.dtype.unwrap_or(default)`).
        if let Some(e) = returns_between(ctx, st, &writers, m) {
            why!("sret dst: normal return between a writer and the copy ({e})");
        }
    }
    let mut all_touch = None;
    // `dst` copied into a call's byval temp (`memcpy(arg_tmp, dst)`,
    // arg_tmp passed to a call) is a `try_byval` home: sinking a writer
    // into `dst` makes the call reach `dst` directly, which then blocks
    // the home — `sret` and the byval arg can't share `dst`. Keep the
    // copy so `try_byval` fires (it only runs under PLIRON_BYVALHOME).
    if pliron_cfg::env_is("PLIRON_BYVALHOME", "1") {
        let Some(t) = base_touches_in(ctx, st, dwalk, dbase, size, 0, size) else {
            why!("dst use-cone not fully walkable");
        };
        let home_src = t.keys().any(|&c| {
            matches!(
                st.intrinsics.get(c).map(|s| s.as_str()),
                Some("llvm.memcpy" | "llvm.memmove")
            ) && alloca_bases(
                ctx,
                st,
                inc_of(ctx, f, pin),
                c.deref(ctx).get_operand(ctx, 1),
            )
            .is_some_and(|bs| bs.contains(&dbase))
                && alloca_base(
                    ctx,
                    st,
                    inc_of(ctx, f, pin),
                    c.deref(ctx).get_operand(ctx, 0),
                )
                .is_some_and(|(xa, _)| reaches_call(ctx, xa))
        });
        if home_src {
            why!("dst is a byval-home source");
        }
        all_touch = Some(t);
    }
    // Full-range writers get a check that subsumes windows, reader
    // dominance and the stale-read rule alike — and also accepts
    // sibling-arm writers (`if c { f(sret tmp) } else { g(sret tmp) };
    // memcpy(dst, tmp)`): walking backwards from every consumer of the
    // copy's value (`m` and each `tmp` reader), the first `dst`-range
    // touch on every route must be a writer. Unlike block-dominance
    // windows the scan sees real routes only (a `dst` write on a dead
    // side branch is never visited) and it sees loop wraps (a `dst`
    // touch dominated by `m` still poisons a route that reaches `m`
    // again). A route that dies at a pred-less block (entry or dead
    // code) never ran a writer, so `tmp` is still alloca-undef there
    // and `dst`'s bytes are a legal refinement. Partial-coverage
    // writers fall back to the dominance path below.
    //
    // `PLIRON_MEMCPYOPT_SIBARMS=1` takes partial writers that do not all
    // dominate `m` through the same scan, with "first touch is a writer"
    // generalized to byte coverage (`if c { tmp.a = x } else { tmp.a = y };
    // tmp.b = z; memcpy(dst, tmp)`). The coverage condition: walking
    // backward from a consumer (`m` with the bytes `[0, n)`, a `tmp`
    // reader with its own range), a route carries the set of bytes no
    // writer seen on it so far covers; a writer removes its range, and
    // the route is cut once the set is empty. Up to that cut, no other op
    // may touch `dst`'s copy range (`poison`, as above). Why that is
    // enough: at the consumer, each byte holds the value of the last
    // writer of that byte on the route taken, which is the one the scan
    // met first for it; after the rebase that writer wrote the byte to
    // `dst` instead, and nothing between it and the consumer touched
    // `dst` (every op between them was scanned while the byte was still
    // uncovered, or it is a later writer of other bytes). A byte still
    // uncovered where the route ends at a pred-less block was written by
    // no writer on that route: `tmp`'s alloca-undef in the original, so
    // `dst`'s own bytes are a refinement. Routes that wrap around a loop
    // keep walking with their set, so a writer of the previous iteration
    // counts only for bytes nothing later on the route rewrote. Writers
    // before the cut on a route are earlier writes of bytes a later
    // writer covers: they land in `dst` earlier than before, which the
    // reader mirror check below (a `dst` read that a writer reaches) and,
    // for a parameter `dst`, `exits_between` keep unobservable. The scan
    // A writer the scan never meets wrote only bytes that later writers
    // rewrite (see the check after the scan). With full-range writers the
    // set has one piece and this is the scan as it was.
    let full = !writers.is_empty() && writers.iter().all(|&(_, lo, hi)| lo == 0 && hi == n);
    let sib = !full && !all_dom && !writers.is_empty() && sibarms_on();
    let cover = full || sib;
    if cover {
        // Profitability, not soundness: a `tmp` written only by scalar
        // ops could still promote — its copies and readers would
        // scalarize away — so sinking it into a `dst` whose address a
        // call takes trades promotion-eligible bytes for a pinned slot
        // and hardened `memcpy`s (byvalhome's `x = f(x)` shape). A
        // call-written `tmp` already escapes, so nothing is lost by
        // moving the write into `dst`.
        //
        // `PLIRON_MEMCPYOPT_BIGTMP=1`: a `tmp` larger than sroa's
        // `MAX_SIZE` never promotes, so it is not protected either:
        // `driftsort_main`'s 4 KiB `AlignedStorage` scratch, filled by an
        // inlined `memset` and copied whole into the slot that
        // `drift::sort` receives, kept both 4 KiB slots (frame 8 KiB
        // against LLVM's 4 KiB; stanza `bigtmp`).
        let bigtmp = pliron_cfg::env_is("PLIRON_MEMCPYOPT_BIGTMP", "1");
        // `PLIRON_MEMCPYOPT_SOLECOPY=1` (opt-in): a `tmp` whose only reader
        // is this copy is not protected (promotion would leave its scalars
        // to be stored into `dst` by the copy anyway). Exact counts: html
        // -0.16%, blind-sig -0.12%, but pulldown-cmark +0.15% (`parse_block`:
        // the changed frame moves which values spill). Requiring writers in
        // the copy's block or writing disjoint bytes kept pulldown's loss
        // and lost html's win.
        // lol_html's selector VM built each 144-byte `StackItem` in a temp,
        // copied it into a second temp and pushed that: three `memcpy`
        // calls per element where LLVM has none.
        let solecopy = readers.is_empty() && pliron_cfg::env_is("PLIRON_MEMCPYOPT_SOLECOPY", "1");
        let tmp_esc = solecopy
            || writers
            .iter()
            .any(|&(w, _, _)| st.calls.get(w).is_some() || st.invokes.contains(w))
            || (bigtmp && st.allocas.get(src).is_some_and(|x| x.0 > crate::sroa::MAX_SIZE));
        if !tmp_esc {
            let t = match all_touch {
                Some(t) => t,
                None => match base_touches_in(ctx, st, dwalk, dbase, size, 0, size) {
                    Some(t) => t,
                    None => {
                        why!("dst use-cone not fully walkable");
                    }
                },
            };
            if t
                .keys()
                .any(|&t| st.calls.get(t).is_some() || st.invokes.contains(t))
            {
                why!("tmp could promote; dst escapes to a call");
            }
        }
        let Some(touch) = base_touches_in(ctx, st, dwalk, dbase, size, doff, n) else {
            why!("dst use-cone not fully walkable");
        };
        let wset: FxHashSet<Ptr<Operation>> = writers.iter().map(|&(w, _, _)| w).collect();
        let mut poison: FxHashSet<Ptr<Operation>> = touch.keys().copied().collect();
        for &w in &wset {
            poison.remove(&w);
        }
        poison.remove(&m);
        // Byte coverage as a bit set over the pieces between writer range
        // ends (one piece for full-range writers).
        let mut bounds: Vec<u64> = vec![0, n];
        for &(_, lo, hi) in &writers {
            bounds.extend([lo, hi]);
        }
        bounds.sort_unstable();
        bounds.dedup();
        if bounds.len() > 65 {
            why!("too many writer pieces");
        }
        let pieces = |lo: u64, hi: u64, overlap: bool| -> u64 {
            let mut k = 0u64;
            for (i, w) in bounds.windows(2).enumerate() {
                let inside = if overlap { w[0] < hi && lo < w[1] } else { lo <= w[0] && w[1] <= hi };
                if inside {
                    k |= 1 << i;
                }
            }
            k
        };
        let mut wmask: FxHashMap<Ptr<Operation>, u64> = FxHashMap::default();
        for &(w, lo, hi) in &writers {
            *wmask.entry(w).or_default() |= pieces(lo, hi, false);
        }
        let mut stack: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>, u64)> = Vec::new();
        if let Some(mb) = m.deref(ctx).get_parent_block() {
            stack.push((mb, Some(m), pieces(0, n, true)));
        }
        for &(r, ro, rh) in &readers {
            if let Some(rb) = r.deref(ctx).get_parent_block() {
                stack.push((rb, Some(r), pieces(ro, rh, true)));
            }
        }
        // A node is `(block, stop-before, uncovered)`: the seed scans only
        // ops before its consumer; a block reached on a route sits whole
        // on that route and scans all its ops (so a post-`m` touch in
        // `m`'s own block still poisons a wrap).
        let mut seen: FxHashSet<(Ptr<BasicBlock>, Option<Ptr<Operation>>, u64)> =
            FxHashSet::default();
        // One lookup per op: a writer's piece mask, or `None` for a
        // poisoning `dst` touch (no writer is poison).
        let mut what: FxHashMap<Ptr<Operation>, Option<u64>> = FxHashMap::default();
        for &o in &poison {
            what.insert(o, None);
        }
        for (&w, &k) in &wmask {
            what.insert(w, Some(k));
        }
        let mut steps = 0usize;
        let mut ops: Vec<Ptr<Operation>> = Vec::new();
        while let Some((b, upto, left)) = stack.pop() {
            if !seen.insert((b, upto, left)) {
                continue;
            }
            ops.clear();
            b.deref(ctx).extend_vec(ctx, &mut ops);
            let end = upto
                .and_then(|u| ops.iter().position(|&o| o == u))
                .unwrap_or(ops.len());
            let mut left = left;
            for &o in ops[..end].iter().rev() {
                steps += 1;
                if steps > 8192 {
                    why!("route scan over budget");
                }
                match what.get(&o) {
                    Some(&Some(k)) => {
                        left &= !k;
                        if left == 0 {
                            break;
                        }
                    }
                    Some(None) => why!("dst touched on an uncovered route"),
                    None => {}
                }
            }
            if left == 0 {
                continue;
            }
            stack.extend(b.preds(ctx).into_iter().map(|p| (p, None, left)));
        }
        // A writer the scan never met has every byte rewritten by a later
        // writer on every route into a consumer. Its early `dst` bytes,
        // like those of an arm writer whose arm can also leave the
        // function, are seen only by a `dst` read it reaches (the mirror
        // check below) or, for memory the caller owns, at an exit: the
        // `noalias` parameter case checked `exits_between` above, and an
        // `sret` destination gets the same check here. Full-range writers
        // keep the rule they had.
        if sib && sret_args.contains(&dbase) {
            for &(w, _, _) in &writers {
                if may_unwind(ctx, st, w) {
                    why!("sret dst: a writer may unwind after a partial write");
                }
            }
            if let Some(e) = exits_between(ctx, st, &writers, m) {
                why!("sret dst: the caller may see it between a writer and the copy ({e})");
            }
        }
        // `dst` readers get the mirror check — see `dst_reader_scan`.
        if let Some(e) = dst_reader_scan(ctx, &touch, &writers, m, n) {
            why!("{e}");
        }
    } else if !all_dom {
        why!("writer does not dominate the copy");
    } else {
        // `dst` readers get the same mirror check the coverage path
        // runs — the dominance window and wrap scans below only constrain
        // routes through `m` or back to it, not routes that bypass the
        // copy: writers unconditional early in a loop iteration with the
        // copy conditional in the same iteration run on every REJECTED
        // iteration too, and rebased they overwrite the last-accepted
        // bytes a post-loop `dst` read must still see (parry2d's
        // `Bvh::find_best`: the leaf temp written by eight partial stores
        // unpacking the multi-value closure return, the copy into
        // `best_val` guarded by the cost compare — every rejected leaf
        // clobbered the accepted payload). The scan is over the whole
        // copy range, so it needs the range's own touch set — the
        // per-writer windows below only cover each writer's bytes.
        let Some(dtouch) = base_touches_in(ctx, st, dwalk, dbase, size, doff, n) else {
            why!("dst use-cone not fully walkable");
        };
        if let Some(e) = dst_reader_scan(ctx, &dtouch, &writers, m, n) {
            why!("{e}");
        }
        // Between a writer and `m`, nothing may touch the range that writer
        // commits to `dst` — it would observe the early write. Ops outside
        // the range keep reading `dst`'s old bytes, which is what they saw
        // before `m` ran anyway.
        for &(w, lo, hi) in &writers {
            let Some(t) = base_touches_in(ctx, st, dwalk, dbase, size, doff + lo, hi - lo) else {
                why!("dst use-cone not fully walkable");
            };
            let mut set: FxHashSet<Ptr<Operation>> = t.keys().copied().collect();
            set.remove(&m);
            set.remove(&w);
            let pw_ok = pathwin_ok_for(
                ctx,
                st,
                dom,
                loops,
                f,
                sret_args,
                dbase,
                writers_cover(&writers, n),
                &[w, m],
            );
            if any_between(ctx, st, dom, f, m, w, &set, pw_ok) {
                why!("dst touched in writer-to-copy window");
            }
            // The window above is the first visit only. A copy in a loop
            // its writer sits outside of runs again without the writer:
            // it re-commits `tmp`'s bytes over whatever the loop did to
            // `dst` since (`let mut x = empty();` at the top of a loop
            // body whose `empty()` value was built once before the loop
            // — regex-syntax's `alternate_literals` kept the previous
            // iteration's moved-out `Vec` and freed it twice). With `m`
            // gone nothing restores them, so on every route from `m`
            // back to `m` that does not pass the writer, nothing may
            // change the range: walk backward from `m`, cut at the
            // writer, refuse at a `Write`/`Other` touch. Reads are fine
            // — they see the bytes `m` would have written.
            let mut stack: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> = Vec::new();
            if let Some(mb) = m.deref(ctx).get_parent_block() {
                stack.push((mb, Some(m)));
            }
            let mut seen: FxHashSet<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> =
                FxHashSet::default();
            let mut steps = 0usize;
            while let Some((b, upto)) = stack.pop() {
                if !seen.insert((b, upto)) {
                    continue;
                }
                let ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
                let end = upto
                    .and_then(|u| ops.iter().position(|&o| o == u))
                    .unwrap_or(ops.len());
                let mut cut = false;
                for &o in ops[..end].iter().rev() {
                    steps += 1;
                    if steps > 8192 {
                        why!("wrap scan over budget");
                    }
                    if o == w {
                        cut = true;
                        break;
                    }
                    if o != m && t.get(&o).is_some_and(|a| a.kind != TouchKind::Read) {
                        why!("dst changed on a route that reaches the copy again");
                    }
                }
                if cut {
                    continue;
                }
                stack.extend(b.preds(ctx).into_iter().map(|p| (p, None)));
            }
        }
    }
    // A reader after `m` reads `tmp`'s final bytes — `dst`'s after the
    // rebase — so the copy must dominate it (a path skipping `m` could
    // miss writers entirely) and nothing may touch its range in `dst`
    // in between (a write would substitute bytes `tmp` never held).
    // Under the writer-cut rule the route scan has already proven the
    // same property for every reader, so these checks are only needed
    // when it did not run.
    // Correctness guard: unconditional. The old
    // `PLIRON_MEMCPYOPT_RDWRAP=0` bypass is gone deliberately;
    // `PLIRON_UNSAFE_MEMCPYOPT_RDWRAP=1` selects the rule until
    // 2026-11-16 (no wrap scan of post-copy readers) for bisection only.
    let rdwrap = !pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_MEMCPYOPT_RDWRAP");
    for &(r, ro, rh) in &readers {
        if cover {
            continue;
        }
        if op_dominates(ctx, st, dom, f, r, m) {
            // A reader before `m` sees `dst`'s new bytes early. That is
            // the correct value only where a writer covering the byte
            // dominates `r`: a byte covered by some writer but not by
            // one dominating `r` may hold defined leftovers from an
            // earlier dynamic visit (a loop wrap — `r` dominates `m`,
            // so `m` can reach `r` through a back edge whose `dst`
            // touches sit in no writer window), and the rebase would
            // swap them for `dst`'s own bytes. Bytes no writer covers
            // are always alloca-undef — refining them to `dst`'s bytes
            // is legal.
            let mut left = vec![(ro, rh)];
            for &(w, lo, hi) in &writers {
                if !op_dominates(ctx, st, dom, f, w, r) {
                    continue;
                }
                left = left
                    .iter()
                    .flat_map(|&(a, b)| {
                        [
                            (a < lo.min(b)).then_some((a, lo.min(b))),
                            (hi.max(a) < b).then_some((hi.max(a), b)),
                        ]
                    })
                    .flatten()
                    .collect();
            }
            let stale = left
                .iter()
                .any(|&(a, b)| writers.iter().any(|&(_, lo, hi)| a < hi && lo < b));
            if stale {
                why!("pre-copy read of possibly-stale bytes");
            }
            continue;
        }
        if !op_dominates(ctx, st, dom, f, m, r) {
            why!("post-copy read not dominated by the copy");
        }
        let Some(t) = base_touches_in(ctx, st, dwalk, dbase, size, doff + ro, rh - ro) else {
            why!("dst use-cone not fully walkable");
        };
        let mut set: FxHashSet<Ptr<Operation>> = t.keys().copied().collect();
        set.remove(&m);
        set.remove(&r);
        for &(w, _, _) in &writers {
            set.remove(&w);
        }
        let pw_ops: Vec<Ptr<Operation>> =
            std::iter::once(m).chain(writers.iter().map(|&(w, _, _)| w)).collect();
        let pw_ok = pathwin_ok_for(
            ctx,
            st,
            dom,
            loops,
            f,
            sret_args,
            dbase,
            writers_cover(&writers, n),
            &pw_ops,
        );
        if any_between(ctx, st, dom, f, r, m, &set, pw_ok) {
            why!("dst touched between copy and post-copy read");
        }
        // The window above is the first visit only: it calls everything
        // the reader's block dominates "after the reader". A reader in a
        // loop the copy sits outside of runs again, and what the loop did
        // to `dst` after the reader is then ahead of it (`let mut body =
        // String::new();` before a loop whose body builds another empty
        // `String` from the same constant temporary and then appends to
        // `body`: rebased, the second string started as a copy of `body`
        // — two owners of one heap block, dsa's `emit_shrink`). `tmp`
        // itself never changes there (no writer lies on a route from the
        // copy to a reader it dominates), so on every route from `r` back
        // to `m` nothing may change the reader's range of `dst`: walk
        // backward from `r`, cut at `m`, refuse at a `Write`/`Other`
        // touch. Reads are fine. `r`'s own block is scanned whole when a
        // route comes back to it.
        if rdwrap {
            let mut stack: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> = Vec::new();
            if let Some(rb) = r.deref(ctx).get_parent_block() {
                stack.push((rb, Some(r)));
            }
            let mut seen: FxHashSet<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> =
                FxHashSet::default();
            let mut steps = 0usize;
            while let Some((b, upto)) = stack.pop() {
                if !seen.insert((b, upto)) {
                    continue;
                }
                let ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
                let end = upto
                    .and_then(|u| ops.iter().position(|&o| o == u))
                    .unwrap_or(ops.len());
                let mut cut = false;
                for &o in ops[..end].iter().rev() {
                    steps += 1;
                    if steps > 8192 {
                        why!("reader wrap scan over budget");
                    }
                    if o == m {
                        cut = true;
                        break;
                    }
                    if t.get(&o).is_some_and(|a| a.kind != TouchKind::Read) {
                        why!("dst changed on a route from the copy to a post-copy read");
                    }
                }
                if cut {
                    continue;
                }
                stack.extend(b.preds(ctx).into_iter().map(|p| (p, None)));
            }
        }
    }
    // `dst`'s own lifetime markers. The rebase moves `tmp`'s writes into
    // `dst` at the writers' positions, and `tmp`'s later reads onto `dst`:
    // a `dst` marker between a writer and a consumer of the copy's value
    // (`m` or a `tmp` reader) then calls bytes dead that are in fact
    // carried across it — `lifetime.start(dst)` right before the copy is
    // rustc's usual shape for a moved temporary. slotmerge trusts such a
    // marker as a kill and hands the bytes to another slot (mimas
    // `install_assoc`: a `Vec` header built early, moved into a struct
    // whose storage starts late; the header was overwritten by a 36-byte
    // temporary and the interpreter recursed forever). Walk back from
    // every consumer, cutting at writers; a marker on the way (or a scan
    // over budget) drops all of `dst`'s markers, which leaves the slot
    // live wherever its bytes are used.
    // Correctness guard: unconditional. The old
    // `PLIRON_MEMCPYOPT_DSTMARK=0` bypass is gone deliberately;
    // `PLIRON_UNSAFE_MEMCPYOPT_DSTMARK=1` skips the check and miscompiles
    // (like `PLIRON_UNSAFE_MEMCPYOPT_RDWRAP=1`) for bisecting and to
    // show the IR-pass differential check (`harness/xcorpus.py`) finding it.
    if st.allocas.get(dbase).is_some() && !pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_MEMCPYOPT_DSTMARK") {
        let dmarks: FxHashSet<Ptr<Operation>> = dbase
            .uses_iter(ctx)
            .map(|u| u.user_op())
            .filter(|&o| {
                matches!(
                    st.intrinsics.get(o).map(|s| s.as_str()),
                    Some("llvm.lifetime.start" | "llvm.lifetime.end")
                )
            })
            .collect();
        if !dmarks.is_empty() {
            let wset: FxHashSet<Ptr<Operation>> = writers.iter().map(|&(w, _, _)| w).collect();
            // Whole-slot lifetime markers on `tmp` (`llvm.lifetime.start` /
            // `llvm.lifetime.end` covering `[0, n)`). In the original IR,
            // crossing one of these renders every byte of `tmp` poison/undef,
            // so no write to `tmp` before it can supply a defined byte to any
            // consumer after it. Note: we NEVER stop at `m` or `dst` markers
            // (a loop-carried write to `tmp` without `lifetime.start(tmp)`
            // stays live in `tmp` across `m` and `lifetime.end(dst)`).
            let tmarks: FxHashSet<Ptr<Operation>> = marks
                .iter()
                .copied()
                .filter(|&o| {
                    let od = o.deref(ctx);
                    od.get_num_operands() < 2
                        || const_int(ctx, st, od.get_operand(ctx, 0))
                            .is_some_and(|sz| sz < 0 || (sz as u64) >= n)
                })
                .collect();
            // Partition `[0, n)` into atomic byte pieces at all writer range
            // endpoints (same bitset model as the dst-interference scan).
            // Fall back to a single 1-bit piece (cutting only at full-range
            // must-writers) if `bounds.len() > 65`.
            let mut bounds: Vec<u64> = vec![0, n];
            for &(_, lo, hi) in &writers {
                bounds.extend([lo, hi]);
            }
            bounds.sort_unstable();
            bounds.dedup();
            let exact_pieces = bounds.len() <= 65;
            let pieces = |lo: u64, hi: u64, overlap: bool| -> u64 {
                if !exact_pieces {
                    return if overlap || (lo == 0 && hi >= n) { 1 } else { 0 };
                }
                let mut k = 0u64;
                for (i, w) in bounds.windows(2).enumerate() {
                    let inside = if overlap {
                        w[0] < hi && lo < w[1]
                    } else {
                        lo <= w[0] && w[1] <= hi
                    };
                    if inside {
                        k |= 1u64 << i;
                    }
                }
                k
            };
            // `must_wmask`: pieces unconditionally overwritten by a direct
            // (non-phi-merged) write to `src`, safe to clear from `left` in
            // `'scan`. `may_wmask`: pieces any writer in `writers` may write,
            // checked against uncovered pieces `need` in `'wcheck`.
            let mut must_wmask: FxHashMap<Ptr<Operation>, u64> = FxHashMap::default();
            let mut may_wmask: FxHashMap<Ptr<Operation>, u64> = FxHashMap::default();
            for &(w, lo, hi) in &writers {
                let ov = pieces(lo, hi, true);
                if ov != 0 {
                    *may_wmask.entry(w).or_default() |= ov;
                }
                if direct_tmp_write(ctx, st, src, w) {
                    let cov = pieces(lo, hi, false);
                    if cov != 0 {
                        *must_wmask.entry(w).or_default() |= cov;
                    }
                }
            }
            let mut stack: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>, u64)> = Vec::new();
            if let Some(mb) = m.deref(ctx).get_parent_block() {
                let k = pieces(0, n, true);
                if k != 0 {
                    stack.push((mb, Some(m), k));
                }
            }
            for &(r, ro, rh) in &readers {
                if let Some(rb) = r.deref(ctx).get_parent_block() {
                    let k = pieces(ro, rh, true);
                    if k != 0 {
                        stack.push((rb, Some(r), k));
                    }
                }
            }
            // Linear per-bit dedup: each `(block, upto)` processes every
            // piece bit at most once.
            let mut seen_bits: FxHashMap<(Ptr<BasicBlock>, Option<Ptr<Operation>>), u64> =
                FxHashMap::default();
            let mut steps = 0usize;
            // Markers met on the way back from a consumer with uncovered
            // byte pieces (`hit_need[h] != 0`); `over`: scan ran out of budget.
            let mut hits: Vec<Ptr<Operation>> = Vec::new();
            let mut hit_need: FxHashMap<Ptr<Operation>, u64> = FxHashMap::default();
            let mut over = false;
            let mut ops: Vec<Ptr<Operation>> = Vec::new();
            'scan: while let Some((b, upto, req)) = stack.pop() {
                let ent = seen_bits.entry((b, upto)).or_insert(0);
                let mut left = req & !*ent;
                if left == 0 {
                    continue;
                }
                *ent |= left;
                ops.clear();
                b.deref(ctx).extend_vec(ctx, &mut ops);
                let end = upto
                    .and_then(|u| ops.iter().position(|&o| o == u))
                    .unwrap_or(ops.len());
                let mut cut = false;
                for &o in ops[..end].iter().rev() {
                    steps += 1;
                    if steps > 8192 {
                        over = true;
                        break 'scan;
                    }
                    if dmarks.contains(&o) {
                        hit_need
                            .entry(o)
                            .and_modify(|m| *m |= left)
                            .or_insert_with(|| {
                                hits.push(o);
                                left
                            });
                        cut = true;
                        break;
                    }
                    if tmarks.contains(&o) {
                        cut = true;
                        break;
                    }
                    if let Some(&k) = must_wmask.get(&o) {
                        left &= !k;
                        if left == 0 {
                            cut = true;
                            break;
                        }
                    }
                }
                if !cut {
                    stack.extend(b.preds(ctx).into_iter().map(|p| (p, None, left)));
                }
            }
            // Filter out markers that no writer overlapping the marker's
            // uncovered pieces `need` can actually reach along a `tmp`-live
            // path (stopping only at `tmarks`, never at `m` or `dmarks`).
            if !over && !hits.is_empty() {
                let mut wstack: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> = Vec::new();
                let mut wseen: FxHashSet<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> =
                    FxHashSet::default();
                let mut true_hits: Vec<Ptr<Operation>> = Vec::new();
                'wcheck: for h in hits {
                    let need = hit_need.get(&h).copied().unwrap_or(0);
                    if need == 0 {
                        continue;
                    }
                    wstack.clear();
                    wseen.clear();
                    if let Some(hb) = h.deref(ctx).get_parent_block() {
                        wstack.push((hb, Some(h)));
                    }
                    let mut reached = false;
                    while let Some((b, upto)) = wstack.pop() {
                        if !wseen.insert((b, upto)) {
                            continue;
                        }
                        ops.clear();
                        b.deref(ctx).extend_vec(ctx, &mut ops);
                        let end = upto
                            .and_then(|u| ops.iter().position(|&o| o == u))
                            .unwrap_or(ops.len());
                        let mut wcut = false;
                        for &o in ops[..end].iter().rev() {
                            steps += 1;
                            if steps > 8192 {
                                over = true;
                                break 'wcheck;
                            }
                            if may_wmask.get(&o).is_some_and(|&k| (k & need) != 0) {
                                reached = true;
                                break;
                            }
                            if tmarks.contains(&o) {
                                wcut = true;
                                break;
                            }
                        }
                        if reached {
                            break;
                        }
                        if !wcut {
                            wstack.extend(b.preds(ctx).into_iter().map(|p| (p, None)));
                        }
                    }
                    if reached {
                        true_hits.push(h);
                    }
                }
                hits = true_hits;
            }
            if over || !hits.is_empty() {
                // `PLIRON_MEMCPYOPT_MOVEMARK=1` (opt-in): the usual shape
                // is one block, `writers..; lifetime.start(dst); copy`.
                // The marker says `dst`'s bytes are dead where it stands;
                // with nothing touching `dst` between the first writer
                // and the marker they are as dead ahead of that writer,
                // so the marker moves there and the slot keeps its
                // bounds. Anything else drops the markers as before.
                let moved = !over
                    && hits.len() == 1
                    && movemark()
                    && move_start_marker(ctx, st, dbase, size, hits[0], &wset, &dmarks);
                if moved {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::memcpyopt", "fwd: moved the dst start marker of {dbase:?} ahead of the writers");
                    }
                } else {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::memcpyopt", "fwd: dropping {} dst markers of {dbase:?}", dmarks.len());
                    }
                    for o in dmarks {
                        st.intrinsics.remove(o);
                        Operation::erase(o, ctx);
                    }
                }
            }
        }
    }
    for &(u, i) in &roots {
        let p = crate::sroa::ptr_plus(ctx, st, dbase, doff, u);
        Operation::replace_operand(u, ctx, i, p);
    }
    st.intrinsics.remove(m);
    Operation::erase(m, ctx);
    for o in marks {
        st.intrinsics.remove(o);
        Operation::erase(o, ctx);
    }
    if pliron_cfg::tracing_on() {
        tracing::debug!(target: "pliron::memcpyopt", "fwd: FORWARDED {m:?} dst {dbase:?}@{doff} src {src:?}");
    }
    st.allocas.remove(src);
    st.promoted.remove(src);
    Operation::erase(a, ctx);
    true
}

/// Whether `p`'s pointer cone reaches a call operand, through constant
/// GEPs and branch successor arguments (bounded; overflow answers yes —
/// the callers use this only to refuse a transform).
fn reaches_call(ctx: &Context, p: Value) -> bool {
    let mut work = vec![p];
    let mut seen: FxHashSet<Value> = FxHashSet::default();
    let mut steps = 0usize;
    while let Some(v) = work.pop() {
        if !seen.insert(v) {
            continue;
        }
        for u in v.uses_iter(ctx) {
            steps += 1;
            if steps > 256 {
                return true;
            }
            let op = u.user_op();
            if Operation::is_op::<CallOp>(op, ctx) {
                return true;
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) && u.find_index(ctx) == 0 {
                work.push(op.deref(ctx).get_result(ctx, 0));
            } else if let Some(param) = succ_param(ctx, op, u.find_index(ctx)) {
                work.push(param);
            }
        }
    }
    false
}

/// Every block parameter's incoming edges in `f`, as `(terminator,
/// successor index, operand position)` triples — one pass over the
/// terminators, built on first need. The edge VALUES must not be cached:
/// `replace_all_uses_with` rewrites operand lists and `try_forward`
/// erases ops, so the operand is fetched lazily from the (never-erased)
/// terminator at resolution time.
type IncMap = FxHashMap<Value, Vec<(Ptr<Operation>, usize, usize)>>;

fn incoming_map(ctx: &Context, f: Ptr<Operation>) -> IncMap {
    let mut m: IncMap = FxHashMap::default();
    for b in f.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx) {
        let Some(t) = b.deref(ctx).get_terminator(ctx) else {
            continue;
        };
        let o = Operation::get_op_dyn(t, ctx);
        let Some(br) = op_cast::<dyn BranchOpInterface>(&*o) else {
            continue;
        };
        for (si, s) in t.deref(ctx).successors(ctx).enumerate() {
            for k in 0..br.successor_operands(ctx, si).len() {
                m.entry(s.deref(ctx).get_argument(ctx, k))
                    .or_default()
                    .push((t, si, k));
            }
        }
    }
    m
}

/// The value terminator `t` forwards into successor `si`'s `k`-th
/// argument, or None if the edge's operand list no longer matches the
/// successor's arity (refuse rather than guess).
fn inc_value(ctx: &Context, t: Ptr<Operation>, si: usize, k: usize) -> Option<Value> {
    let o = Operation::get_op_dyn(t, ctx);
    let br = op_cast::<dyn BranchOpInterface>(&*o)?;
    let v = br.successor_operands(ctx, si);
    let na = t.deref(ctx).get_successor(ctx, si).deref(ctx).get_num_arguments();
    if v.len() != na {
        return None;
    }
    v.get(k).copied()
}

/// `PLIRON_MEMCPYOPT_NOALIASDST=1`: `dst` as a constant offset into the
/// pointee of one of `f`'s own `noalias` parameters, writable and
/// dereferenceable over `[off, off + n)`: `(param, off, dereferenceable
/// bytes)`.
///
/// Why that is as good as a local slot: the forward's safety argument
/// enumerates every op that may touch the destination object
/// (`base_touches` over the uses of `dbase`). For an alloca that is every
/// use of it; rustc's `noalias` on a `&mut T` parameter promises the same
/// for the duration of the call: no access to the pointee while the
/// function runs goes through a pointer not derived from the parameter,
/// so its uses here are all of them (a callee handed a derived pointer is
/// such a use). What a local slot does not have is an observer outside
/// the function: the caller reads the pointee after a return or an
/// unwind. `try_forward` therefore also refuses when a redirected writer
/// may unwind, or a return or an unwinding op lies on a path from a
/// writer that does not pass the copy (`exits_between`).
///
/// Only the function's own entry parameters count: the `noalias` of an
/// inlined callee's parameter (`State::region_noalias`, a clone-entry
/// block argument) holds for the inlined body only, and its copies and
/// writers may well sit outside it.
/// Match `dst` as `sret` (at offset 0) or a constant-offset, aligned field
/// inside an `sret` entry parameter (`gep(sret, off)` — Rust enum payloads
/// returned by value). Offset-0 matches unconditionally (preserving legacy
/// behavior); non-zero offsets require known bounds and alignment.
#[allow(clippy::too_many_arguments)]
fn sret_dst(
    ctx: &Context,
    st: &State,
    sret_args: &[Value],
    dst: Value,
    n: u64,
    talign: u64,
    sret_size: u64,
    sret_align: u64,
) -> Option<(Value, u64)> {
    if sret_args.contains(&dst) {
        return Some((dst, 0));
    }
    if sret_args.is_empty() {
        return None;
    }
    let mut v = dst;
    let mut off: i64 = 0;
    for _ in 0..16 {
        match v.defining_op() {
            Some(d) if Operation::is_op::<GetElementPtrOp>(d, ctx) => {
                off = off.checked_add(gep_offset(ctx, st, d)?)?;
                v = d.deref(ctx).get_operand(ctx, 0);
            }
            Some(_) => return None,
            None => break,
        }
    }
    if !sret_args.contains(&v) {
        return None;
    }
    let off = u64::try_from(off).ok()?;
    if off == 0 {
        return Some((v, 0));
    }
    (sret_size > 0
        && off.checked_add(n)? <= sret_size
        && talign > 0
        && sret_align >= talign
        && off % talign == 0)
        .then_some((v, off))
}

/// Like `exits_between`, but checks only normal `ReturnOp`s (including any
/// reachable through `invoke` landing pads): an `sret` buffer is dead on
/// unwind out of the function, so only normal returns bypassing `m` can
/// observe an early write into `sret + doff`.
fn returns_between(
    ctx: &Context,
    st: &State,
    writers: &[(Ptr<Operation>, u64, u64)],
    m: Ptr<Operation>,
) -> Option<&'static str> {
    let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut steps = 0usize;
    let mut stack: Vec<Option<Ptr<Operation>>> = writers.iter().map(|&(w, _, _)| w.get_next(ctx)).collect();
    for &(w, _, _) in writers {
        if let Some(&(lp, _)) = st.invokes.get(w)
            && seen.insert(lp)
        {
            stack.push(lp.deref(ctx).iter(ctx).next());
        }
    }
    while let Some(start) = stack.pop() {
        let mut cur = start;
        let mut last = None;
        while let Some(o) = cur {
            steps += 1;
            if steps > 8192 {
                return Some("budget");
            }
            if o == m {
                last = None;
                break;
            }
            if Operation::is_op::<pliron_llvm::ops::ReturnOp>(o, ctx) {
                return Some("return");
            }
            if let Some(&(lp, _)) = st.invokes.get(o)
                && seen.insert(lp)
            {
                stack.push(lp.deref(ctx).iter(ctx).next());
            }
            last = Some(o);
            cur = o.get_next(ctx);
        }
        let Some(t) = last else { continue };
        for s in t.deref(ctx).successors(ctx) {
            if seen.insert(s) {
                stack.push(s.deref(ctx).iter(ctx).next());
            }
        }
    }
    None
}

fn noalias_dst(
    ctx: &Context,
    st: &State,
    f: Ptr<Operation>,
    dst: Value,
    n: u64,
) -> Option<(Value, u64, u64)> {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_MEMCPYOPT_NOALIASDST", "1"));
    if !TEST_NOALIASDST.with(|c| c.get()).unwrap_or(*ON) {
        return None;
    }
    let mut v = dst;
    let mut off: i64 = 0;
    for _ in 0..16 {
        match v.defining_op() {
            Some(d) if Operation::is_op::<GetElementPtrOp>(d, ctx) => {
                off = off.checked_add(gep_offset(ctx, st, d)?)?;
                v = d.deref(ctx).get_operand(ctx, 0);
            }
            Some(_) => return None,
            None => break,
        }
    }
    let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head()?;
    if v.defining_block() != Some(entry) || st.region_noalias.contains(v) {
        return None;
    }
    let &(deref, writable) = st.noalias.get(v)?;
    let off = u64::try_from(off).ok()?;
    (writable && deref > 0 && off.checked_add(n)? <= deref).then_some((v, off, deref))
}

thread_local! {
    /// `Some(on)` overrides `PLIRON_MEMCPYOPT_NOALIASDST` (tests).
    static TEST_NOALIASDST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Unit tests set `PLIRON_MEMCPYOPT_SIBARMS` (default on) per case:
    /// `Some(on)` overrides the environment, `None` reads it.
    static TEST_SIBARMS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `PLIRON_MEMCPYOPT_SIBARMS` (default on since 2026-11-17, `=0` off):
/// partial writers that do not all dominate the copy go through the
/// coverage scan of `try_forward`.
fn sibarms_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| pliron_cfg::env_is("PLIRON_MEMCPYOPT_SIBARMS", "1"));
    TEST_SIBARMS.with(|c| c.get()).unwrap_or(*ON)
}

/// May `op` unwind out of the function (or into a landing pad, whose
/// path the caller then sees through `resume`)? Invokes and calls not
/// proven `nounwind` may; intrinsics only when they throw. Under
/// `panic=abort` (`State::panic_abort`) no call does: rustc already marks
/// the declared callees `nounwind`, and the rest (indirect calls) cannot
/// unwind past a Rust frame either.
fn may_unwind(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    if st.invokes.contains(op) {
        return true;
    }
    if st.panic_abort {
        return false;
    }
    if let Some(name) = st.intrinsics.get(op) {
        return name.contains("throw") || name.contains("rethrow") || name.starts_with("pliron.eh.rethrow");
    }
    if Operation::is_op::<CallOp>(op, ctx) {
        return !crate::inline::direct_callee(ctx, st, op)
            .and_then(|c| st.funcs.get(c))
            .is_some_and(|fi| fi.nounwind);
    }
    false
}

/// Is there a path from one of `writers` to a point where the caller
/// observes memory (a return, an op that may unwind) that does not pass
/// through the copy `m`? Walked forward from each writer, stopping at
/// `m`; a path that ends in `unreachable` observes nothing. Over budget
/// counts as "yes". Returns what was found: `"return"`, `"unwind"` or
/// `"budget"`.
fn exits_between(
    ctx: &Context,
    st: &State,
    writers: &[(Ptr<Operation>, u64, u64)],
    m: Ptr<Operation>,
) -> Option<&'static str> {
    let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut steps = 0usize;
    let mut stack: Vec<Option<Ptr<Operation>>> = writers.iter().map(|&(w, _, _)| w.get_next(ctx)).collect();
    while let Some(start) = stack.pop() {
        let mut cur = start;
        let mut last = None;
        while let Some(o) = cur {
            steps += 1;
            if steps > 8192 {
                return Some("budget");
            }
            if o == m {
                last = None;
                break;
            }
            if Operation::is_op::<pliron_llvm::ops::ReturnOp>(o, ctx) {
                return Some("return");
            }
            if may_unwind(ctx, st, o) {
                return Some("unwind");
            }
            last = Some(o);
            cur = o.get_next(ctx);
        }
        let Some(t) = last else { continue };
        for s in t.deref(ctx).successors(ctx) {
            if seen.insert(s) {
                stack.push(s.deref(ctx).iter(ctx).next());
            }
        }
    }
    None
}

/// The alloca `v` points into and the constant byte offset, through a chain
/// of constant GEPs — and, when `inc` is given, through block parameters
/// every incoming edge resolves to the same alloca and offset.
fn alloca_base(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    v: Value,
) -> Option<(Value, u64)> {
    let mut memo = FxHashMap::default();
    let mut on = FxHashSet::default();
    alloca_base_d(ctx, st, inc, v, &mut memo, &mut on)
}

fn alloca_base_d(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    mut v: Value,
    memo: &mut FxHashMap<Value, Option<(Value, u64)>>,
    on: &mut FxHashSet<Value>,
) -> Option<(Value, u64)> {
    let mut off: i64 = 0;
    for _ in 0..16 {
        if let Some(d) = v.defining_op() {
            if Operation::is_op::<AllocaOp>(d, ctx) {
                return (st.allocas.contains(v) && off >= 0).then_some((v, off as u64));
            }
            if !Operation::is_op::<GetElementPtrOp>(d, ctx) {
                return None;
            }
            off = off.checked_add(gep_offset(ctx, st, d)?)?;
            v = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        // Block argument: it is `base + off` only when every incoming edge
        // forwards a pointer resolving to the same base and offset. A
        // loop-carried param's backedge value recurses into the param
        // itself — `on` spots the cycle and refuses.
        if let Some(&r) = memo.get(&v) {
            return r;
        }
        let mut res: Option<(Value, u64)> = None;
        if on.insert(v) {
            if let Some(edges) = inc.and_then(|m| m.get(&v)).filter(|v| !v.is_empty()) {
                let mut ok = true;
                for &(t, si, k) in edges {
                    let bo = inc_value(ctx, t, si, k)
                        .and_then(|iv| alloca_base_d(ctx, st, inc, iv, memo, on));
                    match (res, bo) {
                        (None, Some(b)) => res = Some(b),
                        (Some(a), Some(b)) if a == b => {}
                        _ => {
                            res = None;
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    res = None;
                }
            }
            on.remove(&v);
        }
        memo.insert(v, res);
        let (b, po) = res?;
        off = off.checked_add(i64::try_from(po).ok()?)?;
        return (off >= 0).then(|| (b, off as u64));
    }
    None
}

/// Every alloca `v` may point into, through constant GEPs and block
/// parameters — the union of `alloca_base`'s per-edge resolutions rather
/// than their agreement, so a param merging different slots still
/// resolves. `None` when any edge is opaque, a cycle bites, or more than
/// 16 bases meet (bounded: ambiguity grows monotonically).
fn alloca_bases(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    v: Value,
) -> Option<FxHashSet<Value>> {
    let mut memo: FxHashMap<Value, Option<FxHashSet<Value>>> = FxHashMap::default();
    let mut on = FxHashSet::default();
    alloca_bases_d(ctx, st, inc, v, &mut memo, &mut on)
        .filter(|s| !s.is_empty() && s.len() <= 16)
}

fn alloca_bases_d(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    mut v: Value,
    memo: &mut FxHashMap<Value, Option<FxHashSet<Value>>>,
    on: &mut FxHashSet<Value>,
) -> Option<FxHashSet<Value>> {
    for _ in 0..16 {
        if let Some(d) = v.defining_op() {
            if Operation::is_op::<AllocaOp>(d, ctx) {
                return st.allocas.contains(v).then(|| [v].into_iter().collect());
            }
            if !Operation::is_op::<GetElementPtrOp>(d, ctx) {
                return None;
            }
            v = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        if let Some(r) = memo.get(&v) {
            return r.clone();
        }
        if !on.insert(v) {
            memo.insert(v, None);
            return None;
        }
        let mut acc: Option<FxHashSet<Value>> = Some(FxHashSet::default());
        if let Some(edges) = inc.and_then(|m| m.get(&v)).filter(|e| !e.is_empty()) {
            for &(t, si, k) in edges {
                let Some(iv) = inc_value(ctx, t, si, k)
                    .and_then(|iv| alloca_bases_d(ctx, st, inc, iv, memo, on))
                else {
                    acc = None;
                    break;
                };
                let a = acc.as_mut().unwrap();
                a.extend(iv);
                if a.len() > 16 {
                    acc = None;
                    break;
                }
            }
        } else {
            acc = None;
        }
        on.remove(&v);
        memo.insert(v, acc.clone());
        return acc;
    }
    None
}

/// Operand `i` of call `op` is bounded not to retain the pointer it is
/// passed. This is the same capture fact SROA and byval-home use: rustc's
/// per-operand deduced `captures(none)`, the IPO summary for a direct
/// callee, or drop glue (which consumes its object). Unresolved indirect
/// calls and invokes stay escapes.
fn call_operand_noncapturing(ctx: &Context, st: &State, op: Ptr<Operation>, i: usize) -> bool {
    if st.invokes.contains(op) {
        return false;
    }
    let Some(c) = Operation::get_op::<CallOp>(op, ctx) else {
        return false;
    };
    let direct = c.get_attr_llvm_call_callee(ctx).is_some();
    if !direct && i == 0 {
        return false;
    }
    let ai = i - usize::from(!direct);
    let Some(info) = st.calls.get(op) else {
        return false;
    };
    if info
        .callee
        .as_deref()
        .is_some_and(|s| s.contains("4core3ptr9drop_glue") || s.contains("13drop_in_place"))
    {
        return true;
    }
    if info.nocap.as_ref().is_some_and(|n| n.get(ai) == Some(&true)) {
        return true;
    }
    c.get_attr_llvm_call_callee(ctx)
        .and_then(|id| st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())))
        .and_then(|sym| st.nocapture.get(sym))
        .is_some_and(|s| s.contains(&(ai as u32)))
}

/// The SSA cone of pointers derived from alloca `base` when its address
/// never escapes to memory or to an unbounded observer. GEPs and block
/// parameters carry the pointer inside the cone; loads, stores and mem*
/// intrinsics through it do not publish it; comparisons encode nothing
/// (the same premise as nocapture's analysis); non-capturing call
/// operands are bounded uses. Anything else — storing the pointer as a
/// value, `ptrtoint`, an opaque intrinsic, a capturing call — means the
/// alloca may be reachable through memory the use cone cannot see.
///
/// Returns the derived SSA values on success. Callers must still reject
/// a pointer in this cone: a non-escaping alloca is disjoint from memory
/// produced elsewhere, not from a dynamic GEP of itself.
fn nonescaping_alloca_cone(ctx: &Context, st: &State, base: Value) -> Option<FxHashSet<Value>> {
    let mut cone = FxHashSet::default();
    let mut work = vec![base];
    let mut budget = 512usize;
    while let Some(p) = work.pop() {
        if !cone.insert(p) {
            continue;
        }
        for u in p.uses_iter(ctx) {
            budget = budget.checked_sub(1)?;
            let op = u.user_op();
            let i = u.find_index(ctx);
            if let Some(param) = succ_param(ctx, op, i) {
                work.push(param);
                continue;
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) && i == 0 {
                work.push(op.deref(ctx).get_result(ctx, 0));
                continue;
            }
            if matches!(
                st.intrinsics.get(op).map(|s| s.as_str()),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) {
                continue;
            }
            if Operation::is_op::<LoadOp>(op, ctx) && i == 0 {
                continue;
            }
            if Operation::is_op::<StoreOp>(op, ctx) && i == 1 {
                continue;
            }
            if let Some(name) = st.intrinsics.get(op).map(|s| s.as_str()) {
                let mem_ptr = match name {
                    "llvm.memcpy" | "llvm.memmove" => i <= 1,
                    "llvm.memset" => i == 0,
                    _ => false,
                };
                if mem_ptr {
                    continue;
                }
            }
            if Operation::is_op::<ICmpOp>(op, ctx) {
                continue;
            }
            if call_operand_noncapturing(ctx, st, op, i) {
                continue;
            }
            return None;
        }
    }
    Some(cone)
}

/// `PLIRON_MEMCPYOPT_NOESCAPE=1` (opt-in): prove an alloca disjoint
/// from memory formed elsewhere when the alloca's address never leaves
/// its SSA use cone. This is what lets a whole-object copy through a
/// private temporary forward a writer whose ultimate source is a loaded
/// pointer (indexmap's by-value `Bucket` moves) rather than another
/// alloca.
fn memcpyopt_noescape() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::env_is("PLIRON_MEMCPYOPT_NOESCAPE", "1"));
    TEST_NOESCAPE.with(|c| c.get()).unwrap_or(*ON)
}

thread_local! {
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_NOESCAPE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `other` cannot point into any alloca in `bases`: every candidate
/// alloca's address stays inside its SSA use cone, and `other` is not in
/// that cone. This is the ordinary capture-tracking fact that memory
/// formed elsewhere cannot name a never-captured frame object.
fn unescaped_alloca_disjoint(ctx: &Context, st: &State, bases: &FxHashSet<Value>, other: Value) -> bool {
    let oroot = peel_geps(ctx, other);
    bases.iter().all(|&b| {
        other != b
            && oroot != b
            && nonescaping_alloca_cone(ctx, st, b).is_some_and(|cone| {
                !cone.contains(&other) && !cone.contains(&oroot)
            })
    })
}

/// Peel GEPs (constant or dynamic) to the underlying pointer root.
fn peel_geps(ctx: &Context, mut v: Value) -> Value {
    for _ in 0..16 {
        match v.defining_op() {
            Some(d) if Operation::is_op::<GetElementPtrOp>(d, ctx) => {
                v = d.deref(ctx).get_operand(ctx, 0);
            }
            _ => break,
        }
    }
    v
}

/// `x` and `dst` provably point at different memory: distinct alloca
/// bases (stack slots never overlap, whatever the offsets), an alloca
/// whose address never escapes against memory formed elsewhere, or an
/// alloca base against the caller's `sret` argument — LLVM/Rust `sret`
/// is `noalias` with all other parameters, globals, and local allocas.
/// Two `sret`-side pointers may alias each other — not disjoint.
fn disjoint(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    sret_args: &[Value],
    f: Ptr<Operation>,
    x: Value,
    dst: Value,
) -> bool {
    let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head();
    let xr = peel_geps(ctx, x);
    let dr = peel_geps(ctx, dst);
    let x_sret = sret_args.contains(&xr);
    let d_sret = sret_args.contains(&dr);
    let other_from_sret = |root: Value, sret_root: Value| -> bool {
        if root == sret_root {
            return false;
        }
        // Distinct entry parameter (e.g. `&self` in `Clone::clone(sret, self)`)
        if root.defining_op().is_none() && root.defining_block() == entry {
            return true;
        }
        // Global symbol address cannot alias the caller's stack sret buffer.
        if matches!(st.consts.get(root), Some(ConstVal::Sym { .. }))
            || root
                .defining_op()
                .is_some_and(|d| Operation::is_op::<pliron_llvm::ops::AddressOfOp>(d, ctx))
        {
            return true;
        }
        false
    };
    let xa = alloca_bases(ctx, st, inc, x);
    let da = alloca_bases(ctx, st, inc, dst);
    match (xa.as_ref(), da.as_ref(), x_sret, d_sret) {
        (Some(a), Some(b), _, _) => return a.is_disjoint(&b),
        (Some(_), _, _, true) | (_, Some(_), true, _) => return true,
        (_, _, false, true) if other_from_sret(xr, dr) => return true,
        (_, _, true, false) if other_from_sret(dr, xr) => return true,
        _ => {}
    }
    if memcpyopt_noescape() {
        if let Some(a) = xa.as_ref() {
            if unescaped_alloca_disjoint(ctx, st, a, dst) {
                return true;
            }
        }
        if let Some(a) = da.as_ref() {
            if unescaped_alloca_disjoint(ctx, st, a, x) {
                return true;
            }
        }
    }
    false
}

/// What an op may do to the bytes a tracked pointer addresses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TouchKind {
    /// Only reads (a `load`, a `memcpy`'s source operand).
    Read,
    /// Only writes (a `store`, a `memcpy`/`memset`'s destination).
    Write,
    /// May do either or something else entirely: a call operand, the
    /// pointer escaping as a scalar (`gep` index, stored value), or an
    /// access through a derived pointer whose offset tracking was lost.
    Other,
}

/// One op's accesses of the queried range. `ranges` are half-open byte
/// intervals relative to the query's `off` (not to `base`); they are
/// exact for a pure `Read`/`Write` access kind. `unknown` means at least
/// one access had no statically placed extent. `Other` is deliberately
/// opaque as a byte range: it may be a merged read+write or an escape,
/// so callers seed it as a whole-range possible reader and never use it
/// as a hiding write.
#[derive(Clone)]
struct BaseTouch {
    kind: TouchKind,
    ranges: Vec<(u64, u64)>,
    unknown: bool,
}

impl BaseTouch {
    fn new(kind: TouchKind, range: Option<(u64, u64)>) -> Self {
        let mut ranges = Vec::new();
        if kind != TouchKind::Other {
            if let Some((lo, hi)) = range {
                ranges.push((lo, hi));
            }
        }
        BaseTouch { kind, ranges, unknown: kind == TouchKind::Other || range.is_none() }
    }
}

/// Merge one located (or unknown) access into `op`'s touch. Mixed
/// read/write access becomes `Other`, whose range precision is abandoned
/// rather than guessed.
fn record_touch(
    out: &mut Touches,
    op: Ptr<Operation>,
    kind: TouchKind,
    range: Option<(u64, u64)>,
) {
    if let Some(e) = out.get_mut(&op) {
        if e.kind == TouchKind::Other || e.kind != kind {
            e.kind = TouchKind::Other;
            e.ranges.clear();
            e.unknown = true;
        } else {
            match range {
                Some((lo, hi)) => range_insert(&mut e.ranges, lo, hi),
                None => e.unknown = true,
            }
        }
        return;
    }
    out.insert(op, BaseTouch::new(kind, range));
}

/// Every op that may touch the range, classified — `Read` and `Other`
/// may observe the bytes, `Write` and `Other` may change them.
type Touches = FxHashMap<Ptr<Operation>, BaseTouch>;

/// Every op that may touch bytes `[off, off+len)` of the alloca `base`,
/// walked through GEP chains (`None` = the walk overflowed or the base's
/// address reached something unbounded, so "not provably clear"). An op
/// whose range is unknown — a call taking the pointer, a store of the
/// pointer as a value, a non-constant GEP's consumer — counts as touching
/// everything.
fn base_touches(
    ctx: &Context,
    st: &State,
    base: Value,
    size: u64,
    off: u64,
    len: u64,
) -> Option<Touches> {
    base_walk(ctx, st, base, size).map(|w| w.touches(off, len))
}

/// [`base_touches`] for one `(base, size)` asked about several ranges:
/// the walk runs once, on first need, and each range replays it. Only
/// valid while the IR does not change (one forward candidate's checks).
fn base_touches_in(
    ctx: &Context,
    st: &State,
    cache: &mut Option<Option<BaseWalk>>,
    base: Value,
    size: u64,
    off: u64,
    len: u64,
) -> Option<Touches> {
    cache
        .get_or_insert_with(|| base_walk(ctx, st, base, size))
        .as_ref()
        .map(|w| w.touches(off, len))
}

/// The part of [`base_touches`] that does not depend on the queried
/// range: every access the use-cone walk met, in the order it met them
/// (`(op, kind, (offset in base, width))`, no extent when unplaced), and,
/// when the address escaped, the region's ops the wild scan classifies as
/// possible touches, in region order. [`BaseWalk::touches`] replays both
/// in that order, so the map (and its iteration order) is the one a
/// direct walk for the range builds.
struct BaseWalk {
    acc: Vec<(Ptr<Operation>, TouchKind, Option<(u64, u64)>)>,
    wild: Vec<Ptr<Operation>>,
}

impl BaseWalk {
    fn touches(&self, off: u64, len: u64) -> Touches {
        let mut out: Touches = FxHashMap::default();
        for &(op, kind, range) in &self.acc {
            match range {
                Some((lo, width)) => {
                    // Clip the access to the query and record it relative
                    // to `off`; a zero-width access touches nothing.
                    let qend = off.saturating_add(len);
                    let a = lo.max(off);
                    let b = lo.saturating_add(width).min(qend);
                    if a < b {
                        record_touch(&mut out, op, kind, Some((a - off, b - off)));
                    }
                }
                None => record_touch(&mut out, op, kind, None),
            }
        }
        // An op the cone placed in this range keeps its own touch; one
        // it did not (outside the range, or never met) becomes `Other`.
        for &op in &self.wild {
            if !out.contains_key(&op) {
                record_touch(&mut out, op, TouchKind::Other, None);
            }
        }
        out
    }
}

fn base_walk(ctx: &Context, st: &State, base: Value, size: u64) -> Option<BaseWalk> {
    let mut acc: Vec<(Ptr<Operation>, TouchKind, Option<(u64, u64)>)> = Vec::new();
    let mut seen = 0usize;
    // The address left the use-def cone (stored as a value, used as an
    // index, turned into an integer): from then on any access through a
    // pointer we cannot place may be an access to `base`.
    let mut escaped = false;
    // (pointer value, its byte offset in base, offset known) — a graph,
    // not a tree: branch operands carry the pointer into block params,
    // and a loop-carried param can carry it back in.
    let mut done: FxHashSet<(Value, u64, bool)> = FxHashSet::default();
    let mut work: Vec<(Value, u64, bool)> = vec![(base, 0, true)];
    while let Some((p, bo, known)) = work.pop() {
        if !done.insert((p, bo, known)) {
            continue;
        }
        for u in p.uses_iter(ctx) {
            seen += 1;
            if seen > 512 {
                return None;
            }
            let op = u.user_op();
            let i = u.find_index(ctx);
            if let Some(param) = succ_param(ctx, op, i) {
                work.push((param, bo, known));
                continue;
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if i != 0 {
                    // The pointer is an index — it escapes as a scalar.
                    acc.push((op, TouchKind::Other, None));
                    escaped = true;
                    continue;
                }
                let r = op.deref(ctx).get_result(ctx, 0);
                match gep_offset(ctx, st, op).and_then(|go| (bo as i64).checked_add(go)) {
                    Some(nb) if known && nb >= 0 && nb as u64 <= size => {
                        work.push((r, nb as u64, true))
                    }
                    _ => work.push((r, 0, false)),
                }
                continue;
            }
            if matches!(
                st.intrinsics.get(op).map(|s| s.as_str()),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) {
                continue;
            }
            if !known {
                // Same escape test as the located-pointer `else` below:
                // an unlocated derived pointer reaching a value position
                // (stored to memory above all) publishes `base`'s address
                // just as much. The wild scan has to run so accesses
                // through the stored pointer count as touches — seed
                // 20099 stored a variable-offset `dst` gep into a slot
                // and later wrote `dst` through the reload, between the
                // copy and its reader.
                let positional = Operation::is_op::<LoadOp>(op, ctx)
                    || (Operation::is_op::<StoreOp>(op, ctx) && i == 1)
                    || Operation::is_op::<CallOp>(op, ctx)
                    || st.invokes.contains(op)
                    || st.intrinsics.get(op).is_some()
                    || Operation::is_op::<ICmpOp>(op, ctx);
                if !positional {
                    escaped = true;
                }
                acc.push((op, TouchKind::Other, None));
                continue;
            }
            // Byte range of the access, when it is statically known.
            let (range, kind) = if Operation::is_op::<LoadOp>(op, ctx) {
                (
                    Some((bo, size_align(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).0)),
                    TouchKind::Read,
                )
            } else if Operation::is_op::<StoreOp>(op, ctx) && i == 1 {
                (
                    Some((bo, size_align(ctx, op.deref(ctx).get_operand(ctx, 0).get_type(ctx)).0)),
                    TouchKind::Write,
                )
            } else if i <= 1
                && matches!(
                    st.intrinsics.get(op).map(|s| s.as_str()),
                    Some("llvm.memcpy" | "llvm.memmove" | "llvm.memset")
                )
            {
                (
                    op.deref(ctx)
                        .operands(ctx)
                        .nth(2)
                        .and_then(|v| const_int(ctx, st, v))
                        .and_then(|n| u64::try_from(n).ok())
                        .map(|n| (bo, n)),
                    if i == 0 { TouchKind::Write } else { TouchKind::Read },
                )
            } else {
                // A call operand is a touch at the call (as before); a
                // compare observes nothing. Everything else — the address
                // stored as a value above all — publishes it.
                if !(Operation::is_op::<CallOp>(op, ctx)
                    || st.invokes.contains(op)
                    || st.intrinsics.get(op).is_some()
                    || Operation::is_op::<ICmpOp>(op, ctx))
                {
                    escaped = true;
                }
                (None, TouchKind::Other)
            };
            acc.push((op, kind, range));
        }
    }
    let mut wild_ops: Vec<Ptr<Operation>> = Vec::new();
    if escaped {
        // Reads and writes of `base` can now come through pointers the
        // cone never saw (`let r = &mut x;` kept in a closure environment
        // or an argument array, reloaded and dereferenced — fuzz seeds
        // 30621/30696/31403 read the destination through such a pointer
        // inside the writer-to-copy window). Every access whose pointer
        // does not resolve to a different alloca, and every call, may
        // touch the range.
        let Some(region) = base
            .defining_op()
            .and_then(|a| a.deref(ctx).get_parent_block())
            .and_then(|b| b.deref(ctx).get_parent_region())
        else {
            return None;
        };
        let mut n = 0usize;
        let elsewhere = |p: Value| alloca_base(ctx, st, None, p).is_some_and(|(b, _)| b != base);
        for b in region.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                n += 1;
                if n > 40_000 {
                    return None;
                }
                let o = op.deref(ctx);
                let wild = if Operation::is_op::<LoadOp>(op, ctx) {
                    !elsewhere(o.get_operand(ctx, 0))
                } else if Operation::is_op::<StoreOp>(op, ctx) {
                    !elsewhere(o.get_operand(ctx, 1))
                } else if let Some(name) = st.intrinsics.get(op) {
                    if name.starts_with("llvm.mem") {
                        !(elsewhere(o.get_operand(ctx, 0))
                            && (name == "llvm.memset" || elsewhere(o.get_operand(ctx, 1))))
                    } else {
                        !(name.starts_with("llvm.lifetime")
                            || name.starts_with("llvm.dbg")
                            || name == "llvm.assume"
                            || name.starts_with("llvm.expect"))
                    }
                } else {
                    Operation::is_op::<CallOp>(op, ctx)
                        || st.invokes.contains(op)
                        || Operation::is_op::<AtomicLoadOp>(op, ctx)
                        || Operation::is_op::<AtomicStoreOp>(op, ctx)
                };
                if wild {
                    wild_ops.push(op);
                }
            }
        }
    }
    Some(BaseWalk { acc, wild: wild_ops })
}

// `PLIRON_TRACE=pliron::memcpyopt=debug`: why a by-value copy was not
// forwarded (`nope!` inside `home_users`, `bail!` in `try_byval`, `why!`
// in `try_forward`).
macro_rules! nope {
    ($($t:tt)*) => {{
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::memcpyopt", "byval: {}", format!($($t)*));
        }
        return None;
    }};
}
macro_rules! bail {
    ($($t:tt)*) => {{
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::memcpyopt", "byval: {}", format!($($t)*));
        }
        return false;
    }};
}

/// One op's touch of a home alloca: the byte range it may read and/or
/// write, or a lifetime marker on the whole object (`kill`: the bytes are
/// undefined past it).
#[derive(Clone, Copy)]
struct Touch {
    read: bool,
    write: bool,
    lo: u64,
    hi: u64,
    kill: bool,
}

/// Every op that touches alloca `a` (through constant GEPs) with the byte
/// ranges it may read or write; `None` when `a`'s address can leave the
/// function's view: stored as a value, turned into an integer, compared,
/// carried by a block argument, or passed to a call that may retain it
/// (neither rustc's `captures(none)` nor our own `nocapture` inference
/// clears the operand) or whose reach is unknown (a raw pointer).
fn home_users(
    ctx: &Context,
    st: &State,
    a: Value,
    size: u64,
    drop_writes: bool,
) -> Option<FxHashMap<Ptr<Operation>, Vec<Touch>>> {
    let mut out: FxHashMap<Ptr<Operation>, Vec<Touch>> = FxHashMap::default();
    let mut work = vec![(a, 0u64)];
    let mut seen = 0usize;
    let touch = |read, write, lo: u64, n: u64| Touch {
        read,
        write,
        lo,
        hi: lo.saturating_add(n),
        kill: false,
    };
    while let Some((p, base)) = work.pop() {
        for u in p.uses_iter(ctx) {
            seen += 1;
            if seen > 512 {
                nope!("home: gep as a non-base operand");
            }
            let op = u.user_op();
            let i = u.find_index(ctx);
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if i != 0 {
                    nope!("home: gep past the object");
                }
                let o = gep_offset(ctx, st, op)?;
                let nb = (base as i64).checked_add(o)?;
                if nb < 0 || nb as u64 > size {
                    nope!("home: address stored as a value");
                }
                work.push((op.deref(ctx).get_result(ctx, 0), nb as u64));
            } else if Operation::is_op::<LoadOp>(op, ctx) {
                let w = size_align(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).0;
                out.entry(op).or_default().push(touch(true, false, base, w));
            } else if Operation::is_op::<StoreOp>(op, ctx) {
                if i != 1 {
                    nope!("home: memset byte operand");
                }
                let w = size_align(ctx, op.deref(ctx).get_operand(ctx, 0).get_type(ctx)).0;
                out.entry(op).or_default().push(touch(false, true, base, w));
            } else if let Some(name) = st.intrinsics.get(op).map(|s| s.as_str()) {
                let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
                match name {
                    "llvm.lifetime.start" | "llvm.lifetime.end" => {
                        // A marker on the object itself with its full size
                        // (or no size) ends every byte's value; one on a
                        // field says nothing about the rest.
                        let whole = i == 1
                            && base == 0
                            && const_int(ctx, st, opnds[0]).is_none_or(|n| n < 0 || n as u64 >= size);
                        out.entry(op).or_default().push(Touch {
                            read: false,
                            write: false,
                            lo: 0,
                            hi: 0,
                            kill: whole,
                        });
                    }
                    "llvm.memcpy" | "llvm.memmove" | "llvm.memset" if i <= 1 => {
                        // memset's operand 1 is the byte, not a pointer.
                        if i == 1 && name == "llvm.memset" {
                            nope!("home: unknown intrinsic");
                        }
                        let n = const_int(ctx, st, opnds[2])
                            .and_then(|n| u64::try_from(n).ok())
                            .unwrap_or(size);
                        out.entry(op).or_default().push(touch(i == 1, i == 0, base, n));
                    }
                    _ => return None,
                }
            } else if let Some(c) = Operation::get_op::<CallOp>(op, ctx) {
                let direct = c.get_attr_llvm_call_callee(ctx).is_some();
                if !direct && i == 0 {
                    nope!("home: indirect callee operand");
                }
                let ai = i - usize::from(!direct);
                let info = st.calls.get(op)?;
                // Drop glue on the home (`drop_in_place`, `drop_glue<T>`):
                // a drop retains nothing, and it never reads the bytes a
                // by-value callee wrote. The local was moved into that
                // call (its drop flag is false from there until a new
                // value is stored) or it is `Copy` and has no drop glue; a
                // partially moved struct drops its remaining fields one by
                // one. An inlined drop shows up as plain loads and counts.
                let drop = info
                    .callee
                    .as_deref()
                    .is_some_and(|s| s.contains("4core3ptr9drop_glue") || s.contains("13drop_in_place"));
                let nocap = drop
                    || info.nocap.as_ref().is_some_and(|n| n.get(ai) == Some(&true))
                    || c
                        .get_attr_llvm_call_callee(ctx)
                        .and_then(|id| st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())))
                        .and_then(|sym| st.nocapture.get(sym))
                        .is_some_and(|s| s.contains(&(ai as u32)));
                let Some((n, _)) = info.arg_extent.as_ref().and_then(|e| e.get(ai)).copied() else {
                    nope!("home: call operand has no extent ({:?} #{ai})", info.callee);
                };
                if !nocap || n == 0 {
                    nope!("home: call operand may retain (nocap {nocap}) or has no extent ({n}) ({:?} #{ai})", info.callee);
                }
                let rw = !drop || drop_writes;
                out.entry(op).or_default().push(touch(rw, rw, base, n));
            } else {
                nope!("home: address escapes into {}", Operation::get_opid(op, ctx));
            }
        }
    }
    Some(out)
}

/// Bytes `[lo, hi)` of a home alloca are dead after `call`: on every path
/// from it they are fully overwritten, or the object's lifetime ends, or
/// the function leaves, before any read of them. Reads and writes are the
/// alloca's own `users` — nothing else can reach its bytes. A budget bounds
/// the walk; running out means "not shown dead".
fn dead_after(
    ctx: &Context,
    st: &State,
    users: &FxHashMap<Ptr<Operation>, Vec<Touch>>,
    call: Ptr<Operation>,
    lo: u64,
    hi: u64,
) -> Option<bool> {
    const MAX_BLOCKS: usize = 64;
    let mut rewritten = false;
    const MAX_OPS: usize = 4096;
    let mut ops_seen = 0usize;
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    // (block, first op to scan; `None` = from the block's top)
    let mut work: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> = Vec::new();
    let Some(cb) = call.deref(ctx).get_parent_block() else {
        return None;
    };
    work.push((cb, call.get_next(ctx)));
    if let Some(&(pad, _)) = st.invokes.get(call) {
        work.push((pad, None));
    }
    while let Some((b, from)) = work.pop() {
        if from.is_none() && !visited.insert(b) {
            continue;
        }
        if visited.len() > MAX_BLOCKS {
            return None;
        }
        let mut cur = match from {
            Some(op) => Some(op),
            None => b.deref(ctx).get_head(),
        };
        let mut stopped = false;
        let mut last = None;
        let binv = st.invokes.may_be_in(ctx, b);
        while let Some(op) = cur {
            ops_seen += 1;
            if ops_seen > MAX_OPS {
                return None;
            }
            last = Some(op);
            if let Some(ts) = users.get(&op) {
                if ts.iter().any(|t| t.read && t.lo < hi && lo < t.hi) {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::memcpyopt", "byval: home read after the call by {} {:?}",
                            Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.clone()));
                    }
                    return None;
                }
                if ts.iter().any(|t| t.kill || (t.write && t.lo <= lo && hi <= t.hi)) {
                    rewritten |= ts.iter().any(|t| t.write && t.lo <= lo && hi <= t.hi);
                    stopped = true;
                    break;
                }
            }
            if binv && let Some(&(pad, _)) = st.invokes.get(op) {
                work.push((pad, None));
            }
            cur = op.get_next(ctx);
        }
        if stopped {
            continue;
        }
        // Fell off the block's end: its terminator's successors.
        if let Some(t) = last {
            for s in t.deref(ctx).successors(ctx) {
                work.push((s, None));
            }
        }
    }
    Some(rewritten)
}

/// `PLIRON_BYVALHOME=1`: `memcpy(%t, %s, n); call f(.., %t, ..)`, where `%t`
/// is a fresh `n`-byte alloca the callee takes by value and never writes
/// (`CallInfo::arg_byval_ro`, rustc's deduced `readonly`), becomes
/// `call f(.., %s, ..)`. `%s` points `off` bytes into an alloca `%a` whose
/// address never leaves the function's view (`home_users`), and no write
/// reaches `%a`'s bytes between the copy and the call, so the callee reads
/// exactly the bytes the copy would have carried and leaves them as they
/// were. `%a` goes into `State::homes` so SROA keeps it one stack object:
/// split, it would scalarize every other access and copy the scalars into
/// a fresh temp at this very call — nine loop-carried SSA values for
/// regex-syntax's `concat = self.push_group(concat)?`.
fn try_byval(ctx: &mut Context, st: &mut State, m: Ptr<Operation>) -> bool {
    if st.volatile.contains(m) || st.intrinsics.get(m).map(|s| s.as_str()) != Some("llvm.memcpy")
    {
        return false;
    }
    let o: Vec<Value> = m.deref(ctx).operands(ctx).collect();
    let (dst, src) = (o[0], o[1]);
    let Some(n) = const_int(ctx, st, o[2]).and_then(|n| u64::try_from(n).ok()) else {
        bail!("copy length not constant");
    };
    let Some(t_op) = dst.defining_op() else {
        return false;
    };
    if n == 0 || !Operation::is_op::<AllocaOp>(t_op, ctx) {
        return false;
    }
    let Some(&(tsize, talign)) = st.allocas.get(dst) else {
        return false;
    };
    if tsize != n || talign == 0 {
        bail!("temp size {tsize} != copy length {n}");
    }
    // `%t`'s uses: this copy as destination, lifetime markers, one call
    // operand.
    let mut call = None;
    let mut markers = Vec::new();
    for u in dst.uses_iter(ctx) {
        let op = u.user_op();
        let i = u.find_index(ctx);
        if op == m {
            if i != 0 {
                bail!("temp is the copy source");
            }
            continue;
        }
        if matches!(
            st.intrinsics.get(op).map(|s| s.as_str()),
            Some("llvm.lifetime.start" | "llvm.lifetime.end")
        ) {
            markers.push(op);
            continue;
        }
        if call.is_some() || !Operation::is_op::<CallOp>(op, ctx) {
            bail!("temp has another use: {}", Operation::get_opid(op, ctx));
        }
        call = Some((op, i));
    }
    let Some((call, idx)) = call else {
        return false;
    };
    let Some(c) = Operation::get_op::<CallOp>(call, ctx) else {
        bail!("temp use is not a call");
    };
    let direct = c.get_attr_llvm_call_callee(ctx).is_some();
    if !direct && idx == 0 {
        bail!("temp is the callee");
    }
    let ai = idx - usize::from(!direct);
    let Some(ci) = st.calls.get(call) else {
        bail!("call without CallInfo");
    };
    let ro = ci.arg_byval_ro.as_ref().is_some_and(|v| v.get(ai) == Some(&true));
    let ext = ci.arg_extent.as_ref().and_then(|e| e.get(ai)).copied();
    if ext.map(|e| e.0) != Some(n) {
        bail!("operand extent {ext:?} is not the copy length {n}");
    }
    let block = m.deref(ctx).get_parent_block().unwrap();
    if call.deref(ctx).get_parent_block() != Some(block) {
        bail!("call in another block");
    }
    let Some((a, off)) = alloca_base(ctx, st, None, src) else {
        bail!("source is not a constant offset into an alloca");
    };
    let Some(&(asize, aalign)) = st.allocas.get(a) else {
        return false;
    };
    if a == dst
        || st.promoted.contains(a)
        || off.checked_add(n).is_none_or(|e| e > asize)
        || aalign < talign
        || off % talign != 0
    {
        bail!("home range/alignment/promotion");
    }
    let Some(users) = home_users(ctx, st, a, asize, false) else {
        bail!("home escapes");
    };
    // Another operand of the same call reaching into `%a`: the callee
    // could write the bytes it reads.
    if users.contains_key(&call) {
        bail!("another operand of the call reaches the home");
    }
    // No write into `[off, off+n)` between the copy and the call. Ops that
    // don't touch `%a` can't reach its bytes — its address never escaped.
    let mut cur = m.get_next(ctx);
    loop {
        let Some(op) = cur else {
            bail!("block ends before the call");
        };
        if op == call {
            break;
        }
        if let Some(ts) = users.get(&op)
            && ts.iter().any(|t| t.write && t.lo < off + n && off < t.hi)
        {
            bail!("home written between the copy and the call");
        }
        cur = op.get_next(ctx);
    }
    // The callee may write its by-value copy — now `%a`'s bytes — unless
    // rustc deduced the param `readonly`; otherwise those bytes must be
    // dead after the call (MIR moved the local out: nothing reads it
    // before a whole new value is stored).
    // The callee may write its by-value copy — now `%a`'s bytes — unless
    // rustc deduced the param `readonly`; otherwise those bytes must be
    // dead after the call (MIR moved the local out: nothing reads it
    // before a whole new value is stored). Either way the local must get
    // a new value on some path after the call: that is the loop-carried
    // shape this pays for. A temp that is consumed and never rewritten
    // (`let c = make(); consume(c)`) promotes better: its scalars feed
    // the copy directly and the call's is the only copy there is.
    let dead = dead_after(ctx, st, &users, call, off, off + n);
    match dead {
        Some(true) => {}
        Some(false) if n >= 64 => {}
        Some(false) => bail!("home not rewritten after the call"),
        None if ro => bail!("readonly callee, home not shown rewritten"),
        None => bail!("home read after the call before a new value"),
    }
    if pliron_cfg::tracing_on() {
        tracing::debug!(target: "pliron::memcpyopt", "byval: homed n {n} off {off} asize {asize} ro {ro} callee {:?}", ci.callee);
    }
    Operation::replace_operand(call, ctx, idx, src);
    for mk in markers {
        st.intrinsics.remove(mk);
        Operation::erase(mk, ctx);
    }
    st.intrinsics.remove(m);
    Operation::erase(m, ctx);
    st.allocas.remove(dst);
    st.promoted.remove(dst);
    Operation::erase(t_op, ctx);
    st.homes.insert(a);
    true
}

// r[impl iropt.memcpyopt]
pub fn run(ctx: &mut Context, st: &mut State) {
    let mut n = 0;
    // The symbol is only for the trace: the `fwd:` lines that follow a
    // `fn` line belong to that function.
    let trace = pliron_cfg::tracing_on();
    let funcs: Vec<_> = st
        .funcs
        .iter()
        .map(|(name, f)| {
            let sret_sz = if f.exts.sret_size > 0 {
                f.exts.sret_size
            } else {
                f.sret_ty.map(|t| size_align(ctx, t).0).unwrap_or(0)
            };
            let sret_al = f.sret_ty.map(|t| size_align(ctx, t).1).unwrap_or(1);
            (
                f.op,
                f.exts.params.clone(),
                sret_sz,
                sret_al,
                trace.then(|| name.clone()),
            )
        })
        .collect();
    for (f, params, sret_size, sret_align, name) in funcs {
        if !opt_body(ctx, st, f) {
            continue;
        }
        if let Some(name) = name {
            tracing::debug!(target: "pliron::memcpyopt", "fn {name}");
        }
        let bname = crate::bisect_name(st, f);
        let Some(entry) = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head() else {
            continue;
        };
        let sret_args: Vec<Value> = params
            .iter()
            .enumerate()
            .filter(|(i, e)| **e == ArgExt::SRet && *i < entry.deref(ctx).get_num_arguments())
            .map(|(i, _)| entry.deref(ctx).get_argument(ctx, i))
            .collect();
        let blocks: Vec<_> = f.deref(ctx).get_region(ctx, 0).deref(ctx).collect_vec(ctx);
        let mut dom = None;
        let mut pin = None;
        let mut loops = None;
        let mut memo = WalkMemo::new();
        for b in blocks {
            let ops: Vec<_> = b.deref(ctx).collect_vec(ctx);
            for op in ops {
                // Only candidate copies consume bisect units.
                if matches!(
                    st.intrinsics.get(op).map(|s| s.as_str()),
                    Some("llvm.memcpy" | "llvm.memmove")
                ) && !crate::bisect_in("memcpyopt", &bname)
                {
                    continue;
                }
                let did = try_forward_sret(
                    ctx,
                    st,
                    f,
                    &mut dom,
                    &mut pin,
                    &mut loops,
                    &mut memo,
                    &sret_args,
                    sret_size,
                    sret_align,
                    op,
                );
                if did {
                    memo.clear();
                }
                n += did as usize;
            }
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats","memcpyopt {}: {n} call slots forwarded", st.cgu)
        };
    }
}

/// `PLIRON_BYVALHOME=1`: [`try_byval`] over every function. Runs right
/// before SROA — after `phisimp` has removed the block arguments the
/// inliner bound callee params through (a home alloca's address must not
/// flow through one), and after the `nocapture` inference `home_users`
/// consults for the home's other call operands.
pub fn run_byval(ctx: &mut Context, st: &mut State) {
    let mut n = 0;
    let funcs: Vec<_> = st.funcs.values().map(|f| f.op).collect();
    for f in funcs {
        if !opt_body(ctx, st, f) {
            continue;
        }
        let blocks: Vec<_> = f.deref(ctx).get_region(ctx, 0).deref(ctx).collect_vec(ctx);
        for b in blocks {
            let ops: Vec<_> = b.deref(ctx).collect_vec(ctx);
            for op in ops {
                n += try_byval(ctx, st, op) as usize;
            }
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats","byvalhome {}: {n} by-value args homed", st.cgu)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inline::{blocks, ops};
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::op::Op;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::{CallIntrinsicOp, FuncOp};

    /// The in-place `range_insert` and the clone-free `add_ranges` give
    /// the sets (and the "grew" answers) of the sort-and-merge versions
    /// they replaced, on every normalized set the route scan can build.
    #[test]
    fn range_ops_match_sort_and_merge() {
        fn insert_ref(rs: &mut Vec<(u64, u64)>, lo: u64, hi: u64) {
            if lo >= hi {
                return;
            }
            rs.push((lo, hi));
            rs.sort_unstable();
            let mut out: Vec<(u64, u64)> = Vec::new();
            for &(a, b) in rs.iter() {
                match out.last_mut() {
                    Some(x) if a <= x.1 => x.1 = x.1.max(b),
                    _ => out.push((a, b)),
                }
            }
            *rs = out;
        }
        fn add_ref(rs: &mut Vec<(u64, u64)>, add: &[(u64, u64)]) -> bool {
            let before = rs.clone();
            for &(lo, hi) in add {
                insert_ref(rs, lo, hi);
            }
            cap_route_ranges(rs);
            *rs != before
        }
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = |k: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % k
        };
        for _ in 0..20_000 {
            let (mut a, mut b): (Vec<(u64, u64)>, Vec<(u64, u64)>) = (Vec::new(), Vec::new());
            for _ in 0..rnd(40) {
                let add: Vec<(u64, u64)> = (0..rnd(3) + 1)
                    .map(|_| {
                        let lo = rnd(64);
                        (lo, lo + rnd(9))
                    })
                    .collect();
                if rnd(4) == 0 {
                    let (lo, hi) = (rnd(64), rnd(64));
                    range_subtract(&mut a, lo, hi);
                    cap_route_ranges(&mut a);
                    range_subtract(&mut b, lo, hi);
                    cap_route_ranges(&mut b);
                } else if rnd(2) == 0 {
                    assert_eq!(add_ranges(&mut a, &add), add_ref(&mut b, &add));
                } else {
                    for &(lo, hi) in &add {
                        range_insert(&mut a, lo, hi);
                        insert_ref(&mut b, lo, hi);
                    }
                    cap_route_ranges(&mut a);
                    cap_route_ranges(&mut b);
                }
                assert_eq!(a, b);
            }
        }
    }

    /// Parse `input`; register the memcpy in `st.intrinsics` and the two
    /// 8-byte allocas in `st.allocas` (builder-side tables the parser
    /// leaves empty). Returns (func, memcpy op).
    fn fixture(input: &str, st: &mut State, ctx: &mut Context) -> (Ptr<Operation>, Ptr<Operation>) {
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let f = blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let mut m = None;
        for b in blocks(ctx, f) {
            for o in ops(ctx, b) {
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    st.allocas.insert(o.deref(ctx).get_result(ctx, 0), (8, 8));
                }
                if Operation::is_op::<CallIntrinsicOp>(o, ctx) {
                    st.intrinsics.insert(o, "llvm.memcpy".to_string());
                    st.consts.insert(
                        o.deref(ctx).get_operand(ctx, 2),
                        crate::state::ConstVal::Bits(8),
                    );
                    m = Some(o);
                }
            }
        }
        (f, m.unwrap())
    }

    const HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
            llvm.br ^loop()
          ^loop():
    "#;
    const TAIL: &str = "        llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            llvm.return\n        }\n    }\n";
    const MC: &str = "            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n";

    /// Loop-carried stale read: the load sits before the writer, so on
    /// iteration 2+ it reads last iteration's store — defined bytes the
    /// rebase would swap for `dst`'s own bytes (the post-copy `dst`
    /// store on the wrap path lands in no window). Must refuse.
    #[test]
    fn stale_pre_copy_read_refused() {
        let input = format!(
            "{HEAD}            r = llvm.load tmp : builtin.integer i64;\n            llvm.store *tmp <- v;\n{MC}            llvm.store *dst <- v;\n{TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Same loop with the load after the store: the covering writer
    /// dominates the read, so the rebase hands it the same bytes.
    #[test]
    fn covered_pre_copy_read_forwarded() {
        let input = format!(
            "{HEAD}            llvm.store *tmp <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{MC}            llvm.store *dst <- v;\n{TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// A partial writer before the loop, the copy inside it, and `dst`
    /// changed after the copy: the next iteration's copy restored
    /// `tmp`'s bytes, the rebased code would keep the changed ones
    /// (regex-syntax `alternate_literals`: a double free). Must refuse.
    #[test]
    fn partial_writer_outside_loop_refused() {
        let pre = "            four = llvm.constant <builtin.integer <3: i32>> : builtin.integer i32;\n            llvm.store *tmp <- four;\n            llvm.br ^loop()\n          ^loop():\n";
        let head = HEAD.replace("            llvm.br ^loop()\n          ^loop():\n", pre);
        assert_ne!(head, HEAD);
        let input = format!("{head}{MC}            llvm.store *dst <- v;\n{TAIL}");
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Same shape with `dst` only read after the copy: every iteration
    /// sees the writer's bytes either way — still forwarded.
    #[test]
    fn partial_writer_outside_loop_read_only_forwarded() {
        let pre = "            four = llvm.constant <builtin.integer <3: i32>> : builtin.integer i32;\n            llvm.store *tmp <- four;\n            llvm.br ^loop()\n          ^loop():\n";
        let head = HEAD.replace("            llvm.br ^loop()\n          ^loop():\n", pre);
        let input = format!("{head}{MC}            r = llvm.load dst : builtin.integer i64;\n{TAIL}");
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// `HEAD` with a partial writer of `tmp` and the copy ahead of the
    /// loop; the caller supplies the loop body.
    fn copy_before_loop(body: &str) -> String {
        let pre = format!("            four = llvm.constant <builtin.integer <3: i32>> : builtin.integer i32;\n            llvm.store *tmp <- four;\n{MC}            llvm.br ^loop()\n          ^loop():\n");
        let head = HEAD.replace("            llvm.br ^loop()\n          ^loop():\n", &pre);
        assert_ne!(head, HEAD);
        format!("{head}{body}{TAIL}")
    }

    /// A partial writer and the copy before the loop, a `tmp` reader in
    /// it, and `dst` changed after the reader: the reader's second visit
    /// still read the writer's bytes from `tmp`, rebased it would read
    /// what the loop left in `dst` (dsa `emit_shrink`: `to_string`'s
    /// empty buffer became a copy of the `String` the loop appends to,
    /// and the allocator met a block with two owners). Must refuse.
    #[test]
    fn post_copy_reader_in_loop_with_dst_write_refused() {
        let input = copy_before_loop(
            "            r = llvm.load tmp : builtin.integer i64;\n            llvm.store *dst <- v;\n",
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Same shape with `dst` only read in the loop: every visit of the
    /// reader sees the writer's bytes in `dst` — still forwarded.
    #[test]
    fn post_copy_reader_in_loop_read_only_forwarded() {
        let input = copy_before_loop(
            "            r = llvm.load tmp : builtin.integer i64;\n            r2 = llvm.load dst : builtin.integer i64;\n",
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// The `dst` write sits ahead of the reader in the loop body: the
    /// first visit already reads changed bytes. Must refuse (the window
    /// check, before and after the wrap scan).
    #[test]
    fn post_copy_reader_in_loop_dst_write_first_refused() {
        let input = copy_before_loop(
            "            llvm.store *dst <- v;\n            r = llvm.load tmp : builtin.integer i64;\n",
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// The same loop with a writer that covers all of `tmp`: the route
    /// scan of the full-writer path meets the loop's `dst` write on the
    /// way back from the reader and refuses, with or without the wrap
    /// scan of the partial path.
    #[test]
    fn full_writer_post_copy_reader_in_loop_refused() {
        let pre = format!("            llvm.store *tmp <- v;\n{MC}            llvm.br ^loop()\n          ^loop():\n");
        let head = HEAD.replace("            llvm.br ^loop()\n          ^loop():\n", &pre);
        assert_ne!(head, HEAD);
        let input = format!(
            "{head}            r = llvm.load tmp : builtin.integer i64;\n            llvm.store *dst <- v;\n{TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    const COND_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
            tmp8 = llvm.gep <builtin.integer i8> (tmp, eight)[OperandIdx(1)] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
            llvm.br ^loop()
          ^loop():
    "#;

    /// `fixture` registers 8-byte allocas and an 8-byte copy; the
    /// conditional-loop shapes need 16-byte slots (two partial 8-byte
    /// writers) and a 16-byte copy, so the tables are re-registered here.
    fn cond_fixture(body: &str, ctx: &mut Context, st: &mut State) -> (Ptr<Operation>, Ptr<Operation>) {
        let input = format!("{COND_HEAD}{body}            llvm.return\n        }}\n    }}\n");
        let (f, m) = fixture(&input, st, ctx);
        for b in blocks(ctx, f) {
            for o in ops(ctx, b) {
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    st.allocas.insert(o.deref(ctx).get_result(ctx, 0), (16, 8));
                }
                if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                    st.consts.insert(o.deref(ctx).get_operand(ctx, 1), crate::state::ConstVal::Bits(8));
                }
            }
        }
        st.consts.insert(m.deref(ctx).get_operand(ctx, 2), crate::state::ConstVal::Bits(16));
        (f, m)
    }

    /// parry2d `Bvh::find_best`: partial writers of `tmp` early in a loop
    /// iteration, the `memcpy(dst, tmp)` conditional in the same
    /// iteration, `dst` read after the loop. On a rejected iteration the
    /// writers run but the copy does not — rebased, they overwrite the
    /// last ACCEPTED bytes the exit read must still see. The dominance
    /// path's window and wrap scans both pass (nothing touches `dst`
    /// between writer and copy; the wrap scan cuts at the writer inside
    /// the same iteration) — only the `dst`-reader mirror scan sees the
    /// bypassing route. Must refuse.
    #[test]
    fn cond_copy_in_loop_partial_writers_refused() {
        let body = "            llvm.store *tmp <- v;\n            llvm.store *tmp8 <- v;\n            llvm.cond_br if flag ^accept() else ^skip()\n          ^accept():\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.br ^merge()\n          ^skip():\n            llvm.br ^merge()\n          ^merge():\n            llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            r = llvm.load dst : builtin.integer i64;\n";
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = cond_fixture(body, ctx, st);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// The partial-write-cut blind spot: the reject arm writes only byte
    /// 0 of `dst`, while the exit read is bytes [0, 8). The byte-blind
    /// scan cut at that store and never saw the rejected iteration's
    /// `tmp` writer behind it, although bytes [1, 8) are not hidden.
    /// Must refuse.
    #[test]
    fn cond_copy_in_loop_partial_dst_write_refused() {
        let body = "            llvm.store *tmp <- v;\n            llvm.store *tmp8 <- v;\n            llvm.cond_br if flag ^accept() else ^skip()\n          ^accept():\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.br ^merge()\n          ^skip():\n            b = llvm.constant <builtin.integer <9: i8>> : builtin.integer i8;\n            llvm.store *dst <- b;\n            llvm.br ^merge()\n          ^merge():\n            llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            r = llvm.load dst : builtin.integer i64;\n";
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = cond_fixture(body, ctx, st);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Precision control: the same one-byte reject-arm store completely
    /// hides a one-byte exit read, so no `tmp` byte can leak into that
    /// reader. Must still forward.
    #[test]
    fn cond_copy_in_loop_hidden_byte_read_forwarded() {
        let body = "            llvm.store *tmp <- v;\n            llvm.store *tmp8 <- v;\n            llvm.cond_br if flag ^accept() else ^skip()\n          ^accept():\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.br ^merge()\n          ^skip():\n            b = llvm.constant <builtin.integer <9: i8>> : builtin.integer i8;\n            llvm.store *dst <- b;\n            llvm.br ^merge()\n          ^merge():\n            llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            r = llvm.load dst : builtin.integer i8;\n";
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = cond_fixture(body, ctx, st);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Precision control: an eight-byte reject-arm store hides the whole
    /// eight-byte exit read even though it covers only half the copy.
    /// Must still forward.
    #[test]
    fn cond_copy_in_loop_hidden_wide_read_forwarded() {
        let body = "            llvm.store *tmp <- v;\n            llvm.store *tmp8 <- v;\n            llvm.cond_br if flag ^accept() else ^skip()\n          ^accept():\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.br ^merge()\n          ^skip():\n            llvm.store *dst <- v;\n            llvm.br ^merge()\n          ^merge():\n            llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            r = llvm.load dst : builtin.integer i64;\n";
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = cond_fixture(body, ctx, st);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Control: the same shape with the copy unconditional — every
    /// iteration copies, so the exit read sees the last iteration's
    /// copied bytes either way and the early writes are never observed.
    /// Must forward (validates the fixture).
    #[test]
    fn uncond_copy_in_loop_partial_writers_forwarded() {
        let body = "            llvm.store *tmp <- v;\n            llvm.store *tmp8 <- v;\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            r = llvm.load dst : builtin.integer i64;\n";
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = cond_fixture(body, ctx, st);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Full-range-writer control: the same conditional copy in a loop,
    /// but `tmp` written by one full-range store, which takes the
    /// coverage path — its scans already refuse. The writers' partialness
    /// is exactly what used to admit the unsound forward.
    #[test]
    fn cond_copy_in_loop_full_writer_refused() {
        let input = format!(
            "{HEAD}            llvm.store *tmp <- v;\n            llvm.cond_br if flag ^accept() else ^skip()\n          ^accept():\n{MC}            llvm.br ^merge()\n          ^skip():\n            llvm.br ^merge()\n          ^merge():\n            llvm.cond_br if flag ^loop() else ^xit()\n          ^xit():\n            r = llvm.load dst : builtin.integer i64;\n            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    const ESC_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            cell = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
    "#;

    /// `dst`'s address sits in memory and is reloaded: the load through
    /// the reloaded pointer reads `dst` between the writer and the copy,
    /// where the rebase would already have written it (fuzz seeds
    /// 30621/30696/31403). Must refuse.
    #[test]
    fn escaped_dst_read_in_window_refused() {
        let input = format!(
            "{ESC_HEAD}            llvm.store *cell <- dst;\n            llvm.store *tmp <- v;\n            p = llvm.load cell : llvm.ptr (0);\n            r = llvm.load p : builtin.integer i64;\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// The same loads with `dst`'s address never stored: nothing can
    /// reach `dst` through `p`, so the forward stands.
    #[test]
    fn unescaped_dst_wild_load_forwarded() {
        let input = format!(
            "{ESC_HEAD}            llvm.store *tmp <- v;\n            p = llvm.load cell : llvm.ptr (0);\n            r = llvm.load p : builtin.integer i64;\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Fuzz seed 20099: `dst`'s pointer reached memory through a
    /// *variable*-offset GEP — `store *cell <- gep(dst, idx)` — an
    /// unlocated escape. The `!known` subtree marked the store `Other`
    /// but never ran the wild scan, so the write through the reload
    /// went unseen between the copy and the reader. Must refuse.
    #[test]
    fn unlocated_escaped_dst_write_past_copy_refused() {
        let input = format!(
            "{ESC_HEAD}            four = llvm.constant <builtin.integer <3: i32>> : builtin.integer i32;\n            idx = llvm.load cell : builtin.integer i64;\n            g = llvm.gep <builtin.integer i8> (dst, idx)[OperandIdx(1)] : llvm.ptr (0);\n            llvm.store *cell <- g;\n            llvm.store *tmp <- four;\n{MC}            p = llvm.load cell : llvm.ptr (0);\n            llvm.store *p <- four;\n            r = llvm.load tmp : builtin.integer i64;\n            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// The same unlocated escape, but nothing reads `cell` back and no
    /// wild access lands in a window: `dst` is provably untouched where
    /// it matters — still forwarded.
    #[test]
    fn unlocated_escaped_dst_late_reload_forwarded() {
        let input = format!(
            "{ESC_HEAD}            four = llvm.constant <builtin.integer <3: i32>> : builtin.integer i32;\n            idx = llvm.load cell : builtin.integer i64;\n            g = llvm.gep <builtin.integer i8> (dst, idx)[OperandIdx(1)] : llvm.ptr (0);\n            llvm.store *cell <- g;\n            llvm.store *tmp <- four;\n{MC}            r = llvm.load tmp : builtin.integer i64;\n            p = llvm.load cell : llvm.ptr (0);\n            llvm.store *p <- four;\n            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// `memcpy(tmp, p, 8); memcpy(dst, tmp, 8)` with `p` a loaded
    /// pointer: while `dst` never escapes, no memory cell can name it,
    /// so the writer's source cannot alias the destination and the copy
    /// writer forwards. This is the serde/indexmap whole-`Bucket` chain.
    /// Without the noescape proof (or with `dst` stored into `cell`,
    /// where `p` may have come from) the forward must refuse.
    fn loaded_src_forward(input: &str, on: bool) -> bool {
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(input, st, ctx);
        TEST_NOESCAPE.with(|c| c.set(Some(on)));
        let ok = try_forward(ctx, st, f, &mut None, &mut None, &[], m);
        TEST_NOESCAPE.with(|c| c.set(None));
        ok
    }

    #[test]
    fn loaded_copy_source_unescaped_dst_forwarded() {
        let input = format!(
            "{ESC_HEAD}            p = llvm.load cell : llvm.ptr (0);\n            fill = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, p, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        assert!(loaded_src_forward(&input, true));
        assert!(!loaded_src_forward(&input, false), "opt-in off");
    }

    /// The same chain with the destination reaching the copy through a
    /// block parameter — the shape inlining leaves when the `Option`
    /// construction and the iterator body meet. The non-escape walk must
    /// follow the branch operand into the parameter rather than treating
    /// the edge itself as an escape.
    #[test]
    fn loaded_copy_source_blockparam_dst_forwarded() {
        let input = format!(
            "{ESC_HEAD}            llvm.br ^bb(dst)\n          ^bb(q: llvm.ptr (0)):\n            p = llvm.load cell : llvm.ptr (0);\n            fill = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, p, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (q, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.return\n        }}\n    }}\n"
        );
        assert!(loaded_src_forward(&input, true));
        assert!(!loaded_src_forward(&input, false), "opt-in off");
    }

    #[test]
    fn loaded_copy_source_escaped_dst_refused() {
        let input = format!(
            "{ESC_HEAD}            llvm.store *cell <- dst;\n            p = llvm.load cell : llvm.ptr (0);\n            fill = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, p, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        assert!(!loaded_src_forward(&input, true));
    }

    /// A GEP of `dst` is inside the use cone even when the alloca never
    /// escapes: non-escape rules out memory formed elsewhere, not a
    /// pointer derived from the destination itself.
    #[test]
    fn dst_derived_copy_source_refused() {
        let input = format!(
            "{ESC_HEAD}            p = llvm.gep <builtin.integer i8> (dst, eight)[OperandIdx(1)] : llvm.ptr (0);\n            fill = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, p, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        assert!(!loaded_src_forward(&input, true));
    }

    const ARM_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
            llvm.cond_br if flag ^a() else ^b()
    "#;

    /// `if c { tmp = f() } else { tmp = g() }; memcpy(dst, tmp)`: no
    /// single writer dominates the copy but each arm does — a writer
    /// cut — so the forward is still exact.
    #[test]
    fn sibling_arm_writers_forwarded() {
        let input = format!(
            "{ARM_HEAD}          ^a():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^b():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^join():\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Same arms but the `else` arm writes `dst` instead of `tmp`: the
    /// route's last `dst` touch isn't a writer — refuse.
    #[test]
    fn armed_dst_touch_refused() {
        let input = format!(
            "{ARM_HEAD}          ^a():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^b():\n            llvm.store *dst <- v;\n            llvm.br ^join()\n          ^join():\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    const BR_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
            llvm.store *dst <- v;
            llvm.store *tmp <- v;
            llvm.cond_br if flag ^a() else ^b()
    "#;

    /// `dst` read in the join, where the `b` route skips the copy: the
    /// writer's rebase into `dst` would reach that read without `m`
    /// ever having run — the read sees `tmp`'s bytes where it saw
    /// `dst`'s own. The first write-touch on the `b` route is the
    /// `tmp` writer, not `m` — refuse.
    #[test]
    fn bypass_dst_read_refused() {
        let input = format!(
            "{BR_HEAD}          ^a():\n{MC}            llvm.br ^join()\n          ^b():\n            llvm.br ^join()\n          ^join():\n            r = llvm.load dst : builtin.integer i64;\n            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// Same copy with the `dst` read inside the copied arm: its only
    /// routes pass `m` itself, so the rebase is invisible to it —
    /// forward.
    #[test]
    fn window_dst_read_forwarded() {
        let input = format!(
            "{BR_HEAD}          ^a():\n{MC}            r = llvm.load dst : builtin.integer i64;\n            llvm.br ^join()\n          ^b():\n            llvm.br ^join()\n          ^join():\n            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
    }

    /// `entry -> a -> a2 -> join`, `entry -> b -> join`; `tmp` is written
    /// in `a`, `dst` in `b`, the copy sits in `a` or in `a2`.
    fn window_fixture(copy_in_a2: bool) -> (Context, State, Ptr<Operation>, Ptr<Operation>, Ptr<Operation>, Ptr<Operation>) {
        let (in_a, in_a2) = if copy_in_a2 { ("", MC) } else { (MC, "") };
        let input = format!(
            "{ESC_HEAD}            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;\n            llvm.cond_br if flag ^a() else ^b()\n          ^a():\n            llvm.store *tmp <- v;\n{in_a}            llvm.br ^a2()\n          ^a2():\n{in_a2}            llvm.br ^join()\n          ^b():\n            llvm.store *dst <- v;\n            llvm.br ^join()\n          ^join():\n            llvm.return\n        }}\n    }}\n"
        );
        let mut ctx = Context::new();
        let mut st = State::default();
        let (f, m) = fixture(&input, &mut st, &mut ctx);
        let stores: Vec<Ptr<Operation>> = blocks(&ctx, f)
            .into_iter()
            .flat_map(|b| ops(&ctx, b))
            .filter(|&o| Operation::is_op::<StoreOp>(o, &ctx))
            .collect();
        // Layout order: the `tmp` store in `a`, then the `dst` store in `b`.
        (ctx, st, f, m, stores[0], stores[1])
    }

    /// A `dst` write in a sibling arm is not between a writer and a copy
    /// that share a block, nor between two blocks of the other arm: no
    /// path from the writer to the copy passes it. The dominator test
    /// alone says it is (every `return` site of the dsa interpreter's
    /// `step_one` kept its 160-byte copy into `sret` for that).
    #[test]
    fn sibling_arm_touch_is_not_in_the_window() {
        for copy_in_a2 in [false, true] {
            let (ctx, st, f, m, w, sib) = window_fixture(copy_in_a2);
            let set: FxHashSet<Ptr<Operation>> = [sib].into_iter().collect();
            assert!(any_between_with(&ctx, &st, &mut None, f, m, w, &set, false));
            assert!(!any_between_with(&ctx, &st, &mut None, f, m, w, &set, true), "copy_in_a2={copy_in_a2}");
        }
    }

    /// A touch on the path from the writer's block to the copy's block
    /// stays in the window.
    #[test]
    fn touch_on_the_path_stays_in_the_window() {
        let input = format!(
            "{ESC_HEAD}            llvm.store *tmp <- v;\n            llvm.br ^mid()\n          ^mid():\n            llvm.store *dst <- v;\n            llvm.br ^tail()\n          ^tail():\n{MC}            llvm.return\n        }}\n    }}\n"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        let stores: Vec<Ptr<Operation>> = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<StoreOp>(o, ctx))
            .collect();
        let set: FxHashSet<Ptr<Operation>> = [stores[1]].into_iter().collect();
        assert!(any_between_with(ctx, st, &mut None, f, m, stores[0], &set, true));
    }

    const LT_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
    "#;
    const LT: &str = "            lt = llvm.call_intrinsic @\"llvm.lifetime.start\" (eight, dst) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n";
    const LT_TAIL: &str = "            r = llvm.load dst : builtin.integer i64;\n            llvm.return\n        }\n    }\n";

    /// Forward the copy in `body`, with its two-operand intrinsic
    /// registered as `dst`'s `llvm.lifetime.start`; returns how many of
    /// `dst`'s markers are left.
    fn dst_markers_after_forward(body: &str) -> usize {
        let (mut ctx, mut st, f, m) = lt_fixture(body);
        assert!(try_forward(&mut ctx, &mut st, f, &mut None, &mut None, &[], m));
        st.intrinsics
            .iter()
            .filter(|(_, n)| n.as_str() == "llvm.lifetime.start")
            .count()
    }

    /// `LT_HEAD` + `body` + `LT_TAIL` parsed, allocas and intrinsics
    /// registered; returns the function and the copy.
    fn lt_fixture(body: &str) -> (Context, State, Ptr<Operation>, Ptr<Operation>) {
        let input = format!("{LT_HEAD}{body}{LT_TAIL}");
        let mut ctx = Context::new();
        let mut st = State::default();
        let op = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, &input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, &ctx).unwrap();
        let f = blocks(&ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(&ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, &ctx))
            .unwrap();
        let mut m = None;
        for b in blocks(&ctx, f) {
            for o in ops(&ctx, b) {
                if Operation::is_op::<AllocaOp>(o, &ctx) {
                    st.allocas.insert(o.deref(&ctx).get_result(&ctx, 0), (8, 8));
                }
                if Operation::is_op::<GetElementPtrOp>(o, &ctx) {
                    st.consts.insert(
                        o.deref(&ctx).get_operand(&ctx, 1),
                        crate::state::ConstVal::Bits(4),
                    );
                }
                if Operation::is_op::<CallIntrinsicOp>(o, &ctx) {
                    if o.deref(&ctx).get_num_operands() == 2 {
                        st.intrinsics.insert(o, "llvm.lifetime.start".to_string());
                    } else {
                        st.intrinsics.insert(o, "llvm.memcpy".to_string());
                        st.consts.insert(
                            o.deref(&ctx).get_operand(&ctx, 2),
                            crate::state::ConstVal::Bits(8),
                        );
                        m = Some(o);
                    }
                }
            }
        }
        (ctx, st, f, m.unwrap())
    }

    /// `store tmp; lifetime.start(dst); memcpy(dst, tmp)`: the forwarded
    /// store lands in `dst` ahead of `dst`'s start marker, which would
    /// then call the stored bytes dead (slotmerge reused them: mimas
    /// `install_assoc`). The marker has to go with the copy.
    #[test]
    fn dst_marker_between_writer_and_copy_dropped() {
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!("            llvm.store *tmp <- v;\n{LT}{MC}"));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(n, 0, "dst's lifetime.start still sits after the forwarded write");
    }

    /// The same with the writer in an earlier block and the marker at
    /// the head of the copy's block: the shape of the two dsa corpus
    /// functions recorded before the marker scan existed
    /// (`DragSession::drop`: 12 bytes stored to `dst` in one block,
    /// `lifetime.start(dst)` heading the block that reads them back;
    /// bincode's `next_element_seed`: three field stores and a 240-byte
    /// copy ahead of the tuple's marker). slotmerge gave the bytes to
    /// another slot there and the CLIF checker reported it.
    #[test]
    fn dst_marker_heading_the_copy_block_dropped() {
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!(
            "            llvm.store *tmp <- v;\n            llvm.br ^tail()\n          ^tail():\n{LT}{MC}"
        ));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(n, 0, "dst's lifetime.start still sits between the forwarded write and its read");
    }

    /// `PLIRON_MEMCPYOPT_MOVEMARK`: in one block with nothing touching
    /// `dst` on the way, the marker moves ahead of the writer instead: it
    /// is kept, and it now precedes the forwarded store.
    #[test]
    fn dst_marker_moves_ahead_of_the_writer() {
        TEST_MOVEMARK.with(|c| c.set(Some(true)));
        let (mut ctx, mut st, f, m) = lt_fixture(&format!("            llvm.store *tmp <- v;\n{LT}{MC}"));
        let ok = try_forward(&mut ctx, &mut st, f, &mut None, &mut None, &[], m);
        TEST_MOVEMARK.with(|c| c.set(None));
        assert!(ok);
        let all: Vec<Ptr<Operation>> = blocks(&ctx, f).into_iter().flat_map(|b| ops(&ctx, b)).collect();
        let mk = all.iter().position(|o| st.intrinsics.get(*o).is_some_and(|n| n == "llvm.lifetime.start"));
        let w = all.iter().position(|&o| Operation::is_op::<StoreOp>(o, &ctx)).unwrap();
        assert!(mk.is_some_and(|k| k < w), "start marker dropped or still behind the forwarded store");
    }

    /// A read of `dst` between the writer and the marker sees bytes the
    /// marker has not killed yet; so does a second marker. Neither may
    /// end up behind the moved marker.
    #[test]
    fn dst_marker_stays_behind_a_dst_touch() {
        let lt2 = LT.replace("lt = ", "lt2 = ");
        for mid in ["            old = llvm.load dst : builtin.integer i64;\n", lt2.as_str()] {
            let (mut ctx, st, f, _m) = lt_fixture(&format!("            llvm.store *tmp <- v;\n{mid}{LT}{MC}"));
            let all: Vec<Ptr<Operation>> = blocks(&ctx, f).into_iter().flat_map(|b| ops(&ctx, b)).collect();
            let w = *all.iter().find(|&&o| Operation::is_op::<StoreOp>(o, &ctx)).unwrap();
            let marks: Vec<Ptr<Operation>> =
                all.iter().copied().filter(|o| st.intrinsics.get(*o).is_some_and(|n| n == "llvm.lifetime.start")).collect();
            let mk = *marks.last().unwrap();
            let dbase = mk.deref(&ctx).get_operand(&ctx, 1);
            let wset: FxHashSet<Ptr<Operation>> = [w].into_iter().collect();
            let dmarks: FxHashSet<Ptr<Operation>> = marks.iter().copied().collect();
            assert!(!move_start_marker(&mut ctx, &st, dbase, 8, mk, &wset, &dmarks), "moved over {mid}");
        }
    }

    /// The marker ahead of the writer still bounds `dst` correctly.
    #[test]
    fn dst_marker_before_writer_kept() {
        let n = dst_markers_after_forward(&format!("{LT}            llvm.store *tmp <- v;\n{MC}"));
        assert_eq!(n, 1);
    }

    /// Regression for the `syn::pat::parsing::multi_pat_impl` miscompile
    /// (`cssparser-macros` L522 / proc_macro UAF): an early partial write
    /// in `^entry` (`[4, 8)`) sits ahead of `lifetime.start(dst)` in
    /// `^tail`, while a second partial write (`[0, 4)`) sits between the
    /// marker and the copy. Walking backward from the copy must not stop
    /// at the partial writer `[0, 4)` and miss the marker between `[4, 8)`
    /// and the copy.
    #[test]
    fn dst_marker_between_early_and_partial_writers_dropped() {
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!(
            "            four = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;\n            v32 = llvm.constant <builtin.integer <7: i32>> : builtin.integer i32;\n            p4 = llvm.gep <builtin.integer i8> (tmp, four)[OperandIdx(1)] : llvm.ptr (0);\n            llvm.store *p4 <- v32;\n            llvm.br ^tail()\n          ^tail():\n{LT}            llvm.store *tmp <- v32;\n{MC}"
        ));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(
            n, 0,
            "dst's lifetime.start sits after the early partial write and before the copy"
        );
    }

    /// Safe counterpart: when all partial writers sit strictly after
    /// `lifetime.start(dst)` with no cycle back to the marker, the marker
    /// still bounds `dst` correctly and must be preserved.
    #[test]
    fn dst_marker_before_partial_writers_kept() {
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!(
            "            four = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;\n            v32 = llvm.constant <builtin.integer <7: i32>> : builtin.integer i32;\n{LT}            llvm.store *tmp <- v32;\n            p4 = llvm.gep <builtin.integer i8> (tmp, four)[OperandIdx(1)] : llvm.ptr (0);\n            llvm.store *p4 <- v32;\n{MC}"
        ));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(n, 1, "dst's lifetime.start ahead of all partial writers was dropped");
    }

    /// Loop-scoped partial writers covering all `[0, 8)` bytes after
    /// `lifetime.start(dst)` (the `ruzstd` `MatchGenerator::next_sequence`
    /// `Zip<ChunksExact<8>, ChunksExact<8>>` shape): every byte copied by
    /// `m` is unconditionally written after `lifetime.start(dst)` before `m`,
    /// so no write from a prior iteration crosses `lifetime.start(dst)` and
    /// the marker must be preserved.
    #[test]
    fn dst_marker_before_loop_partial_writers_full_cover_kept() {
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!(
            "            four = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;\n            v32 = llvm.constant <builtin.integer <7: i32>> : builtin.integer i32;\n            cond = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;\n            llvm.br ^loop()\n          ^loop():\n{LT}            llvm.store *tmp <- v32;\n            p4 = llvm.gep <builtin.integer i8> (tmp, four)[OperandIdx(1)] : llvm.ptr (0);\n            llvm.store *p4 <- v32;\n{MC}            r_lp = llvm.load dst : builtin.integer i64;\n            llvm.cond_br if cond ^loop() else ^exit()\n          ^exit():\n"
        ));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(
            n, 1,
            "loop-scoped dst lifetime.start ahead of full-covering partial writers was dropped"
        );
    }

    /// Loop-scoped partial write with unwritten padding `[4, 8)` and
    /// `lifetime.start(tmp)` killing prior-iteration writes to `tmp`:
    /// no prior-iteration write can cross `lifetime.start(tmp)` into
    /// `lifetime.start(dst)`, and `[0, 4)` does not overlap uncovered `[4, 8)`.
    #[test]
    fn dst_marker_in_loop_with_tmp_lifetime_start_kept() {
        let lt_tmp = LT.replace("lt = ", "lt_tmp = ").replace("(eight, dst)", "(eight, tmp)");
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!(
            "            v32 = llvm.constant <builtin.integer <7: i32>> : builtin.integer i32;\n            cond = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;\n            llvm.br ^loop()\n          ^loop():\n{lt_tmp}{LT}            llvm.store *tmp <- v32;\n{MC}            r_lp = llvm.load dst : builtin.integer i64;\n            llvm.cond_br if cond ^loop() else ^exit()\n          ^exit():\n"
        ));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(
            n, 1,
            "dst lifetime.start behind lifetime.start(tmp) in a loop with padding was dropped"
        );
    }

    /// Adversarial soundness case: a loop with NO `lifetime.start(tmp)`
    /// conditionally writes `tmp[4..8]` on some iterations and always writes
    /// `tmp[0..4]` before copying `[0, 8)` to `dst`. On iterations skipping
    /// the `[4, 8)` write, `tmp[4..8]` carries across the loop back-edge and
    /// across `lifetime.start(dst)` into `m`, so `dst`'s marker MUST be
    /// dropped (we must NOT cut `'wcheck` at `m` or `lifetime.end(dst)`).
    #[test]
    fn dst_marker_in_loop_carried_partial_write_dropped() {
        TEST_MOVEMARK.with(|c| c.set(Some(false)));
        let n = dst_markers_after_forward(&format!(
            "            four = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;\n            v32 = llvm.constant <builtin.integer <7: i32>> : builtin.integer i32;\n            cond = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;\n            llvm.br ^loop()\n          ^loop():\n{LT}            llvm.cond_br if cond ^write_hi() else ^write_lo()\n          ^write_hi():\n            p4 = llvm.gep <builtin.integer i8> (tmp, four)[OperandIdx(1)] : llvm.ptr (0);\n            llvm.store *p4 <- v32;\n            llvm.br ^write_lo()\n          ^write_lo():\n            llvm.store *tmp <- v32;\n{MC}            llvm.cond_br if cond ^loop() else ^exit()\n          ^exit():\n"
        ));
        TEST_MOVEMARK.with(|c| c.set(None));
        assert_eq!(
            n, 0,
            "loop-carried partial write across dst lifetime.start must drop dst's marker"
        );
    }

    // ---- `PLIRON_MEMCPYOPT_NOALIASDST`: the copy goes to `*p`, `p` a
    // `noalias` (`&mut [u8; 8]`) entry parameter.

    const NA_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {
          ^entry(p: llvm.ptr (0)):
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
    "#;
    const NA_TAIL: &str = "        };\n          llvm.func @g: llvm.func <llvm.void () variadic = false> []\n    }\n";
    const NA_MC: &str = "            m = llvm.call_intrinsic @\"llvm.memcpy\" (p, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n";

    /// Parse a `NA_HEAD` body, mark `p` `noalias` (`deref` bytes,
    /// `writable`) and try the forward with the knob on or off.
    fn na_forward(body: &str, on: bool, deref: u64, writable: bool) -> bool {
        na_forward_in(body, on, deref, writable, false)
    }

    /// `na_forward` with `State::panic_abort` set as given.
    fn na_forward_in(body: &str, on: bool, deref: u64, writable: bool, panic_abort: bool) -> bool {
        let input = format!("{NA_HEAD}{body}{NA_TAIL}");
        let ctx = &mut Context::new();
        let st = &mut State { panic_abort, ..State::default() };
        let (f, m) = fixture(&input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        let p = entry.deref(ctx).get_argument(ctx, 0);
        st.noalias.insert(p, (deref, writable));
        TEST_NOALIASDST.with(|c| c.set(Some(on)));
        let ok = try_forward(ctx, st, f, &mut None, &mut None, &[], m);
        TEST_NOALIASDST.with(|c| c.set(None));
        ok
    }

    /// `*p = { tmp.x = 7; tmp }`: forwarded into the parameter's pointee
    /// with the knob, refused without it, and refused when `p` is
    /// `readonly` or not known dereferenceable over the copy.
    #[test]
    fn noalias_param_dst_forwarded() {
        let body = format!("            llvm.store *tmp <- v;\n{NA_MC}            llvm.return\n");
        assert!(na_forward(&body, true, 8, true));
        assert!(!na_forward(&body, false, 8, true));
        assert!(!na_forward(&body, true, 8, false));
        assert!(!na_forward(&body, true, 4, true));
    }

    /// Forwarding into an aligned constant-offset GEP of `sret` (`gep(sret, 8)`):
    /// succeeds when within bounds and alignment, even across a may-unwind call
    /// (sret is dead on unwind), and refuses when misaligned (`#[repr(packed)]`)
    /// or out of bounds.
    #[test]
    fn sret_gep_dst_forwarded_and_checked() {
        let run_case = |gep_off: i32, sret_size: u64, sret_align: u64, tmp_align: u64| {
            let input = format!(
                r#"
        builtin.module @m {{
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {{
          ^entry(p: llvm.ptr (0)):
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            off = llvm.constant <builtin.integer <{gep_off}: i64>> : builtin.integer i64;
            dst = llvm.gep <builtin.integer i8> (p, off)[OperandIdx(1)] : llvm.ptr (0);
            llvm.store *tmp <- v;
            c = llvm.call @g () : llvm.func <llvm.void () variadic = false>;
            m = llvm.call_intrinsic @"llvm.memcpy" (dst, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
            llvm.return
          }};
          llvm.func @g: llvm.func <llvm.void () variadic = false> []
        }}
"#
            );
            let ctx = &mut Context::new();
            let st = &mut State::default();
            let (f, m) = fixture(&input, st, ctx);
            let tmp = m.deref(ctx).get_operand(ctx, 1);
            st.allocas.insert(tmp, (8, tmp_align));
            let dst = m.deref(ctx).get_operand(ctx, 0);
            if let Some(gep_op) = dst.defining_op() {
                st.consts.insert(
                    gep_op.deref(ctx).get_operand(ctx, 1),
                    ConstVal::Bits(gep_off as u128),
                );
            }
            let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
            let p = entry.deref(ctx).get_argument(ctx, 0);
            try_forward_sret(ctx, st, f, &mut None, &mut None, &mut None, &mut WalkMemo::default(), &[p], sret_size, sret_align, m)
        };
        // Aligned + in-bounds (e.g. enum payload at sret + 8): forwarded even across may-unwind call.
        assert!(run_case(8, 16, 8, 8));
        // Misaligned offset (e.g. #[repr(packed)] at sret + 1 with tmp_align = 8): refused.
        assert!(!run_case(1, 16, 8, 8));
        // Out of sret bounds: refused.
        assert!(!run_case(12, 16, 8, 4));
    }

    /// Regression (Burn `TensorCreationOptions::resolve_dtype` + systematic sret
    /// exit-path audit): rebasing writers of `tmp` onto `sret` at offset 0 must
    /// refuse whenever a normal `ReturnOp` is reachable from a writer without
    /// passing through `m`, for BOTH full-range writers (Burn `unwrap_or(default)`
    /// clobbered `default` in `sret` with `Option::None`) and dominating partial
    /// writers. Unwinds between a writer and `m` remain legal (sret is dead on
    /// unwind).
    fn run_sret_offset0_case(full_writer: bool, has_early_return: bool) -> bool {
        let write_line = if full_writer {
            "llvm.store *tmp <- v;"
        } else {
            "llvm.store *tmp <- v32;"
        };
        let branch = if has_early_return {
            r#"            llvm.cond_br if flag ^out() else ^copy()
          ^out():
            llvm.return
          ^copy():"#
        } else {
            r#"            c = llvm.call @g () : llvm.func <llvm.void () variadic = false>;
            llvm.br ^copy()
          ^copy():"#
        };
        let input = format!(
            r#"
        builtin.module @m {{
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void (llvm.ptr (0), builtin.integer i1) variadic = false> [] {{
          ^entry(p: llvm.ptr (0), flag: builtin.integer i1):
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            v32 = llvm.constant <builtin.integer <7: i32>> : builtin.integer i32;
            {write_line}
{branch}
            m = llvm.call_intrinsic @"llvm.memcpy" (p, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
            llvm.return
          }};
          llvm.func @g: llvm.func <llvm.void () variadic = false> []
        }}
"#
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        let tmp = m.deref(ctx).get_operand(ctx, 1);
        st.allocas.insert(tmp, (8, 8));
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        let p = entry.deref(ctx).get_argument(ctx, 0);
        try_forward_sret(ctx, st, f, &mut None, &mut None, &mut None, &mut WalkMemo::default(), &[p], 8, 8, m)
    }

    #[test]
    fn sret_offset0_full_writer_return_between_refused() {
        assert!(!run_sret_offset0_case(true, true), "full-range writer at sret+0 must refuse early return bypassing m");
        assert!(run_sret_offset0_case(true, false), "full-range writer at sret+0 across may-unwind call should still forward");
    }

    #[test]
    fn sret_offset0_partial_dom_writer_return_between_refused() {
        assert!(!run_sret_offset0_case(false, true), "partial dominating writer at sret+0 must refuse early return bypassing m");
        assert!(run_sret_offset0_case(false, false), "partial dominating writer at sret+0 across may-unwind call should still forward");
    }

    /// A call that may unwind between the redirected writer and the copy:
    /// the caller's landing pad would see `*p` already written. Refuse.
    #[test]
    fn noalias_param_dst_unwind_between_refused() {
        let body = format!(
            "            llvm.store *tmp <- v;\n            c = llvm.call @g () : llvm.func <llvm.void () variadic = false>;\n{NA_MC}            llvm.return\n"
        );
        assert!(!na_forward(&body, true, 8, true));
        // Under `panic=abort` the call cannot unwind: forwarded.
        assert!(na_forward_in(&body, true, 8, true, true));
    }

    /// A path from the writer that returns without reaching the copy: the
    /// caller would see `*p` written where it was not. Refuse.
    #[test]
    fn noalias_param_dst_return_between_refused() {
        let body = format!(
            "            llvm.store *tmp <- v;\n            llvm.cond_br if flag ^out() else ^c()\n          ^out():\n            llvm.return\n          ^c():\n{NA_MC}            llvm.return\n"
        );
        assert!(!na_forward(&body, true, 8, true));
    }

    /// `*p` read between the writer and the copy sees the old bytes;
    /// redirected, it would see the new ones. Refuse.
    #[test]
    fn noalias_param_dst_read_between_refused() {
        let body = format!(
            "            llvm.store *tmp <- v;\n            old = llvm.load p : builtin.integer i64;\n{NA_MC}            llvm.return\n"
        );
        assert!(!na_forward(&body, true, 8, true));
    }

    /// The `noalias` of an inlined callee's parameter (a clone-entry block
    /// argument, `region_noalias`) holds for the inlined body only: not a
    /// destination, even with an `st.noalias` entry claiming it.
    #[test]
    fn scoped_noalias_dst_refused() {
        let input = format!(
            "{NA_HEAD}            llvm.br ^clone(p)\n          ^clone(q: llvm.ptr (0)):\n            llvm.store *tmp <- v;\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (q, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n            llvm.return\n{NA_TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        let q = m.deref(ctx).get_operand(ctx, 0);
        st.noalias.insert(q, (8, true));
        st.region_noalias.insert(q, vec![0]);
        TEST_NOALIASDST.with(|c| c.set(Some(true)));
        let ok = try_forward(ctx, st, f, &mut None, &mut None, &[], m);
        TEST_NOALIASDST.with(|c| c.set(None));
        assert!(!ok);
    }

    // ---- `PLIRON_MEMCPYOPT_SIBARMS`: a 16-byte `tmp` written in pieces
    // (`tmp` = bytes 0..8, `tmp8` = bytes 8..16) by writers that do not
    // all dominate the copy.

    const SIB_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
            tmp8 = llvm.gep <builtin.integer i8> (tmp, eight)[OperandIdx(1)] : llvm.ptr (0);
            dst8 = llvm.gep <builtin.integer i8> (dst, eight)[OperandIdx(1)] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            w = llvm.constant <builtin.integer <9: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
    "#;
    const SIB_MC: &str = "            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n";

    /// Parse a `SIB_HEAD` body (16-byte allocas, constant GEP indices) and
    /// try the forward with `PLIRON_MEMCPYOPT_SIBARMS` on or off.
    fn sib_forward(body: &str, on: bool) -> bool {
        let input = format!("{SIB_HEAD}{body}            llvm.return\n        }}\n    }}\n");
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        for b in blocks(ctx, f) {
            for o in ops(ctx, b) {
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    st.allocas.insert(o.deref(ctx).get_result(ctx, 0), (16, 8));
                }
                if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                    st.consts.insert(o.deref(ctx).get_operand(ctx, 1), crate::state::ConstVal::Bits(8));
                }
            }
        }
        st.consts.insert(m.deref(ctx).get_operand(ctx, 2), crate::state::ConstVal::Bits(16));
        TEST_SIBARMS.with(|c| c.set(Some(on)));
        let ok = try_forward(ctx, st, f, &mut None, &mut None, &[], m);
        TEST_SIBARMS.with(|c| c.set(None));
        ok
    }

    /// `if c { tmp.a = 7 } else { tmp.a = 9 }; tmp.b = 7; dst = tmp`:
    /// every route into the copy covers both halves. Forwarded with the
    /// knob, refused without it (no single writer dominates). An arm that
    /// leaves `tmp.a` unwritten forwards too: on that route the copied
    /// bytes are the alloca's undef, and `dst`'s own bytes refine them.
    #[test]
    fn sibarms_partial_arms_forwarded() {
        let body = format!(
            "            llvm.cond_br if flag ^a() else ^b()\n          ^a():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^b():\n            llvm.store *tmp <- w;\n            llvm.br ^join()\n          ^join():\n            llvm.store *tmp8 <- v;\n{SIB_MC}"
        );
        assert!(sib_forward(&body, true));
        assert!(!sib_forward(&body, false));
        let undef_arm = format!(
            "            llvm.cond_br if flag ^a() else ^b()\n          ^a():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^b():\n            llvm.br ^join()\n          ^join():\n            llvm.store *tmp8 <- v;\n{SIB_MC}"
        );
        assert!(sib_forward(&undef_arm, true));
    }

    /// `tmp.a = 7` before the branch; the `else` arm writes `dst.a` and
    /// then only `tmp.b`. On that route `dst.a` must end up 7 (the entry
    /// writer, copied by `m`); rebased, the entry writer's 7 would land in
    /// `dst` before the arm's `dst` store overwrote it. The scan reaches
    /// that store with `tmp.a`'s bytes still uncovered: refuse. (Cutting
    /// the route at the first writer, as for full-range writers, would
    /// accept it.) With the arm writing `tmp.a` after its `dst` store the
    /// route is covered first, and the forward stands.
    #[test]
    fn sibarms_partial_arm_refused() {
        let arms = |b: &str| {
            format!(
                "            llvm.store *tmp <- v;\n            llvm.cond_br if flag ^a() else ^b()\n          ^a():\n            llvm.store *tmp <- w;\n            llvm.store *tmp8 <- w;\n            llvm.br ^join()\n          ^b():\n{b}            llvm.br ^join()\n          ^join():\n{SIB_MC}"
            )
        };
        let part = arms("            llvm.store *dst <- w;\n            llvm.store *tmp8 <- v;\n");
        assert!(!sib_forward(&part, true));
        let whole = arms("            llvm.store *dst <- w;\n            llvm.store *tmp <- v;\n            llvm.store *tmp8 <- v;\n");
        assert!(sib_forward(&whole, true));
    }

    /// A route that reads `dst` between a writer and the copy would see
    /// the writer's bytes early once they land in `dst`. Refuse.
    #[test]
    fn sibarms_dst_read_between_refused() {
        let body = format!(
            "            llvm.cond_br if flag ^a() else ^b()\n          ^a():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^b():\n            llvm.store *tmp <- w;\n            r = llvm.load dst : builtin.integer i64;\n            llvm.br ^join()\n          ^join():\n            llvm.store *tmp8 <- v;\n{SIB_MC}"
        );
        assert!(!sib_forward(&body, true));
    }

    /// The read in the window is of the half no writer on its route has
    /// written yet (`dst.b`, before `tmp.b`'s writer), but it is still
    /// between a writer (`tmp.a`) and the copy on the same route. Refuse.
    #[test]
    fn sibarms_dst_other_half_read_refused() {
        let body = format!(
            "            llvm.cond_br if flag ^a() else ^b()\n          ^a():\n            llvm.store *tmp <- v;\n            llvm.br ^join()\n          ^b():\n            llvm.store *tmp <- w;\n            llvm.br ^join()\n          ^join():\n            r = llvm.load dst8 : builtin.integer i64;\n            llvm.store *tmp8 <- v;\n{SIB_MC}"
        );
        assert!(!sib_forward(&body, true));
    }

    /// `PLIRON_SRCFWD_ALLOCA`: `tmp` filled by `memcpy(tmp, src, 8)` —
    /// the srcfwd temp/source direction, not `try_forward`'s. `body`
    /// goes inside `^loop` (HEAD's `dst` alloca is renamed `src`); runs
    /// `srcfwd_one` on `tmp` with the knob forced `on`.
    const SFMC: &str = "            m = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, src, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n";
    fn srcfwd_alloca_try(input: &str, on: bool) -> bool {
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, _m) = fixture(input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        // First alloca is `tmp` (entry order), the temp to forward.
        let tmp = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .map(|o| o.deref(ctx).get_result(ctx, 0))
            .unwrap();
        TEST_ALLOCA.with(|c| c.set(Some(on)));
        let ok = srcfwd_one(ctx, st, entry, f, tmp, &mut None, &mut None, &mut WalkMemo::default(), None, "");
        TEST_ALLOCA.with(|c| c.set(None));
        ok
    }

    /// `src`'s store sits before the fill-copy inside the loop: it is a
    /// write of the source reachable after the copy (the next
    /// iteration's), but every path from it to the read crosses a fill —
    /// the copy barrier clears it and `tmp`'s reads rebase onto `src`.
    /// Off by default: refused without `PLIRON_SRCFWD_ALLOCA`.
    #[test]
    fn srcfwd_alloca_loop_fill_forwarded() {
        let input = format!(
            "{HEAD}            llvm.store *src <- v;\n{SFMC}            r = llvm.load tmp : builtin.integer i64;\n{TAIL}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(srcfwd_alloca_try(&input, true));
        assert!(!srcfwd_alloca_try(&input, false));
    }

    /// The same shape with the source written *between* the copy and the
    /// read on the same iteration: no fill stands between them, the
    /// forwarded read would see the new bytes where the temp kept the
    /// old. Must refuse.
    #[test]
    fn srcfwd_alloca_write_between_refused() {
        let input = format!(
            "{HEAD}{SFMC}            llvm.store *src <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{TAIL}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(!srcfwd_alloca_try(&input, true));
    }

    /// `src` allocated inside the loop with `tmp` read in `entry`: the
    /// rebased read would use `src` on a path where it is not defined.
    /// Must refuse.
    #[test]
    fn srcfwd_alloca_non_dominating_refused() {
        // Drop `dst` from entry; `src`'s alloca sits inside `^loop`
        // instead, and `tmp` is read in `entry` — `src` cannot dominate
        // that use.
        let input = HEAD.replace("            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);\n", "            r = llvm.load tmp : builtin.integer i64;\n");
        assert_ne!(input, HEAD);
        let input = format!(
            "{input}            src = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);\n            llvm.store *src <- v;\n{SFMC}{TAIL}"
        );
        assert!(!srcfwd_alloca_try(&input, true));
    }

    const GROW_TAIL: &str = "        llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n            llvm.return\n        };\n          llvm.func @grow: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> []\n    }\n";

    /// The alloca-source shape with a direct `@grow(src)` call between
    /// the fill-copy and the temp read. `grow` is nocapture-certified at
    /// arg0; `mask` is its IPO writefx mask (`None` = no fact). With the
    /// writefx consumer on and bit0 clear the call is a read-only touch
    /// and the forwarding stands; every missing or dirty fact keeps the
    /// old conservative write and must refuse.
    fn srcfwd_wfx_try(mask: Option<u64>, on: bool, nocap: bool) -> bool {
        let input = format!(
            "{HEAD}{SFMC}            c = llvm.call @grow (src) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;\n            r = llvm.load tmp : builtin.integer i64;\n{GROW_TAIL}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, _m) = fixture(&input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        let tmp = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .map(|o| o.deref(ctx).get_result(ctx, 0))
            .unwrap();
        st.ident_to_sym.insert("grow".to_string(), "grow".to_string());
        if nocap {
            st.nocapture.insert("grow".to_string(), [0].into_iter().collect());
        }
        if let Some(mask) = mask {
            st.writefx.insert("grow".to_string(), mask);
        }
        TEST_ALLOCA.with(|c| c.set(Some(true)));
        TEST_WFX.with(|c| c.set(Some(on)));
        let ok = srcfwd_one(ctx, st, entry, f, tmp, &mut None, &mut None, &mut WalkMemo::default(), None, "");
        TEST_WFX.with(|c| c.set(None));
        TEST_ALLOCA.with(|c| c.set(None));
        ok
    }

    /// The grow_one pattern: a write-clean nocapture callee does not
    /// clobber the isolated alloca source. The negative controls are the
    /// soundness boundary — nocapture alone, writefx absent, or a dirty
    /// writefx bit all keep the call a write and refuse.
    #[test]
    fn srcfwd_writefx_clean_nocap_call_forwarded() {
        assert!(srcfwd_wfx_try(Some(0), true, true));
        assert!(!srcfwd_wfx_try(Some(0), false, true), "consumer off");
        assert!(!srcfwd_wfx_try(Some(1), true, true), "dirty bit");
        assert!(!srcfwd_wfx_try(None, true, true), "no writefx fact");
        assert!(!srcfwd_wfx_try(Some(0), true, false), "no nocapture fact");
    }

    /// `PLIRON_SRCFWD_BPSRC` fixture: `sv` is `^loop`'s param — `dst` on
    /// the `^a` route and on the backedge, `dst2` on `^b` — so `sv`
    /// names a different alloca's window per traversal. `BPM` is the
    /// `memcpy(tmp, sv, eight)` fill; `BPT` the loop's tail.
    const BPH: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst2 = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            flag = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
            llvm.cond_br if flag ^a() else ^b()
          ^a():
            llvm.br ^loop(dst)
          ^b():
            llvm.br ^loop(dst2)
          ^loop(sv: llvm.ptr (0)):
    "#;
    const BPM: &str = "            m = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, sv, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n";
    const BPT: &str = "        llvm.cond_br if flag ^loop(dst) else ^exit()\n          ^exit():\n            llvm.return\n        }\n    }\n";

    fn srcfwd_bpsrc_try(input: &str, on: bool) -> bool {
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, _m) = fixture(input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        // First alloca is `tmp` (entry order), the temp to forward.
        let tmp = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .map(|o| o.deref(ctx).get_result(ctx, 0))
            .unwrap();
        let prev_a = TEST_ALLOCA.with(|c| c.replace(Some(true)));
        let prev_b = TEST_BPSRC.with(|c| c.replace(Some(on)));
        let ok = srcfwd_one(ctx, st, entry, f, tmp, &mut None, &mut None, &mut WalkMemo::default(), None, "");
        TEST_BPSRC.with(|c| c.set(prev_b));
        TEST_ALLOCA.with(|c| c.set(prev_a));
        ok
    }

    /// `sv` carries `dst` or `dst2` by route; the fill is `^loop`'s head
    /// op, so every surviving use sees this traversal's window. The
    /// temp's uses rebase onto `sv` itself. Off by default.
    #[test]
    fn srcfwd_bpsrc_loop_carried_forwarded() {
        let input = format!("{BPH}{BPM}            r = llvm.load tmp : builtin.integer i64;\n{BPT}");
        assert!(srcfwd_bpsrc_try(&input, true));
        assert!(!srcfwd_bpsrc_try(&input, false));
    }

    /// The same loop with `tmp` read *before* the fill: that read holds
    /// the previous traversal's window (uninitialized on the first), and
    /// the rebase would hand it `sv`'s new one. Must refuse.
    #[test]
    fn srcfwd_bpsrc_unguarded_use_refused() {
        let input = format!("{BPH}            r = llvm.load tmp : builtin.integer i64;\n{BPM}{BPT}");
        assert!(!srcfwd_bpsrc_try(&input, true));
    }

    /// `sv` is still the loop param but the fill sits on one arm only:
    /// the `^use` route reaches the load having crossed no fill since
    /// `sv` moved. Must refuse.
    #[test]
    fn srcfwd_bpsrc_arm_unguarded_refused() {
        let input = format!(
            "{BPH}            llvm.cond_br if flag ^fill() else ^use()\n          ^fill():\n{BPM}            llvm.br ^join()\n          ^use():\n            r = llvm.load tmp : builtin.integer i64;\n            llvm.br ^join()\n          ^join():\n{BPT}"
        );
        assert!(!srcfwd_bpsrc_try(&input, true));
    }

    /// `tmp` read in `^a`, which `sv`'s block does not dominate: the
    /// rebase pointer isn't defined there. Must refuse.
    #[test]
    fn srcfwd_bpsrc_non_dominating_refused() {
        let input = format!("{BPH}{BPM}{BPT}").replace(
            "llvm.br ^loop(dst)",
            "r = llvm.load tmp : builtin.integer i64;\n            llvm.br ^loop(dst)",
        );
        assert!(!srcfwd_bpsrc_try(&input, true));
    }

    /// A write of `dst` — one of `sv`'s windows — between the fill and
    /// the read: the rebase would show the new bytes where the temp kept
    /// the old. Must refuse.
    #[test]
    fn srcfwd_bpsrc_write_between_refused() {
        let input = format!(
            "{BPH}{BPM}            llvm.store *dst <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{BPT}"
        );
        assert!(!srcfwd_bpsrc_try(&input, true));
    }

    // ---- `PLIRON_SRCFWD_WSTORE`: `store`s *into* the temp rebase onto
    // the source, write-side. `WEXIT` is a `^loop`-exit edge whose block
    // carries the store; `WRET` closes it and the function.

    const WEXIT: &str = "        llvm.cond_br if flag ^loop() else ^exit()\n          ^exit():\n";
    const WRET: &str = "            llvm.return\n        }\n    }\n";

    /// The `srcfwd_alloca` shape (`src` a local alloca) with the ALLOCA
    /// and WSTORE knobs forced.
    fn srcfwd_wstore_try(input: &str, on: bool) -> bool {
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, _m) = fixture(input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        let tmp = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .map(|o| o.deref(ctx).get_result(ctx, 0))
            .unwrap();
        TEST_ALLOCA.with(|c| c.set(Some(true)));
        TEST_WSTORE.with(|c| c.set(Some(on)));
        let ok = srcfwd_one(ctx, st, entry, f, tmp, &mut None, &mut None, &mut WalkMemo::default(), None, "");
        TEST_WSTORE.with(|c| c.set(None));
        TEST_ALLOCA.with(|c| c.set(None));
        ok
    }

    /// `tmp` filled in `^loop`; the store into `tmp` is in the exit
    /// block, so no fill can run after it and nothing reads `src` again —
    /// rebased it writes `src` directly. Off by default.
    #[test]
    fn srcfwd_wstore_after_loop_forwarded() {
        let input = format!(
            "{HEAD}{SFMC}{WEXIT}            llvm.store *tmp <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{WRET}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(srcfwd_wstore_try(&input, true));
        assert!(!srcfwd_wstore_try(&input, false));
    }

    /// Regression (Burn `OutputPlanner::output_kind`, `Option::unwrap_or`):
    /// on the `^some` arm (not reachable from the `^none` copy), a `wstore`
    /// writes `tmp`, then a store to `src` (constructing/dropping the unused
    /// default) overwrites `src` before joining into `^join` where `tmp` is
    /// read. Seeding `reached_after` from `copies` alone missed the `src`
    /// write on `^some`, rebasing `tmp -> src` so `store *src` clobbered
    /// `store *tmp` before `^join` read it. Must refuse.
    #[test]
    fn srcfwd_wstore_src_write_between_wstore_and_read_refused() {
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void (builtin.integer i1) variadic = false> [] {
          ^entry(flag: builtin.integer i1):
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            src = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            v_in = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
            v_def = llvm.constant <builtin.integer <3: i64>> : builtin.integer i64;
            llvm.cond_br if flag ^some() else ^none()
          ^some():
            llvm.store *tmp <- v_in;
            llvm.store *src <- v_def;
            llvm.br ^join()
          ^none():
            llvm.store *src <- v_def;
            m = llvm.call_intrinsic @"llvm.memcpy" (tmp, src, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
            llvm.br ^join()
          ^join():
            r = llvm.load tmp : builtin.integer i64;
            llvm.return
          }
        }
"#;
        assert!(!srcfwd_wstore_try(input, true), "src write between sibling-arm wstore and join read must refuse");
    }

    /// `src` read after the store: the rebased store landed its bytes on
    /// `src` early — the read would see them where the program kept them
    /// in the private temp. Must refuse.
    #[test]
    fn srcfwd_wstore_src_read_after_refused() {
        let input = format!(
            "{HEAD}{SFMC}{WEXIT}            llvm.store *tmp <- v;\n            r = llvm.load src : builtin.integer i64;\n{WRET}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(!srcfwd_wstore_try(&input, true));
    }

    /// ... but a write covering the stored range between the store and
    /// the read is what the read saw either way: forwarded.
    #[test]
    fn srcfwd_wstore_covering_write_forwarded() {
        let input = format!(
            "{HEAD}{SFMC}{WEXIT}            llvm.store *tmp <- v;\n            llvm.store *src <- v;\n            r = llvm.load src : builtin.integer i64;\n{WRET}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(srcfwd_wstore_try(&input, true));
    }

    /// The store into `tmp` sits inside the loop before the wrap edge:
    /// the next iteration's fill would restore `src`'s bytes — the
    /// erased copy cannot, so the rebased reads would keep the stored
    /// value. Must refuse.
    #[test]
    fn srcfwd_wstore_refill_refused() {
        let input = format!("{HEAD}{SFMC}            llvm.store *tmp <- v;\n{TAIL}")
            .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(!srcfwd_wstore_try(&input, true));
    }

    /// `src` written in the loop before the exit-edge store into `tmp`:
    /// the write reaches the store without crossing a fill — the rebased
    /// store would clobber it early. Must refuse.
    #[test]
    fn srcfwd_wstore_src_write_between_refused() {
        let input = format!(
            "{HEAD}{SFMC}            llvm.store *src <- v;\n{WEXIT}            llvm.store *tmp <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{WRET}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(!srcfwd_wstore_try(&input, true));
    }

    /// `tmp` as the *value* of a store: the pointer escapes — out of the
    /// transform's reach whatever the knob.
    #[test]
    fn srcfwd_wstore_stored_value_refused() {
        let input = format!(
            "{HEAD}{SFMC}{WEXIT}            llvm.store *src <- tmp;\n            r = llvm.load tmp : builtin.integer i64;\n{WRET}"
        )
        .replace("dst = llvm.alloca", "src = llvm.alloca");
        assert!(!srcfwd_wstore_try(&input, true));
    }

    /// `tmp` filled from a `noalias` entry param — caller-visible
    /// memory: a store into the temp would write it where the program
    /// touched only its private copy. Refuse even on a writable param.
    #[test]
    fn srcfwd_wstore_param_source_refused() {
        let input = format!(
            "{NA_HEAD}            llvm.br ^loop()\n          ^loop():\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, p, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{WEXIT}            llvm.store *tmp <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{WRET}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, _m) = fixture(&input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        let p = entry.deref(ctx).get_argument(ctx, 0);
        st.noalias.insert(p, (8, true));
        let tmp = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .map(|o| o.deref(ctx).get_result(ctx, 0))
            .unwrap();
        TEST_WSTORE.with(|c| c.set(Some(true)));
        let ok = srcfwd_one(ctx, st, entry, f, tmp, &mut None, &mut None, &mut WalkMemo::default(), None, "");
        TEST_WSTORE.with(|c| c.set(None));
        assert!(!ok);
    }

    /// `BPM` fill with the WSTORE knob on too — `srcfwd_bpsrc_try` plus
    /// the store branch.
    fn srcfwd_wbparam_try(input: &str, on: bool) -> bool {
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, _m) = fixture(input, st, ctx);
        let entry = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head().unwrap();
        let tmp = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .map(|o| o.deref(ctx).get_result(ctx, 0))
            .unwrap();
        let prev_a = TEST_ALLOCA.with(|c| c.replace(Some(true)));
        let prev_b = TEST_BPSRC.with(|c| c.replace(Some(true)));
        let prev_w = TEST_WSTORE.with(|c| c.replace(Some(on)));
        let ok = srcfwd_one(ctx, st, entry, f, tmp, &mut None, &mut None, &mut WalkMemo::default(), None, "");
        TEST_WSTORE.with(|c| c.set(prev_w));
        TEST_BPSRC.with(|c| c.set(prev_b));
        TEST_ALLOCA.with(|c| c.set(prev_a));
        ok
    }

    const WBPT: &str = "        llvm.cond_br if flag ^loop(dst) else ^exit()\n          ^exit():\n";

    /// The param-carried fill (`sv` names `dst`/`dst2` by route) with the
    /// store in the exit block: `sv` dominates it, the fill guards it,
    /// and no window is read after. Forwarded — the store lands on
    /// whichever window `sv` names that traversal.
    #[test]
    fn srcfwd_wbparam_store_forwarded() {
        let input = format!(
            "{BPH}{BPM}{WBPT}            llvm.store *tmp <- v;\n            r = llvm.load tmp : builtin.integer i64;\n{WRET}"
        );
        assert!(srcfwd_wbparam_try(&input, true));
        assert!(!srcfwd_wbparam_try(&input, false));
    }

    /// The same shape with `dst` — one of `sv`'s windows — read after
    /// the store: the rebase would show the stored bytes where the
    /// program kept the window's own. Must refuse.
    #[test]
    fn srcfwd_wbparam_window_read_after_refused() {
        let input = format!(
            "{BPH}{BPM}{WBPT}            llvm.store *tmp <- v;\n            r = llvm.load dst : builtin.integer i64;\n{WRET}"
        );
        assert!(!srcfwd_wbparam_try(&input, true));
    }

    const NOP_HEAD: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
            tmp = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
    "#;
    const NOP_TAIL: &str = "            llvm.return\n        }\n    }\n";

    /// `memcpy(tmp, tmp)` is a no-op: erased under
    /// `PLIRON_MEMCPYOPT_NOPCOPY`; off, the old "self-copy through the
    /// temp" refusal keeps it (returning `false`).
    #[test]
    fn selfcopy_erased() {
        let input = format!(
            "{NOP_HEAD}            m = llvm.call_intrinsic @\"llvm.memcpy\" (tmp, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{NOP_TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        TEST_NOPCOPY.with(|c| c.set(Some(true)));
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
        TEST_NOPCOPY.with(|c| c.set(None));
        assert!(st.intrinsics.get(m).is_none());

        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        TEST_NOPCOPY.with(|c| c.set(Some(false)));
        assert!(!try_forward(ctx, st, f, &mut None, &mut None, &[], m));
        TEST_NOPCOPY.with(|c| c.set(None));
        assert!(st.intrinsics.get(m).is_some());
    }

    /// The same through a GEP'd end: `memcpy(tmp+0, tmp)`.
    #[test]
    fn selfcopy_gep_erased() {
        let input = format!(
            "{NOP_HEAD}            tmp0 = llvm.gep <builtin.integer i8> (tmp, zero)[OperandIdx(1)] : llvm.ptr (0);\n            m = llvm.call_intrinsic @\"llvm.memcpy\" (tmp0, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{NOP_TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (f, m) = fixture(&input, st, ctx);
        let g = m.deref(ctx).get_operand(ctx, 0).defining_op().unwrap();
        st.consts
            .insert(g.deref(ctx).get_operand(ctx, 1), crate::state::ConstVal::Bits(0));
        TEST_NOPCOPY.with(|c| c.set(Some(true)));
        assert!(try_forward(ctx, st, f, &mut None, &mut None, &[], m));
        TEST_NOPCOPY.with(|c| c.set(None));
        assert!(st.intrinsics.get(m).is_none());
    }

    /// `memcpy(dst, tmp)` with distinct ends is untouched by the gate.
    #[test]
    fn nonselfcopy_kept() {
        let input = format!(
            "{NOP_HEAD}            m = llvm.call_intrinsic @\"llvm.memcpy\" (dst, tmp, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;\n{NOP_TAIL}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (_f, m) = fixture(&input, st, ctx);
        TEST_NOPCOPY.with(|c| c.set(Some(true)));
        assert!(!kill_nopcopy(ctx, st, m));
        TEST_NOPCOPY.with(|c| c.set(None));
        assert!(st.intrinsics.get(m).is_some());
    }
}

/// `PLIRON_MEMCPYOPT_SRCFWD=1`: a temporary that only a copy of an
/// unaliased parameter's bytes writes reads the parameter instead.
///
/// ```text
/// t = alloca n;  memcpy(t, s + off, n);  ... load (t + k) ...
/// ```
///
/// becomes `load (s + off + k)` and the copy and `t` go. `s` is an entry
/// param rustc marks `noalias` (a by-value aggregate passed by pointer, a
/// `&mut`, a frozen `&T`) with at least `off + n` dereferenceable bytes,
/// whose address never leaves the function's view ([`home_users`], drop
/// glue counted as a write): only the function's own ops can change its
/// bytes. `t` is an alloca of exactly `n` bytes whose every use, through
/// GEPs, is a load, the source of a `memcpy`/`memmove`, a lifetime marker,
/// or the destination of such a copy from the same `(s, off)` — plus,
/// under `PLIRON_SRCFWD_WSTORE` (opt-in), a `store` *into* `t`, whose write
/// the rebase lands on `s` directly (`srcfwd_wstore` spells out the
/// write-side checks). Sound when
/// no op that may write `s`'s `[off, off + n)` lies on a path from a copy
/// to a read of `t` (one forward walk from the copies, one from the writes
/// they reach); a read no copy reaches read uninitialized bytes, and the
/// parameter's are a refinement of them.
///
/// lol_html's `SelectorMatchingVm::exec_without_attrs(ctx)` moved its
/// 152-byte `ExecutionCtx` into a local on every path and the 144-byte
/// `stack_item` out of that local again (`into_owned`): two `memcpy` calls
/// per element, plus one in each bailout path.
pub fn run_srcfwd(ctx: &mut Context, st: &mut State) {
    if !TEST_SRCFWD
        .with(|c| c.get())
        .unwrap_or_else(|| pliron_cfg::env_is("PLIRON_MEMCPYOPT_SRCFWD", "1"))
    {
        return;
    }
    let mut n = 0;
    let trace = pliron_cfg::tracing_on();
    let funcs: Vec<_> = st.funcs.iter().map(|(name, f)| (f.op, trace.then(|| name.clone()))).collect();
    for (f, name) in funcs {
        if !opt_body(ctx, st, f) {
            continue;
        }
        let Some(entry) = f.deref(ctx).get_region(ctx, 0).deref(ctx).get_head() else {
            continue;
        };
        let bname = crate::bisect_name(st, f);
        let mut inc_slot: Option<IncMap> = None;
        let mut dom_slot: Option<Dom> = None;
        let mut memo = WalkMemo::new();
        // Rounds: a temp copied from a rewritten temp is a candidate next.
        for _ in 0..4 {
            // The scan below may erase self-copies.
            memo.clear();
            let mut cands: Vec<Value> = Vec::new();
            let mut seen: FxHashSet<Value> = FxHashSet::default();
            for b in crate::inline::blocks(ctx, f) {
                for op in crate::inline::ops(ctx, b) {
                    if !matches!(st.intrinsics.get(op).map(|s| s.as_str()), Some("llvm.memcpy" | "llvm.memmove")) {
                        continue;
                    }
                    // `phisimp` binding a copy's block-param end to its
                    // other end leaves `memcpy(a, a)` — dead, and a
                    // self-copy keeps the alloca out of sroa.
                    if nopcopy() && kill_nopcopy(ctx, st, op) {
                        n += 1;
                        continue;
                    }
                    let t = op.deref(ctx).get_operand(ctx, 0);
                    if !t.defining_op().is_some_and(|a| Operation::is_op::<AllocaOp>(a, ctx)) {
                        continue;
                    }
                    let sv = op.deref(ctx).get_operand(ctx, 1);
                    let resolves = src_base(ctx, st, entry, inc_of(ctx, f, &mut inc_slot), sv).is_some()
                        || (srcfwd_bpsrc()
                            && base_offsets(ctx, st, inc_of(ctx, f, &mut inc_slot), sv).is_some());
                    if !resolves {
                        if trace {
                            let kind = match alloca_bases(ctx, st, inc_of(ctx, f, &mut inc_slot), sv) {
                                Some(bs) => format!("src merges {} allocas", bs.len()),
                                None if sv.defining_op().is_none() => "src block-param/other value".to_string(),
                                None => format!("src is {}", sv.defining_op().map(|d| Operation::get_opid(d, ctx).to_string()).unwrap_or_default()),
                            };
                            tracing::debug!(target: "pliron::memcpyopt", "srcfwd: {kind} ({})", name.as_deref().unwrap_or(""));
                        }
                        continue;
                    }
                    if seen.insert(t) {
                        cands.push(t);
                    }
                }
            }
            let mut did = 0;
            for t in cands {
                if srcfwd_one(ctx, st, entry, f, t, &mut inc_slot, &mut dom_slot, &mut memo, name.as_deref(), &bname) {
                    memo.clear();
                    did += 1;
                }
            }
            n += did;
            if did == 0 {
                break;
            }
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO) {
        tracing::info!(target: "pliron::stats", "srcfwd {}: {n} temporaries read from their source", st.cgu)
    }
}

/// `v` as `(param, offset)`: constant GEPs down to an entry param of
/// `entry` that rustc marks `noalias`.
fn param_base(ctx: &Context, st: &State, entry: Ptr<BasicBlock>, v: Value) -> Option<(Value, u64)> {
    let mut v = v;
    let mut off = 0u64;
    for _ in 0..16 {
        match v.defining_op() {
            Some(g) if Operation::is_op::<GetElementPtrOp>(g, ctx) => {
                let o = gep_offset(ctx, st, g)?;
                off = u64::try_from(off as i64 + o).ok()?;
                v = g.deref(ctx).get_operand(ctx, 0);
            }
            Some(_) => return None,
            None => {
                if v.defining_block() != Some(entry) {
                    return None;
                }
                st.noalias.get(v)?;
                return Some((v, off));
            }
        }
    }
    None
}

/// `PLIRON_SRCFWD_ALLOCA=1`: a temp's fill-copy may also read out of a
/// local alloca — `memcpy(t, slot+k, n)` forwards `t`'s bounded reads
/// (`load`s, copy sources, drop glue) onto `slot+k`. rustc's MIR
/// temp→temp chains (`next()`'s out slot copied to the `match` scrutinee
/// copied to a closure argument, each a full memcpy) fold to reads of the
/// first slot. The source alloca's def must dominate the temp's so the
/// rebased pointers stay defined on every use, and the reachability
/// conflict check treats `copies` as barriers — a refill of the source on
/// a later loop iteration hides behind that iteration's copy, only a
/// write that reaches a read without crossing a fill is a conflict.
fn srcfwd_alloca() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_ALLOCA", "1"));
    TEST_ALLOCA.with(|c| c.get()).unwrap_or(*ON)
}

thread_local! {
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_ALLOCA: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `PLIRON_SRCFWD_BPSRC=1` (opt-in): a temp's fill-copy may also read
/// through a block parameter — `memcpy(t, sv, n)` where `sv` is a param
/// (or a GEP of one) whose incoming edges resolve to more than one
/// constant `(alloca, offset)` window, or to a window `alloca_base`
/// could not pin to a single base+offset (`alloca_bases`'s union: the
/// html census's "src merges 1 allocas", ~1550 candidate copies vs ~60
/// accepted temps, 2026-11-19). `sv` itself is the rebase pointer — the
/// param already names the window the copy read — but it is an SSA name
/// for a *different* window on each traversal of its block, so besides
/// `alloca_base`'s per-edge bounds the transform needs two extra checks
/// `srcfwd_one` spells out: `sv`'s def must dominate every surviving
/// temp use, and every such use must be reached from that def only by
/// crossing a fill (an unfilled temp holds an older window's bytes where
/// the rebase would hand it the newer one).
fn srcfwd_bpsrc() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_BPSRC", "1"));
    TEST_BPSRC.with(|c| c.get()).unwrap_or(*ON)
}

thread_local! {
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_BPSRC: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `PLIRON_SRCFWD_WSTORE=1` (opt-in): a temp's uses may also include
/// `store`s *into* the temp — the store's address operand is a
/// temp-rooted pointer (`store`'s operands are `[value, ptr]`). The
/// rebase lands the write on the source window directly, so the temp's
/// private copy of those bytes never exists: sound only when no fill
/// can run after the store (the erased copy's "restore the source
/// bytes" would be lost) and no read of the source's stored range can
/// observe the new bytes early — `srcfwd_one`'s write-side checks. A
/// param source is caller-visible memory, so a store into its temp is
/// refused outright; a store use where the temp is the *value* operand
/// (`store dst <- t`) is the pointer escaping and stays a refusal.
fn srcfwd_wstore() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_WSTORE", "1"));
    TEST_WSTORE.with(|c| c.get()).unwrap_or(*ON)
}

thread_local! {
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_WSTORE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `PLIRON_SRCFWD_WFX=1` (opt-in): a call position that is both
/// nocapture-certified and writefx-clean reads the source but does not
/// write it for `srcfwd`'s conflict walk. `PLIRON_WRITEFX=1`, the
/// feature-wide gate, enables the consumer too; `PLIRON_SRCFWD_WFX=0`
/// keeps it off under that gate. The writefx half is meaningless without
/// the nocapture half and vice versa here: nocapture keeps the object's
/// address out of memory (so no depth-1 write can find it), and writefx
/// covers the depth-0 writes that remain possible.
fn srcfwd_writefx() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        crate::env_is("PLIRON_SRCFWD_WFX", "1") || crate::env_is("PLIRON_WRITEFX", "1")
    });
    static OFF: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_WFX", "0"));
    if *OFF {
        return false;
    }
    TEST_WFX.with(|c| c.get()).unwrap_or(*ON)
}

thread_local! {
    /// `Some(on)` overrides `PLIRON_MEMCPYOPT_SRCFWD` on this thread (tests).
    static TEST_SRCFWD: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides `PLIRON_SRCFWD_RANGES` on this thread (tests).
    static TEST_RANGES: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides `PLIRON_SRCFWD_CALLARG` on this thread (tests).
    static TEST_CALLARG: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_WFX: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides `PLIRON_SRCFWD_PHITOUCH` on this thread (tests).
    static TEST_PHITOUCH: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn srcfwd_callarg() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_CALLARG", "1"));
    TEST_CALLARG.with(|c| c.get()).unwrap_or(*ON)
}

/// `PLIRON_SRCFWD_PHITOUCH=1` (opt-in): `src_touches` follows `succ_param`
/// (branch block arguments) and `SelectOp` pointer arms instead of treating
/// SSA pointer joins as address escapes (`captured = true`).
fn srcfwd_phitouch() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_PHITOUCH", "1"));
    TEST_PHITOUCH.with(|c| c.get()).unwrap_or(*ON)
}

/// Override `PLIRON_SRCFWD_BPSRC` and `PLIRON_SRCFWD_PHITOUCH` on the current thread for `f` (tests).
pub fn with_srcfwd_phi_for_test<T>(bpsrc: bool, phitouch: bool, f: impl FnOnce() -> T) -> T {
    struct Reset {
        bp: Option<bool>,
        pt: Option<bool>,
    }
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_BPSRC.with(|c| c.set(self.bp));
            TEST_PHITOUCH.with(|c| c.set(self.pt));
        }
    }
    let _g = Reset {
        bp: TEST_BPSRC.with(|c| c.replace(Some(bpsrc))),
        pt: TEST_PHITOUCH.with(|c| c.replace(Some(phitouch))),
    };
    f()
}

/// Override `run_srcfwd` sub-knobs on the current thread for `f` (tests).
pub fn with_srcfwd_opts_for_test<T>(
    alloca: bool,
    wstore: bool,
    wfx: bool,
    ranges: bool,
    callarg: bool,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset {
        sf: Option<bool>,
        al: Option<bool>,
        ws: Option<bool>,
        wf: Option<bool>,
        rg: Option<bool>,
        ca: Option<bool>,
    }
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SRCFWD.with(|c| c.set(self.sf));
            TEST_ALLOCA.with(|c| c.set(self.al));
            TEST_WSTORE.with(|c| c.set(self.ws));
            TEST_WFX.with(|c| c.set(self.wf));
            TEST_RANGES.with(|c| c.set(self.rg));
            TEST_CALLARG.with(|c| c.set(self.ca));
        }
    }
    let _g = Reset {
        sf: TEST_SRCFWD.with(|c| c.replace(Some(true))),
        al: TEST_ALLOCA.with(|c| c.replace(Some(alloca))),
        ws: TEST_WSTORE.with(|c| c.replace(Some(wstore))),
        wf: TEST_WFX.with(|c| c.replace(Some(wfx))),
        rg: TEST_RANGES.with(|c| c.replace(Some(ranges))),
        ca: TEST_CALLARG.with(|c| c.replace(Some(callarg))),
    };
    f()
}

/// `v` as the set of constant `(alloca, byte-offset)` windows it may
/// point at: `alloca_bases`'s union walk with the offsets kept — constant
/// GEPs down to an `st.allocas` alloca, block parameters resolved per
/// incoming edge. `None` when any edge is opaque (a non-constant GEP, a
/// load, a callee operand, an entry param — `src_base`'s param case owns
/// those), a cycle bites, or more than 16 windows meet.
fn base_offsets(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    v: Value,
) -> Option<FxHashSet<(Value, u64)>> {
    let mut memo: FxHashMap<Value, Option<FxHashSet<(Value, u64)>>> = FxHashMap::default();
    let mut on = FxHashSet::default();
    base_offsets_d(ctx, st, inc, v, &mut memo, &mut on).filter(|s| s.len() <= 16)
}

fn base_offsets_d(
    ctx: &Context,
    st: &State,
    inc: Option<&IncMap>,
    mut v: Value,
    memo: &mut FxHashMap<Value, Option<FxHashSet<(Value, u64)>>>,
    on: &mut FxHashSet<Value>,
) -> Option<FxHashSet<(Value, u64)>> {
    let mut off: i64 = 0;
    for _ in 0..16 {
        if let Some(d) = v.defining_op() {
            if Operation::is_op::<AllocaOp>(d, ctx) {
                return (st.allocas.contains(v) && off >= 0)
                    .then(|| [(v, off as u64)].into_iter().collect());
            }
            if !Operation::is_op::<GetElementPtrOp>(d, ctx) {
                return None;
            }
            off = off.checked_add(gep_offset(ctx, st, d)?)?;
            v = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        let res = if let Some(r) = memo.get(&v) {
            r.clone()
        } else if on.insert(v) {
            let mut acc: Option<FxHashSet<(Value, u64)>> = Some(FxHashSet::default());
            if let Some(edges) = inc.and_then(|m| m.get(&v)).filter(|e| !e.is_empty()) {
                for &(t, si, k) in edges {
                    let Some(iv) = inc_value(ctx, t, si, k)
                        .and_then(|iv| base_offsets_d(ctx, st, inc, iv, memo, on))
                    else {
                        acc = None;
                        break;
                    };
                    let a = acc.as_mut().unwrap();
                    a.extend(iv);
                    if a.len() > 16 {
                        acc = None;
                        break;
                    }
                }
            } else {
                acc = None;
            }
            on.remove(&v);
            memo.insert(v, acc.clone());
            acc
        } else {
            None
        };
        // The GEPs above the param shift every edge's window.
        return res.and_then(|rs| {
            rs.iter()
                .map(|&(b, o)| {
                    (off >= 0)
                        .then(|| o.checked_add(off as u64))
                        .flatten()
                        .map(|o| (b, o))
                })
                .collect()
        });
    }
    None
}

/// `v` as `(base, byte offset, is_alloca)`: constant GEPs (and, for the
/// alloca case, block parameters) down to an entry `noalias` param — the
/// original `srcfwd_one` source — or, under `PLIRON_SRCFWD_ALLOCA`, a
/// local alloca.
fn src_base(
    ctx: &Context,
    st: &State,
    entry: Ptr<BasicBlock>,
    inc: Option<&IncMap>,
    v: Value,
) -> Option<(Value, u64, bool)> {
    if let Some((p, off)) = param_base(ctx, st, entry, v) {
        return Some((p, off, false));
    }
    if srcfwd_alloca() {
        if let Some((a, off)) = alloca_base(ctx, st, inc, v) {
            return Some((a, off, true));
        }
    }
    None
}

macro_rules! sfno {
    ($name:expr, $($t:tt)*) => {{
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::memcpyopt", "srcfwd: {} ({})", format!($($t)*), $name.unwrap_or(""));
        }
        return false;
    }};
}

/// Ops of `targets` that run after one of `starts` on some path (invoke
/// unwind edges included); `None` when the walk runs out of budget. An op
/// in `barriers` ends the walk along its path: nothing past it counts —
/// `srcfwd_one` passes the temp's fill-copies so a source write separated
/// from a read by a re-fill (the next iteration's copy, say) is not a
/// conflict.
fn reached_after(
    ctx: &Context,
    st: &State,
    starts: &[Ptr<Operation>],
    targets: &FxHashSet<Ptr<Operation>>,
    barriers: Option<&FxHashSet<Ptr<Operation>>>,
) -> Option<FxHashSet<Ptr<Operation>>> {
    const MAX_OPS: usize = 1 << 16;
    let mut out = FxHashSet::default();
    let mut seen = 0usize;
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut work: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> = Vec::new();
    for &s in starts {
        let b = s.deref(ctx).get_parent_block()?;
        work.push((b, s.get_next(ctx)));
        if let Some(&(pad, _)) = st.invokes.get(s) {
            work.push((pad, None));
        }
    }
    while let Some((b, from)) = work.pop() {
        if from.is_none() && !visited.insert(b) {
            continue;
        }
        let mut cur = match from {
            Some(op) => Some(op),
            None => b.deref(ctx).get_head(),
        };
        let mut last = None;
        let mut stopped = false;
        let binv = st.invokes.may_be_in(ctx, b);
        while let Some(op) = cur {
            seen += 1;
            if seen > MAX_OPS {
                return None;
            }
            last = Some(op);
            if targets.contains(&op) {
                out.insert(op);
            }
            if barriers.is_some_and(|bs| bs.contains(&op)) {
                stopped = true;
                break;
            }
            if binv && let Some(&(pad, _)) = st.invokes.get(op) {
                work.push((pad, None));
            }
            cur = op.get_next(ctx);
        }
        if !stopped {
            if let Some(t) = last {
                for s in t.deref(ctx).successors(ctx) {
                    work.push((s, None));
                }
            }
        }
    }
    Some(out)
}

/// A fill-copy's resolved source: what the temp's uses rebase onto.
/// Param and Alloca name a *fixed* base — the rebase pointer is freshly
/// built (`gep(base, off)`), so only the base's bytes can drift between a
/// fill and a use. `BParam` names the copy's own source operand — a
/// pointer that is itself a different window on each traversal of its
/// block, which carries the two extra checks below.
enum Src {
    /// An entry `noalias` param at a byte offset — the original source.
    Param(Value, u64),
    /// A local alloca at a byte offset (`PLIRON_SRCFWD_ALLOCA`).
    Alloca(Value, u64),
    /// The fill-copy's source operand and the `(alloca, offset)` windows
    /// its incoming edges resolve to (`PLIRON_SRCFWD_BPSRC`).
    BParam(Value, FxHashSet<(Value, u64)>),
}

/// Two fill-copies read the same source bytes: the same base window for
/// the fixed bases, the same operand value for a param-carried one —
/// different operands may carry different windows even with equal edge
/// sets.
fn same_src(a: &Src, b: &Src) -> bool {
    match (a, b) {
        (Src::Param(x, o), Src::Param(y, p)) | (Src::Alloca(x, o), Src::Alloca(y, p)) => {
            x == y && o == p
        }
        (Src::BParam(x, _), Src::BParam(y, _)) => x == y,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn srcfwd_one(
    ctx: &mut Context,
    st: &mut State,
    entry: Ptr<BasicBlock>,
    f: Ptr<Operation>,
    t: Value,
    inc_slot: &mut Option<IncMap>,
    dom_slot: &mut Option<Dom>,
    memo: &mut WalkMemo,
    name: Option<&str>,
    bname: &str,
) -> bool {
    let Some(t_op) = t.defining_op() else { return false };
    let Some(&(n, _)) = st.allocas.get(t) else { return false };
    if n == 0 {
        return false;
    }
    // `t`'s cone: copies into it, reads of it, markers.
    let mut copies: Vec<Ptr<Operation>> = Vec::new();
    let mut readers: Vec<Ptr<Operation>> = Vec::new();
    let mut markers: Vec<Ptr<Operation>> = Vec::new();
    let mut drops: Vec<Ptr<Operation>> = Vec::new();
    // `PLIRON_SRCFWD_WSTORE`: stores into the temp — (op, byte offset in
    // the temp, stored size).
    let mut wstores: Vec<(Ptr<Operation>, u64, u64)> = Vec::new();
    // `PLIRON_SRCFWD_CALLARG`: bounded read-only call arguments rooted at
    // `t` — (op, byte offset in temp, required align, byval_ro, strong_ro).
    let mut call_reads: Vec<(Ptr<Operation>, u64, u64, bool, bool)> = Vec::new();
    let mut src: Option<Src> = None;
    let mut work = vec![t];
    let mut cone: Vec<Ptr<Operation>> = Vec::new();
    let mut budget = 4096usize;
    while let Some(p) = work.pop() {
        for u in p.uses_iter(ctx) {
            budget = budget.saturating_sub(1);
            if budget == 0 {
                sfno!(name, "budget");
            }
            let op = u.user_op();
            cone.push(op);
            let i = u.find_index(ctx);
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if i != 0 {
                    sfno!(name, "temp as a gep index");
                }
                work.push(op.deref(ctx).get_result(ctx, 0));
            } else if Operation::is_op::<LoadOp>(op, ctx) {
                if st.volatile.contains(op) {
                    sfno!(name, "volatile read");
                }
                readers.push(op);
            } else if let Some(nm) = st.intrinsics.get(op).map(|s| s.as_str()) {
                match nm {
                    "llvm.lifetime.start" | "llvm.lifetime.end" => markers.push(op),
                    "llvm.memcpy" | "llvm.memmove" if i == 1 && !st.volatile.contains(op) => readers.push(op),
                    "llvm.memcpy" | "llvm.memmove" if i == 0 && p == t && !st.volatile.contains(op) && !st.invokes.contains(op) => {
                        let len = const_int(ctx, st, op.deref(ctx).get_operand(ctx, 2)).and_then(|x| u64::try_from(x).ok());
                        if len != Some(n) {
                            sfno!(name, "partial copy into the temp");
                        }
                        let sv = op.deref(ctx).get_operand(ctx, 1);
                        let b = src_base(ctx, st, entry, inc_of(ctx, f, inc_slot), sv)
                            .map(|(s, o, isa)| if isa { Src::Alloca(s, o) } else { Src::Param(s, o) })
                            .or_else(|| {
                                // `PLIRON_SRCFWD_BPSRC`: a param-carried
                                // source — the operand value is the rebase
                                // pointer, its edges give the windows.
                                (srcfwd_alloca() && srcfwd_bpsrc())
                                    .then(|| base_offsets(ctx, st, inc_of(ctx, f, inc_slot), sv))
                                    .flatten()
                                    .map(|edges| Src::BParam(sv, edges))
                            });
                        let Some(b) = b else {
                            sfno!(name, "copy from something else");
                        };
                        if src.as_ref().is_some_and(|s| !same_src(s, &b)) {
                            sfno!(name, "copies from two sources");
                        }
                        src = Some(b);
                        copies.push(op);
                    }
                    _ => sfno!(name, "temp in {nm}"),
                }
            } else if Operation::get_op::<CallOp>(op, ctx).is_some_and(|c| c.get_attr_llvm_call_callee(ctx).is_some())
                && st
                    .calls
                    .get(op)
                    .and_then(|c| c.callee.as_deref())
                    .is_some_and(|c| c.contains("4core3ptr9drop_glue") || c.contains("13drop_in_place"))
            {
                // Drop glue on the temp or a field of it (an unwind path
                // dropping a value moved into it): it reads the bytes and,
                // rebased, may write the param's.
                drops.push(op);
            } else if Operation::is_op::<StoreOp>(op, ctx) {
                // `store`'s operands are `[value, ptr]`: `i == 1` is a
                // write into the temp's slot — `PLIRON_SRCFWD_WSTORE`
                // rebases it onto the source (`srcfwd_wstore`). `i == 0`
                // stores the temp pointer itself: escape.
                if i != 1 {
                    sfno!(name, "temp in llvm.store as value");
                }
                if st.volatile.contains(op) {
                    sfno!(name, "temp in llvm.store as address (volatile)");
                }
                let Some(k) = temp_off(ctx, st, t, p) else {
                    sfno!(name, "temp in llvm.store as address (non-const off)");
                };
                if !srcfwd_wstore() {
                    sfno!(name, "temp in llvm.store as address");
                }
                let sz = size_align(ctx, op.deref(ctx).get_operand(ctx, 0).get_type(ctx)).0;
                if k < 0 || (k as u64).checked_add(sz).is_none_or(|e| e > n) {
                    sfno!(name, "store into the temp past the copied window");
                }
                wstores.push((op, k as u64, sz));
            } else if srcfwd_callarg()
                && let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                && let Some(info) = st.calls.get(op)
            {
                let direct = c.get_attr_llvm_call_callee(ctx).is_some();
                if info.bb || (!direct && i == 0) {
                    sfno!(name, "temp in barrier or indirect callee operand");
                }
                let ai = i - usize::from(!direct);
                let Some(k) = temp_off(ctx, st, t, p).filter(|&k| k >= 0) else {
                    sfno!(name, "temp in call at negative or non-const offset");
                };
                let Some(&(ext_sz, ext_align)) =
                    info.arg_extent.as_ref().and_then(|e| e.get(ai))
                else {
                    sfno!(name, "temp in call without arg_extent");
                };
                if ext_sz == 0 || (k as u64).checked_add(ext_sz).is_none_or(|e| e > n) {
                    sfno!(name, "temp in call past copied window");
                }
                let direct_sym = c
                    .get_attr_llvm_call_callee(ctx)
                    .and_then(|id| st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())));
                let const_callees = (!direct)
                    .then(|| op.deref(ctx).get_operand(ctx, 0))
                    .and_then(|cv| crate::helpers::const_callees(ctx, st, cv));
                let nocap = info
                    .nocap
                    .as_ref()
                    .is_some_and(|nc| nc.get(ai) == Some(&true))
                    || direct_sym
                        .and_then(|sym| st.nocapture.get(sym))
                        .is_some_and(|s| s.contains(&(ai as u32)))
                    || const_callees.as_ref().is_some_and(|cs| {
                        cs.iter().all(|sym| {
                            st.nocapture
                                .get(sym)
                                .is_some_and(|s| s.contains(&(ai as u32)))
                        })
                    });
                if !nocap {
                    sfno!(name, "temp in capturing call arg");
                }
                let byval_ro = info
                    .arg_byval_ro
                    .as_ref()
                    .is_some_and(|r| r.get(ai) == Some(&true));
                let invoke = st.invokes.contains(op);
                let nw_ok = |sym: &String| {
                    st.nowrite
                        .get(sym)
                        .is_some_and(|&strict| strict || !invoke)
                };
                let strong_ro = byval_ro
                    || info
                        .arg_ro
                        .as_ref()
                        .is_some_and(|r| r.get(ai) == Some(&true))
                    || direct_sym.is_some_and(nw_ok)
                    || const_callees
                        .as_ref()
                        .is_some_and(|cs| cs.iter().all(nw_ok));
                let wfx_clean = |sym: &String| {
                    ai < 64 && st.writefx.get(sym).is_some_and(|m| m & (1u64 << ai) == 0)
                };
                let wfx_ro = srcfwd_writefx()
                    && (direct_sym.is_some_and(wfx_clean)
                        || const_callees
                            .as_ref()
                            .is_some_and(|cs| cs.iter().all(wfx_clean)));
                if !strong_ro && !wfx_ro {
                    sfno!(name, "temp in mutating call arg");
                }
                if !readers.contains(&op) {
                    readers.push(op);
                }
                call_reads.push((op, k as u64, ext_align.max(1), byval_ro, strong_ro));
            } else {
                // Census (temporary): for a call-arg use, log the facts a
                // `PLIRON_SRCFWD_CALLARG` rule would need — arg index, the
                // call-site `nocap`/`arg_ro`/`arg_extent`, and the callee's
                // `nocapture`/`nowrite` summaries.
                if pliron_cfg::tracing_on()
                    && Operation::get_op::<CallOp>(op, ctx).is_some()
                    && let Some(info) = st.calls.get(op)
                {
                    let direct = Operation::get_op::<CallOp>(op, ctx).unwrap().get_attr_llvm_call_callee(ctx).is_some();
                    let ai = i.wrapping_sub(usize::from(!direct));
                    let sym = info.callee.as_deref();
                    tracing::debug!(target: "pliron::memcpyopt",
                        "srcfwd: temp in {} {:?} ai={ai} nocap={:?} ro={:?} ext={:?} sum_nc={} nowrite={:?} ({})",
                        Operation::get_opid(op, ctx), sym,
                        info.nocap.as_ref().and_then(|n| n.get(ai)),
                        info.arg_ro.as_ref().and_then(|r| r.get(ai)),
                        info.arg_extent.as_ref().and_then(|e| e.get(ai)),
                        sym.and_then(|s| st.nocapture.get(s)).map(|s| s.contains(&(ai as u32))).unwrap_or(false),
                        sym.and_then(|s| st.nowrite.get(s)),
                        name.unwrap_or(""));
                }
                sfno!(name, "temp in {} {:?}", Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.as_deref()));
            }
        }
    }
    let Some(src) = src else { return false };
    readers.extend_from_slice(&drops);
    if !wstores.is_empty() && matches!(src, Src::Param(..)) {
        // A store into the temp rebased onto an entry parameter writes
        // the caller's memory where the program only touched its local
        // copy — the difference survives the return. (The local sources
        // get the reachability checks below instead.)
        sfno!(name, "store into a temp copied from caller-visible memory");
    }
    // Where the rebased pointer's `gep(s, off)` is built: at the temp's
    // alloca for a parameter (its def dominates everything), right after
    // the source alloca's own def otherwise — `a_op` dominating `t_op`
    // would be enough but is needlessly narrow (same-block order), so
    // the check below is per cone op instead. A `BParam` source rebases
    // onto the operand itself (`ptr_plus` at offset 0 returns it), so
    // `at` stays unused there.
    let mut at = t_op;
    let (deref, writable) = match &src {
        Src::Alloca(s, _) => {
            // Alloca source (`PLIRON_SRCFWD_ALLOCA`): the slot's own size
            // is the dereferenceable bound and it is always writable.
            // `s`'s def must dominate every op that used a `t`-rooted
            // pointer — the reads rebase onto `s + off`, so `s` has to be
            // defined wherever they were — and the source can't be the
            // temp itself (a copy out of `t` into `t`).
            if *s == t {
                sfno!(name, "copy out of the temp itself");
            }
            let Some(&(sz, _)) = st.allocas.get(*s) else { return false };
            let Some(a_op) = s.defining_op() else { return false };
            if !cone.iter().all(|&o| op_dominates(ctx, st, dom_slot, f, a_op, o)) {
                sfno!(name, "source alloca does not dominate a temp use");
            }
            let Some(next) = a_op.get_next(ctx) else { return false };
            at = next;
            (sz, true)
        }
        Src::Param(s, _) => {
            let Some(&(deref, writable)) = st.noalias.get(*s) else { return false };
            (deref, writable)
        }
        Src::BParam(..) => (0, true),
    };
    if !drops.is_empty() && !writable {
        sfno!(name, "drop of a temp copied from read-only memory");
    }
    match &src {
        Src::Param(_, off) | Src::Alloca(_, off) => {
            if off.checked_add(n).is_none_or(|e| e > deref) {
                sfno!(name, "source range past dereferenceable {deref}");
            }
        }
        Src::BParam(sv, edges) => {
            // Every edge's `[off, off + n)` must sit inside its alloca
            // (a `gep` of the temp's own slot is a copy out of it).
            for &(b, o) in edges {
                if b == t {
                    sfno!(name, "copy out of the temp itself");
                }
                let Some(&(sz, _)) = st.allocas.get(b) else { return false };
                if o.checked_add(n).is_none_or(|e| e > sz) {
                    sfno!(name, "source window past its base's {sz} bytes");
                }
            }
            // `sv` is the rebase pointer: its definition must dominate
            // every surviving temp use (the copies and markers are
            // erased, so they are exempt — their operands die with them).
            let cset: FxHashSet<Ptr<Operation>> = copies.iter().copied().collect();
            let surv: FxHashSet<Ptr<Operation>> = cone
                .iter()
                .copied()
                .filter(|o| !cset.contains(o) && !markers.contains(o))
                .collect();
            let ok = match sv.defining_op() {
                Some(d) => cone
                    .iter()
                    .all(|&o| !surv.contains(&o) || op_dominates(ctx, st, dom_slot, f, d, o)),
                None => {
                    let Some(db) = sv.defining_block() else { return false };
                    match dom_of(ctx, st, dom_slot, f) {
                        Some(d) => cone.iter().all(|&o| {
                            !surv.contains(&o)
                                || o.deref(ctx)
                                    .get_parent_block()
                                    .is_some_and(|ob| d.dominates(db, ob))
                        }),
                        None => false,
                    }
                }
            };
            if !ok {
                sfno!(name, "source value does not dominate a temp use");
            }
            // `sv` names a *different* window on every traversal of its
            // block: a temp use reached from `sv`'s def without crossing
            // a fill holds an older window's bytes, which the rebase
            // would swap for the newer pointer's. The fill copies are
            // the barriers — a use every path covers with a fill sees the
            // window this traversal's `sv` already names.
            let unguarded = match sv.defining_op() {
                Some(d) => reached_after(ctx, st, &[d], &surv, Some(&cset)),
                // A param is defined at its block's head; `sv`'s lifetime
                // starts before the head op, so the walk must cover the
                // whole block — a seed of the terminator has no next op,
                // which makes `reached_after` scan the block from its head
                // (the usual case has the fill AS the head op, and uses
                // past it are exactly the guarded ones).
                None => sv.defining_block().and_then(|db| {
                    let term = db.deref(ctx).get_terminator(ctx)?;
                    reached_after(ctx, st, &[term], &surv, Some(&cset))
                }),
            };
            match unguarded {
                Some(u) if u.is_empty() => {}
                Some(_) => sfno!(name, "a temp use is reached without a fill after the source moved"),
                None => sfno!(name, "walk budget"),
            }
        }
    }
    if !call_reads.is_empty() {
        match &src {
            Src::Param(..) => {
                // Entry parameters carry no alignment fact in `st.noalias`,
                // and a `&T` caller parameter could point at a static whose
                // address the callee compares (`core::ptr::eq`), whereas
                // `arg_byval_ro` (`PassMode::Indirect` by-value) has no
                // observable address identity in Rust.
                if !call_reads
                    .iter()
                    .all(|&(_op, _k, req_align, byval_ro, strong_ro)| {
                        byval_ro && strong_ro && req_align <= 1
                    })
                {
                    sfno!(name, "call arg on param source requires byval_ro and align 1");
                }
            }
            Src::Alloca(s, off) => {
                let Some(&(_, s_align)) = st.allocas.get(*s) else {
                    return false;
                };
                if !call_reads.iter().all(|&(_op, k, req_align, _, _)| {
                    s_align >= req_align && (*off + k) % req_align == 0
                }) {
                    sfno!(name, "source alloca under-aligned for call arg");
                }
            }
            Src::BParam(_, edges) => {
                for &(b, o) in edges {
                    let Some(&(_, b_align)) = st.allocas.get(b) else {
                        return false;
                    };
                    if !call_reads.iter().all(|&(_op, k, req_align, _, _)| {
                        b_align >= req_align && (o + k) % req_align == 0
                    }) {
                        sfno!(name, "source window under-aligned for call arg");
                    }
                }
            }
        }
    }
    let frozen = match &src {
        Src::Param(s, off) => {
            drops.is_empty() && st.frozen.get(*s).is_some_and(|&d| d >= off + n)
        }
        _ => false,
    };
    let mut src_touch_ops: Option<(FxHashSet<Ptr<Operation>>, bool)> = None;
    if !frozen {
        let (lo, hi) = match &src {
            Src::Param(_, off) | Src::Alloca(_, off) => (*off, *off + n),
            Src::BParam(..) => (0, n),
        };
        let (s, off) = match &src {
            Src::Param(s, off) | Src::Alloca(s, off) => (*s, *off),
            Src::BParam(..) => (t, 0), // unused on that path
        };
        let Some((users, captured)) = (match &src {
            Src::BParam(_, edges) => {
                // Union every edge base's touches over its `[o, o + n)` window,
                // walking through block params (`follow_phi = true`) while
                // preserving `captured` if any edge base's address escaped to
                // memory or a capturing call.
                let mut out: FxHashMap<Ptr<Operation>, Vec<Touch>> = FxHashMap::default();
                let mut cap_any = false;
                for &(b, o) in edges {
                    let sz = st.allocas.get(b).map(|x| x.0).unwrap_or(0);
                    let Some((t2, cap_b)) = src_touches(ctx, st, b, sz, true) else {
                        sfno!(name, "source walk budget");
                    };
                    cap_any |= cap_b;
                    let win_hi = o.saturating_add(n);
                    for (op, ts) in t2 {
                        let dst = out.entry(op).or_default();
                        for x in ts {
                            if x.lo < win_hi && o < x.hi {
                                dst.push(Touch {
                                    read: x.read,
                                    write: x.write,
                                    lo: x.lo.saturating_sub(o),
                                    hi: (x.hi - o).min(n),
                                    kill: false,
                                });
                            } else {
                                dst.push(Touch {
                                    read: x.read,
                                    write: x.write,
                                    lo: n,
                                    hi: n.saturating_add(1),
                                    kill: false,
                                });
                            }
                        }
                    }
                }
                Some((out, cap_any))
            }
            _ => src_touches(ctx, st, s, deref, srcfwd_phitouch()),
        }) else {
            sfno!(name, "source walk budget");
        };
        if readers.iter().any(|r| users.contains_key(r)) {
            sfno!(name, "a read of the temp also touches the source");
        }
        src_touch_ops = Some((users.keys().copied().collect(), captured));
        let mut writes: FxHashSet<Ptr<Operation>> = users
            .iter()
            .filter(|(_, ts)| ts.iter().any(|x| x.write && x.lo < hi && lo < x.hi))
            .map(|(&op, _)| op)
            .chain(drops.iter().copied())
            .collect();
        // A call may have kept the param's address: from then on any op
        // that may write memory other than an alloca's may write it.
        if captured {
            // If the source's address escaped, a `&T` call arg could compare
            // pointer equality against the escaped address, and `writefx`'s
            // depth-0 isolation proof no longer applies.
            if !call_reads
                .iter()
                .all(|&(_op, _k, _align, byval_ro, strong_ro)| byval_ro && strong_ro)
            {
                sfno!(name, "call arg on captured source requires byval_ro");
            }
            // A copy out of the temp into memory the param may share
            // would become an overlapping copy.
            if readers.iter().any(|&r| !drops.contains(&r) && may_write_nonlocal(ctx, st, r)) {
                sfno!(name, "a read of the temp copies into memory the source may share");
            }
            let f = entry.deref(ctx).get_parent_region().unwrap().deref(ctx).get_parent_op();
            if memo.on {
                let nl = memo.nonlocal.get_or_insert_with(|| {
                    crate::inline::blocks(ctx, f)
                        .into_iter()
                        .flat_map(|b| crate::inline::ops(ctx, b))
                        .filter(|&op| may_write_nonlocal(ctx, st, op))
                        .collect()
                });
                writes.extend(nl.iter().copied());
            } else {
                for b in crate::inline::blocks(ctx, f) {
                    for op in crate::inline::ops(ctx, b) {
                        if may_write_nonlocal(ctx, st, op) {
                            writes.insert(op);
                        }
                    }
                }
            }
        }
        if !writes.is_empty() {
            // Every defined byte in `t` originates from either a fill copy in
            // `copies` or a direct store in `wstores`. A write to `src`
            // reachable from ANY producer (including a `wstore` on a branch
            // not reachable from `copies`, e.g. `Option::unwrap_or` storing
            // `Some` into `t` then initializing/dropping `default` in `src`)
            // and reaching a consumer without a refill clobbers `t`'s bytes
            // once `t` is rebased onto `src`.
            let starts: Vec<Ptr<Operation>> = copies
                .iter()
                .copied()
                .chain(wstores.iter().map(|w| w.0))
                .collect();
            let Some(hit) = reached_after(ctx, st, &starts, &writes, None) else {
                sfno!(name, "walk budget");
            };
            if !hit.is_empty() {
                let hit: Vec<_> = hit.into_iter().collect();
                // `PLIRON_SRCFWD_WSTORE`: a store into the temp is a
                // protected use too — a source write that reaches it
                // without crossing a fill has its bytes clobbered early
                // (the write-direction mirror of a stale read).
                let rs: FxHashSet<Ptr<Operation>> = readers
                    .iter()
                    .copied()
                    .chain(wstores.iter().map(|w| w.0))
                    .collect();
                // A fill-copy is a barrier for the write→read walk under
                // `PLIRON_SRCFWD_ALLOCA`: a write of the source that only
                // reaches a read through another fill (a refill on a later
                // loop iteration) can't change what the read sees — that
                // read's temp was last written by a copy that already saw
                // the write. Off by default: the barriers also widen the
                // param-source transform, so it goes under the same knob.
                // `PLIRON_SRCFWD_BPSRC` needs them outright — a param
                // source only exists to be refilled.
                let cset = (srcfwd_alloca() || matches!(src, Src::BParam(..)))
                    .then(|| copies.iter().copied().collect::<FxHashSet<Ptr<Operation>>>());
                // `PLIRON_SRCFWD_RANGES=1`: a write conflicts only with a read
                // after it whose bytes overlap (temp coordinates; unknown
                // overlaps everything). Drop glue on a field writes only that
                // field (`drop_in_place::<T>` touches the `T` at its pointer:
                // rustc's pointee size, `arg_extent`), so an unwind chain
                // dropping a moved value's fields one by one is no conflict.
                // A `BParam` walk has no per-op ranges to be precise with.
                let precise = srcfwd_ranges() && hit.len() <= 32 && !matches!(src, Src::BParam(..));
                let late = if precise {
                    let wr = |w: Ptr<Operation>| -> Option<(i64, i64)> {
                        if drops.contains(&w) {
                            return temp_access(ctx, st, t, w);
                        }
                        let ts = users.get(&w)?;
                        let (a, b) = ts.iter().filter(|x| x.write).fold((u64::MAX, 0u64), |(a, b), x| (a.min(x.lo), b.max(x.hi)));
                        (a < b).then(|| (a as i64 - off as i64, b as i64 - off as i64))
                    };
                    let mut bad: FxHashSet<Ptr<Operation>> = FxHashSet::default();
                    // `PLIRON_MEMCPYOPT_WALKMEMO`: writes with one range
                    // share one walk. `reached_after` is reachability, so
                    // a walk from several starts reaches what the walks
                    // from each reach; and each single walk scans a
                    // subset of the shared one's ops, so only a shared
                    // walk over budget falls back to the single ones.
                    let mut groups: Vec<(Option<(i64, i64)>, Vec<Ptr<Operation>>)> = Vec::new();
                    for &w in &hit {
                        let w_r = wr(w);
                        match groups.iter_mut().find(|g| memo.on && g.0 == w_r) {
                            Some(g) => g.1.push(w),
                            None => groups.push((w_r, vec![w])),
                        }
                    }
                    for (w_r, ws) in &groups {
                        let mut afters: Vec<FxHashSet<Ptr<Operation>>> = Vec::new();
                        match (ws.len() > 1).then(|| reached_after(ctx, st, ws, &rs, cset.as_ref())).flatten() {
                            Some(a) => afters.push(a),
                            None => {
                                for &w in ws {
                                    let Some(after) = reached_after(ctx, st, &[w], &rs, cset.as_ref()) else {
                                        sfno!(name, "walk budget");
                                    };
                                    afters.push(after);
                                }
                            }
                        }
                        for r in afters.into_iter().flatten() {
                            let r_r = temp_access(ctx, st, t, r);
                            let disjoint = matches!((*w_r, r_r), (Some((a, b)), Some((c, d))) if b <= c || d <= a);
                            if !disjoint {
                                bad.insert(r);
                            }
                        }
                    }
                    bad
                } else {
                    let Some(late) = reached_after(ctx, st, &hit, &rs, cset.as_ref()) else {
                        sfno!(name, "walk budget");
                    };
                    late
                };
                if !late.is_empty() {
                    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::memcpyopt", tracing::Level::TRACE) {
                        for &w in hit.iter().take(6) {
                            tracing::trace!(target: "pliron::memcpyopt", "srcfwd conflict write: {}", pliron::operation::OpDbg { op: w, ctx }.to_string().chars().take(200).collect::<String>());
                        }
                        for &r in late.iter().take(6) {
                            tracing::trace!(target: "pliron::memcpyopt", "srcfwd conflict read:  {}", pliron::operation::OpDbg { op: r, ctx }.to_string().chars().take(200).collect::<String>());
                        }
                    }
                    let what: Vec<String> = hit
                        .iter()
                        .take(4)
                        .map(|&w| format!("{} {:?}", Operation::get_opid(w, ctx), st.calls.get(w).and_then(|c| c.callee.as_deref()).map(|c| &c[..c.len().min(90)])))
                        .collect();
                    let why = CAPTURE_WHY.with(|w| w.borrow().clone());
                    sfno!(name, "source may be written between a copy and a read (captured {captured} by {why:?}; {} writes: {what:?})", hit.len());
                }
            }
        }
        // `PLIRON_SRCFWD_WSTORE` — a store into the temp lands on the
        // source directly, so the temp's private copy of those bytes
        // never exists. Two hazards the read side does not have:
        //   - a fill after the store would restore the source's bytes
        //     into the temp — the erased copy can't, so the rebased
        //     reads would see the stored value where the program meant
        //     the older source bytes;
        //   - a read of the source past the store sees the new bytes
        //     where the program's own source value was meant to live —
        //     unless a write covering the stored range ran between, which
        //     is what the program read either way.
        if !wstores.is_empty() {
            if captured {
                // The source's address escaped: reads of it through
                // pointers the walk never saw could observe the stored
                // bytes, and `users` names none of them.
                sfno!(name, "store into a temp whose source's address escaped");
            }
            if wstores.len() > 32 {
                sfno!(name, "too many stores into the temp");
            }
            let cset: FxHashSet<Ptr<Operation>> = copies.iter().copied().collect();
            let wops: Vec<Ptr<Operation>> = wstores.iter().map(|w| w.0).collect();
            match reached_after(ctx, st, &wops, &cset, None) {
                Some(h) if h.is_empty() => {}
                Some(_) => sfno!(name, "a fill after a store into the temp drops the stored bytes"),
                None => sfno!(name, "walk budget"),
            }
            let bparam = matches!(src, Src::BParam(..));
            let s_off = match &src {
                Src::Param(..) => 0, // refused above
                Src::Alloca(_, o) => *o,
                Src::BParam(..) => 0,
            };
            for &(w, k, sz) in &wstores {
                let (wlo, whi) = (s_off + k, s_off + k + sz);
                let rtargets: FxHashSet<Ptr<Operation>> = users
                    .iter()
                    .filter(|(_, ts)| ts.iter().any(|x| x.read && x.lo < whi && wlo < x.hi))
                    .map(|(&o, _)| o)
                    .collect();
                if rtargets.is_empty() {
                    continue;
                }
                // For a param-carried source the store's window is
                // dynamic: a write of one possible window cannot prove
                // it covered the one the store hit, so it is no barrier.
                let wbarriers: FxHashSet<Ptr<Operation>> = if bparam {
                    FxHashSet::default()
                } else {
                    users
                        .iter()
                        .filter(|(_, ts)| ts.iter().any(|x| x.write && x.lo <= wlo && whi <= x.hi))
                        .map(|(&o, _)| o)
                        .collect()
                };
                match reached_after(ctx, st, &[w], &rtargets, Some(&wbarriers)) {
                    Some(h) if h.is_empty() => {}
                    Some(h) => sfno!(name, "the source is read past a store into the temp ({} reads)", h.len()),
                    None => sfno!(name, "walk budget"),
                }
            }
        }
    }
    if !crate::bisect_in("memcpyopt-srcfwd", bname) {
        return false;
    }
    // `(rebase pointer, offset)`: the resolved base for the fixed-base
    // sources, the copy's own operand for a param-carried one.
    let (rb, roff, rwhat) = match &src {
        Src::Param(s, off) | Src::Alloca(s, off) => (*s, *off, "base"),
        Src::BParam(sv, _) => (*sv, 0, "param"),
    };
    if pliron_cfg::tracing_on() {
        tracing::debug!(target: "pliron::memcpyopt", "srcfwd: {n}-byte temp reads {rwhat} at +{roff}: {} copies, {} reads, {} stores ({})",
            copies.len(), readers.len(), wstores.len(), name.unwrap_or(""));
    }
    // Unconditional correctness guard: rebasing `t` onto a local alloca `s`
    // (or `BParam` alloca set) merges `t`'s live range into `s`'s slot.
    // `rustc` emits `memcpy(t, s, n); StorageDead(s); use(t); StorageDead(t)`
    // for `t = move s`, where `s`'s `llvm.lifetime.end` sits *between* the
    // fill-copy and the rebased consumer. Conversely, when every path from
    // entry to a rebased consumer hits a fill-copy first with no marker on
    // `s` between (`lifetime(t) ⊆ lifetime(s)`), `s`'s markers remain exact
    // and must stay so `ltundef` and `slotmerge` do not carry loop-body slots
    // across backedges (`sha256`, `regex_search`). Check backward from every
    // consumer (`readers ∪ wstores`) cutting at `copies`, and drop a source
    // alloca's markers iff a marker or `entry` is reached first.
    let mut smarks_to_drop: Vec<Ptr<Operation>> = Vec::new();
    let mut keep_t_end: Option<Ptr<Operation>> = None;
    {
        let cset: FxHashSet<Ptr<Operation>> = copies.iter().copied().collect();
        let consumers: Vec<Ptr<Operation>> = readers
            .iter()
            .copied()
            .chain(wstores.iter().map(|w| w.0))
            .collect();
        let mut check_root = |root: Value, allow_splice: bool| -> bool {
            let mut smarks = FxHashSet::default();
            if !collect_lifetime_markers(ctx, st, root, &mut smarks) {
                return false;
            }
            if !smarks.is_empty()
                && source_markers_stale(ctx, &smarks, &cset, &consumers)
            {
                if allow_splice
                    && let Some((touch_ops, false)) = src_touch_ops.as_ref()
                    && let Some((le_s, le_t)) = try_splice_alloca_lifetime(
                        ctx,
                        st,
                        root,
                        t,
                        n,
                        &copies,
                        &smarks,
                        &markers,
                        touch_ops,
                        &consumers,
                    )
                {
                    // Single-block exact handoff (`ls .. mc(t, s) .. le_s .. use(t) .. le_t`):
                    // keep `ls` on `s`, drop `le_s` and `lt`, and keep `le_t` so
                    // `t.replace_all_uses_with(&s)` turns `le_t` into `lifetime.end(n, s)`.
                    smarks_to_drop.push(le_s);
                    keep_t_end = Some(le_t);
                } else {
                    smarks_to_drop.extend(smarks);
                }
            }
            true
        };
        match &src {
            Src::Alloca(s, off) => {
                let same_whole = *off == 0 && st.allocas.get(*s).map(|x| x.0) == Some(n);
                if !check_root(*s, same_whole) {
                    sfno!(name, "source marker walk budget");
                }
            }
            Src::BParam(_, edges) => {
                for &(b, _) in edges {
                    if !check_root(b, false) {
                        sfno!(name, "source marker walk budget");
                    }
                }
            }
            Src::Param(..) => {}
        }
    }
    let mut to_erase: FxHashSet<Ptr<Operation>> = copies
        .into_iter()
        .chain(markers.into_iter().filter(|&m| Some(m) != keep_t_end))
        .chain(smarks_to_drop)
        .collect();
    for op in to_erase.drain() {
        st.intrinsics.remove(op);
        Operation::erase(op, ctx);
    }
    if let Src::Alloca(s, _) = &src {
        at = s
            .defining_op()
            .and_then(|a| a.get_next(ctx))
            .unwrap_or(t_op);
    }
    let base = crate::sroa::ptr_plus(ctx, st, rb, roff, at);
    t.replace_all_uses_with(ctx, &base);
    st.allocas.remove(t);
    st.promoted.remove(t);
    Operation::erase(t_op, ctx);
    true
}

fn collect_lifetime_markers(
    ctx: &Context,
    st: &State,
    root: Value,
    out: &mut FxHashSet<Ptr<Operation>>,
) -> bool {
    let mut work = vec![root];
    let mut seen = 0usize;
    while let Some(p) = work.pop() {
        for u in p.uses_iter(ctx) {
            seen += 1;
            if seen > 4096 {
                return false;
            }
            let op = u.user_op();
            let i = u.find_index(ctx);
            if Operation::is_op::<GetElementPtrOp>(op, ctx) && i == 0 {
                work.push(op.deref(ctx).get_result(ctx, 0));
            } else if matches!(
                st.intrinsics.get(op).map(|s| s.as_str()),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) {
                out.insert(op);
            }
        }
    }
    true
}

/// When a non-escaped same-size `+0` alloca `s` moves into `t` inside one
/// basic block (`ls(s) .. mc(t, s) .. le_s(s) .. uses(t) .. le_t(t)`), return
/// `(le_s, le_t)` so the merged slot keeps its exact spliced window
/// `[ls(s) .. le_t(s)]` instead of losing all lifetime markers.
#[allow(clippy::too_many_arguments)]
fn try_splice_alloca_lifetime(
    ctx: &Context,
    st: &State,
    s: Value,
    t: Value,
    n: u64,
    copies: &[Ptr<Operation>],
    smarks: &FxHashSet<Ptr<Operation>>,
    tmarks: &[Ptr<Operation>],
    s_touches: &FxHashSet<Ptr<Operation>>,
    t_consumers: &[Ptr<Operation>],
) -> Option<(Ptr<Operation>, Ptr<Operation>)> {
    if copies.len() != 1 || smarks.len() != 2 || tmarks.len() != 2 {
        return None;
    }
    let mc = copies[0];
    let b = mc.deref(ctx).get_parent_block()?;
    let classify_pair = |ops: &[Ptr<Operation>], expected_ptr: Value| -> Option<(Ptr<Operation>, Ptr<Operation>)> {
        let mut start = None;
        let mut end = None;
        for &op in ops {
            if op.deref(ctx).get_parent_block() != Some(b) || op.deref(ctx).get_num_operands() < 2 {
                return None;
            }
            if op.deref(ctx).get_operand(ctx, 1) != expected_ptr {
                return None;
            }
            let sz = const_int(ctx, st, op.deref(ctx).get_operand(ctx, 0))?;
            if !(sz < 0 || sz as u64 == n) {
                return None;
            }
            match st.intrinsics.get(op).map(|s| s.as_str()) {
                Some("llvm.lifetime.start") if start.is_none() => start = Some(op),
                Some("llvm.lifetime.end") if end.is_none() => end = Some(op),
                _ => return None,
            }
        }
        Some((start?, end?))
    };
    let s_vec: Vec<Ptr<Operation>> = smarks.iter().copied().collect();
    let (ls, le_s) = classify_pair(&s_vec, s)?;
    let (lt, le_t) = classify_pair(tmarks, t)?;
    let mut pos: FxHashMap<Ptr<Operation>, usize> = FxHashMap::default();
    for (idx, op) in b.deref(ctx).iter(ctx).enumerate() {
        pos.insert(op, idx);
    }
    let (&p_ls, &p_les, &p_lt, &p_let, &p_mc) = (
        pos.get(&ls)?,
        pos.get(&le_s)?,
        pos.get(&lt)?,
        pos.get(&le_t)?,
        pos.get(&mc)?,
    );
    if !(p_ls < p_mc && p_lt < p_mc && p_mc < p_les && p_les < p_let) {
        return None;
    }
    if !s_touches
        .iter()
        .chain(t_consumers.iter())
        .all(|op| pos.get(op).is_some_and(|&p| p_ls < p && p < p_let))
    {
        return None;
    }
    Some((le_s, le_t))
}

fn source_markers_stale(
    ctx: &Context,
    smarks: &FxHashSet<Ptr<Operation>>,
    cset: &FxHashSet<Ptr<Operation>>,
    consumers: &[Ptr<Operation>],
) -> bool {
    let mut stack: Vec<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> = Vec::new();
    for &c in consumers {
        let Some(cb) = c.deref(ctx).get_parent_block() else {
            return true;
        };
        stack.push((cb, Some(c)));
    }
    let mut seen: FxHashSet<(Ptr<BasicBlock>, Option<Ptr<Operation>>)> =
        FxHashSet::default();
    let mut steps = 0usize;
    while let Some((b, upto)) = stack.pop() {
        if !seen.insert((b, upto)) {
            continue;
        }
        let ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
        let end = upto
            .and_then(|u| ops.iter().position(|&o| o == u))
            .unwrap_or(ops.len());
        let mut cut = false;
        for &o in ops[..end].iter().rev() {
            steps += 1;
            if steps > 8192 {
                return true;
            }
            if smarks.contains(&o) {
                return true;
            }
            if cset.contains(&o) {
                cut = true;
                break;
            }
        }
        if !cut {
            let preds = b.preds(ctx);
            if preds.is_empty() {
                return true;
            }
            stack.extend(preds.into_iter().map(|p| (p, None)));
        }
    }
    false
}

fn srcfwd_ranges() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_RANGES", "1"));
    TEST_RANGES.with(|c| c.get()).unwrap_or(*ON)
}

/// `p`'s byte offset in temp `t`, through constant GEPs.
fn temp_off(ctx: &Context, st: &State, t: Value, mut p: Value) -> Option<i64> {
    let mut off = 0i64;
    for _ in 0..16 {
        if p == t {
            return Some(off);
        }
        let d = p.defining_op()?;
        Operation::get_op::<GetElementPtrOp>(d, ctx)?;
        off = off.checked_add(gep_offset(ctx, st, d)?)?;
        p = d.deref(ctx).get_operand(ctx, 0);
    }
    None
}

/// The bytes of temp `t` that `op` reads or (drop glue) writes: a load, a
/// mem* copy out of it, or a drop of a value in it (`arg_extent`, rustc's
/// pointee size for `drop_in_place::<T>`). `None` when unknown.
fn temp_access(ctx: &Context, st: &State, t: Value, op: Ptr<Operation>) -> Option<(i64, i64)> {
    let d = op.deref(ctx);
    if Operation::is_op::<LoadOp>(op, ctx) {
        let o = temp_off(ctx, st, t, d.get_operand(ctx, 0))?;
        let n = crate::types::size_align(ctx, d.get_result(ctx, 0).get_type(ctx)).0 as i64;
        return Some((o, o + n));
    }
    // A `PLIRON_SRCFWD_WSTORE` store into the temp: the write side's
    // temp range (`store`'s operands are `[value, ptr]`).
    if Operation::is_op::<StoreOp>(op, ctx) {
        let o = temp_off(ctx, st, t, d.get_operand(ctx, 1))?;
        let n = crate::types::size_align(ctx, d.get_operand(ctx, 0).get_type(ctx)).0 as i64;
        return Some((o, o + n));
    }
    if let Some(nm) = st.intrinsics.get(op).map(|s| s.as_str())
        && matches!(nm, "llvm.memcpy" | "llvm.memmove")
    {
        let o = temp_off(ctx, st, t, d.get_operand(ctx, 1))?;
        let n = const_int(ctx, st, d.get_operand(ctx, 2)).and_then(|x| i64::try_from(x).ok())?;
        return Some((o, o + n));
    }
    if let Some(c) = Operation::get_op::<CallOp>(op, ctx) {
        let direct = c.get_attr_llvm_call_callee(ctx).is_some();
        let info = st.calls.get(op)?;
        let exts = info.arg_extent.as_ref()?;
        let mut lo = i64::MAX;
        let mut hi = i64::MIN;
        for (k, a) in d.operands(ctx).enumerate() {
            if let Some(o) = temp_off(ctx, st, t, a) {
                if !direct && k == 0 {
                    return None;
                }
                let ai = k - usize::from(!direct);
                let n = exts.get(ai)?.0 as i64;
                if n <= 0 {
                    return None;
                }
                lo = lo.min(o);
                hi = hi.max(o.checked_add(n)?);
            }
        }
        return (lo < hi).then_some((lo, hi));
    }
    None
}

fn srcfwd_ro() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::env_is("PLIRON_SRCFWD_RO", "1"));
    *ON
}

thread_local! {
    /// What made the last `src_touches` walk call its param captured (for the `srcfwd` trace).
    static CAPTURE_WHY: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Every op that touches param `s` (`size` dereferenceable bytes) through
/// GEPs, with the byte ranges it may read or write, and whether its
/// address may outlive an op (a call that may keep it, a store of it as a
/// value, a block argument, an integer). Drop glue reads and writes.
/// `None` when the walk runs out of budget.
fn src_touches(
    ctx: &Context,
    st: &State,
    s: Value,
    size: u64,
    follow_phi: bool,
) -> Option<(FxHashMap<Ptr<Operation>, Vec<Touch>>, bool)> {
    let mut out: FxHashMap<Ptr<Operation>, Vec<Touch>> = FxHashMap::default();
    let mut captured = false;
    let mut why: Option<String> = None;
    // (pointer, its offset when constant): each SSA value is visited at most
    // twice (`Some(first_off)` and, if reached with a second offset, `None`),
    // keeping cyclic block-param pointer graphs strictly linear.
    let mut seen_off: FxHashMap<Value, Option<u64>> = FxHashMap::default();
    seen_off.insert(s, Some(0));
    let mut work: Vec<(Value, Option<u64>)> = vec![(s, Some(0))];
    let push_ptr = |work: &mut Vec<(Value, Option<u64>)>,
                    seen_off: &mut FxHashMap<Value, Option<u64>>,
                    v: Value,
                    off: Option<u64>| match seen_off.get(&v).copied() {
        None => {
            seen_off.insert(v, off);
            work.push((v, off));
        }
        Some(Some(prev)) if off != Some(prev) => {
            seen_off.insert(v, None);
            work.push((v, None));
        }
        Some(_) => {}
    };
    let mut seen = 0usize;
    let touch = |read, write, lo: Option<u64>, n: Option<u64>| match (lo, n) {
        (Some(lo), Some(n)) => Touch { read, write, lo, hi: lo.saturating_add(n), kill: false },
        _ => Touch { read, write, lo: 0, hi: size.max(1), kill: false },
    };
    while let Some((p, base)) = work.pop() {
        for u in p.uses_iter(ctx) {
            seen += 1;
            if seen > 4096 {
                return None;
            }
            let op = u.user_op();
            let i = u.find_index(ctx);
            if follow_phi {
                if let Some(param) = succ_param(ctx, op, i) {
                    push_ptr(&mut work, &mut seen_off, param, base);
                    continue;
                }
                if Operation::is_op::<SelectOp>(op, ctx) && (i == 1 || i == 2) {
                    push_ptr(&mut work, &mut seen_off, op.deref(ctx).get_result(ctx, 0), base);
                    continue;
                }
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if i != 0 {
                    captured = true;
                    if why.is_none() { why = Some(format!("gep index {}{}", Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.as_deref()).map(|c| format!(" {}", &c[..c.len().min(100)])).unwrap_or_default())); }
                    continue;
                }
                let nb = match (base, gep_offset(ctx, st, op)) {
                    (Some(b), Some(o)) => i64::try_from(b)
                        .ok()
                        .and_then(|bi| bi.checked_add(o))
                        .and_then(|x| u64::try_from(x).ok())
                        .filter(|&x| x <= size),
                    _ => None,
                };
                push_ptr(&mut work, &mut seen_off, op.deref(ctx).get_result(ctx, 0), nb);
            } else if Operation::is_op::<LoadOp>(op, ctx) {
                let w = size_align(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).0;
                out.entry(op).or_default().push(touch(true, false, base, Some(w)));
            } else if Operation::is_op::<StoreOp>(op, ctx) {
                if i != 1 {
                    captured = true;
                    if why.is_none() { why = Some(format!("stored as a value {}{}", Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.as_deref()).map(|c| format!(" {}", &c[..c.len().min(100)])).unwrap_or_default())); }
                    continue;
                }
                let w = size_align(ctx, op.deref(ctx).get_operand(ctx, 0).get_type(ctx)).0;
                out.entry(op).or_default().push(touch(false, true, base, Some(w)));
            } else if Operation::is_op::<ICmpOp>(op, ctx) {
                // Comparing an address neither reads nor keeps it.
            } else if let Some(name) = st.intrinsics.get(op).map(|s| s.as_str()) {
                let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
                match name {
                    "llvm.lifetime.start" | "llvm.lifetime.end" => {}
                    "llvm.memcpy" | "llvm.memmove" | "llvm.memset" if i == 0 || (i == 1 && name != "llvm.memset") => {
                        let n = const_int(ctx, st, opnds[2]).and_then(|n| u64::try_from(n).ok());
                        out.entry(op).or_default().push(touch(i == 1, i == 0, base, n));
                    }
                    _ => {
                        captured = true;
                    if why.is_none() { why = Some(format!("intrinsic {}{}", Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.as_deref()).map(|c| format!(" {}", &c[..c.len().min(100)])).unwrap_or_default())); }
                        out.entry(op).or_default().push(touch(true, true, None, None));
                    }
                }
            } else if let Some(c) = Operation::get_op::<CallOp>(op, ctx) {
                let direct = c.get_attr_llvm_call_callee(ctx).is_some();
                let ai = i.wrapping_sub(usize::from(!direct));
                let info = st.calls.get(op);
                let drop = info
                    .and_then(|i| i.callee.as_deref())
                    .is_some_and(|s| s.contains("4core3ptr9drop_glue") || s.contains("13drop_in_place"));
                // An indirect call whose callee is a constant function address
                // (a vtable slot `constload2` folded after the last `devirt`)
                // reads that function's facts.
                // (or a join of them: `bailout`'s recovery functions)
                let const_callees = (!direct)
                    .then(|| op.deref(ctx).get_operand(ctx, 0))
                    .and_then(|cv| crate::helpers::const_callees(ctx, st, cv));
                let const_callee = const_callees.as_ref().map(|cs| cs.join(","));
                let nocap = (direct || i != 0)
                    && (drop
                        || info.and_then(|i| i.nocap.as_ref()).is_some_and(|n| n.get(ai) == Some(&true))
                        || c
                            .get_attr_llvm_call_callee(ctx)
                            .and_then(|id| st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())))
                            .and_then(|sym| st.nocapture.get(sym))
                            .is_some_and(|s| s.contains(&(ai as u32)))
                        || const_callees.as_ref().is_some_and(|cs| {
                            cs.iter().all(|sym| st.nocapture.get(sym).is_some_and(|s| s.contains(&(ai as u32))))
                        }));
                let ext = info.and_then(|i| i.arg_extent.as_ref()).and_then(|e| e.get(ai)).map(|e| e.0).filter(|&n| n > 0);
                // `PLIRON_SRCFWD_RO=1`: a frozen `&T` (rustc's `readonly` +
                // `noalias` on the operand) is a read for the call's
                // duration, and a copy kept past it can never be used to
                // write (a write through a shared borrow is UB). lol_html's
                // compiled selector matchers get `&ctx.stack_item.local_name`
                // through a `dyn Fn` no analysis can resolve.
                let frozen = (direct || i != 0)
                    && srcfwd_ro()
                    && info.and_then(|i| i.arg_ro.as_ref()).is_some_and(|r| r.get(ai) == Some(&true))
                    && info.and_then(|i| i.arg_noalias.as_ref()).is_some_and(|r| r.get(ai) == Some(&true));
                if frozen {
                    out.entry(op).or_default().push(touch(true, false, base, ext));
                    continue;
                }
                if !nocap {
                    captured = true;
                    if why.is_none() { why = Some(format!("call {}{} arg {ai}{}", Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.as_deref()).map(|c| format!(" {}", &c[..c.len().min(100)])).unwrap_or_default(), const_callee.as_deref().map(|c| format!(" const callee {}", &c[..c.len().min(100)])).unwrap_or_else(|| if direct { String::new() } else {
                        let cv = op.deref(ctx).get_operand(ctx, 0);
                        match cv.defining_op() {
                            Some(d) => format!(" callee from {} {} in {}", Operation::get_opid(d, ctx), pliron::operation::OpDbg { op: d, ctx }.to_string().chars().take(100).collect::<String>(), pliron::operation::OpDbg { op, ctx }.to_string().chars().take(220).collect::<String>()),
                            None => format!(" callee is a block arg; const {:?}", st.consts.get(cv)),
                        }
                    }))); }
                }
                // `PLIRON_SRCFWD_WFX`: for a local alloca source, a
                // nocapture-certified position whose callee never writes
                // through a load-free derivation of the argument is a
                // read-only touch. The local-alloca restriction is the
                // caller-side isolation half of the proof: the object is
                // born in this frame, this walk treats every address
                // escape as a capture, and `nocap` certifies this position
                // is not one. Hence no memory anywhere can contain a
                // pointer into the object for a depth-1+ write to ride;
                // the first write to it must be depth-0, exactly what
                // `writefx` over-approximates. rustc's readonly facts are
                // stronger still (no write through the parameter at all).
                // Entry-param sources are not presumed isolated: their
                // pointees existed before the frame, so the same depth-1
                // proof does not apply from this walk alone.
                let invoke = st.invokes.contains(op);
                let nw_ok = |sym: &String| {
                    st.nowrite
                        .get(sym)
                        .is_some_and(|&strict| strict || !invoke)
                };
                let wfx_clean = |sym: &String| {
                    ai < 64
                        && st.writefx
                            .get(sym)
                            .is_some_and(|m| m & (1u64 << ai) == 0)
                };
                let direct_sym = c
                    .get_attr_llvm_call_callee(ctx)
                    .and_then(|id| st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())));
                let nowrite_clean = srcfwd_writefx()
                    && (direct || i != 0)
                    && nocap
                    && (direct_sym.is_some_and(nw_ok)
                        || const_callees
                            .as_ref()
                            .is_some_and(|cs| cs.iter().all(nw_ok)));
                let wf_clean = nowrite_clean
                    || (srcfwd_writefx()
                        && st.allocas.contains(s)
                        && (direct || i != 0)
                        && nocap
                        && (info.is_some_and(|i| {
                            i.arg_ro.as_ref().is_some_and(|r| r.get(ai) == Some(&true))
                                || i.arg_byval_ro.as_ref().is_some_and(|r| r.get(ai) == Some(&true))
                        }) || direct_sym.is_some_and(wfx_clean)
                            || const_callees
                                .as_ref()
                                .is_some_and(|cs| cs.iter().all(wfx_clean))));
                out.entry(op).or_default().push(touch(true, !wf_clean, base, ext));
            } else {
                // A block argument, a select, an integer: the address goes
                // where this walk does not follow.
                captured = true;
                    if why.is_none() { why = Some(format!("other use {}{}", Operation::get_opid(op, ctx), st.calls.get(op).and_then(|c| c.callee.as_deref()).map(|c| format!(" {}", &c[..c.len().min(100)])).unwrap_or_default())); }
                out.entry(op).or_default().push(touch(true, true, None, None));
            }
        }
    }
    if captured {
        CAPTURE_WHY.with(|w| *w.borrow_mut() = why);
    }
    Some((out, captured))
}

/// `op` may write memory that is not a local alloca's (conservative:
/// unknown ops may).
fn may_write_nonlocal(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    if Operation::is_op::<LoadOp>(op, ctx)
        || Operation::is_op::<GetElementPtrOp>(op, ctx)
        || Operation::is_op::<AllocaOp>(op, ctx)
        || Operation::is_op::<ICmpOp>(op, ctx)
    {
        return false;
    }
    // An alloca, or a fresh allocation made in this function: neither
    // can share the param's bytes.
    let local = |v: Value| alloca_base(ctx, st, None, v).is_some() || fresh_alloc(ctx, st, v);
    if Operation::is_op::<StoreOp>(op, ctx) {
        return !local(op.deref(ctx).get_operand(ctx, 1));
    }
    if let Some(name) = st.intrinsics.get(op).map(|s| s.as_str()) {
        return match name {
            "llvm.lifetime.start" | "llvm.lifetime.end" | "llvm.assume" | "llvm.expect" | "pliron.eh.exn" => false,
            "llvm.memcpy" | "llvm.memmove" | "llvm.memset" => !local(op.deref(ctx).get_operand(ctx, 0)),
            _ => true,
        };
    }
    if Operation::is_op::<CallOp>(op, ctx) {
        let callee = st.calls.get(op).and_then(|i| i.callee.as_deref());
        return !callee.is_some_and(|c| st.nowrite.get(c) == Some(&true) || alloc_shim(c));
    }
    // The two name tests depend on the op's kind alone: answered once per
    // kind (the `OpId` string was built twice per op, 1.2G on polars_core).
    thread_local! {
        static KIND: std::cell::RefCell<FxHashMap<core::any::TypeId, (bool, bool)>> =
            Default::default();
    }
    let tid = Operation::op_type_id(op, ctx);
    let (pure, ctl) = KIND.with(|m| {
        *m.borrow_mut().entry(tid).or_insert_with(|| {
            let id = Operation::get_opid(op, ctx).to_string();
            let pure = crate::irstat::is_pure(&id)
                || matches!(id.as_str(), "llvm.gep" | "llvm.extract_value" | "llvm.insert_value" | "llvm.undef" | "llvm.constant" | "llvm.zero");
            let ctl = matches!(id.as_str(), "llvm.br" | "llvm.cond_br" | "llvm.switch" | "llvm.return" | "llvm.unreachable");
            (pure, ctl)
        })
    });
    if pure && op.deref(ctx).num_regions() == 0 && op.deref(ctx).get_num_results() > 0 {
        return false;
    }
    !ctl
}

/// The allocator entry points that hand out fresh memory and write none
/// the program can see (`__rust_alloc`, `__rust_alloc_zeroed`, the shim
/// marker); not `realloc`/`dealloc`.
fn alloc_shim(sym: &str) -> bool {
    sym.ends_with("___rust_alloc")
        || sym.ends_with("___rust_alloc_zeroed")
        || sym.contains("___rust_no_alloc_shim_is_unstable")
}

/// `v` is, through GEPs, the result of an [`alloc_shim`] call.
fn fresh_alloc(ctx: &Context, st: &State, v: Value) -> bool {
    let mut v = v;
    for _ in 0..16 {
        let Some(d) = v.defining_op() else { return false };
        if Operation::is_op::<GetElementPtrOp>(d, ctx) {
            v = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        return Operation::is_op::<CallOp>(d, ctx)
            && st.calls.get(d).and_then(|i| i.callee.as_deref()).is_some_and(|c| c.ends_with("___rust_alloc") || c.ends_with("___rust_alloc_zeroed"));
    }
    false
}

/// `PLIRON_MEMSET_FWD=1` (opt-in): within each basic block, forward
/// constant-byte `llvm.memset` fills of non-escaping allocas through
/// `llvm.memcpy`/`llvm.memmove` reads, coalesce adjacent/overlapping
/// same-byte `llvm.memset`s on the same non-escaping alloca, and drop
/// `llvm.memset`s to non-escaping allocas that have no remaining reads
/// or other memory uses (only GEPs, `llvm.lifetime.*`, and non-volatile
/// `llvm.memset` as dst).
///
/// Targets nested zero-initialized `Default::default()` structs such as
/// `miniz_oxide`'s `HuffmanOxide::default()`:
/// `memset(a1, 0, 576)` -> 3x `memcpy(a2+i*576, a1, 576)` -> coalesced
/// `memset(a2, 0, 1728)` -> `memcpy(dst, a2, 1728)` -> `memset(dst, 0, 1728)`
/// with the intermediate stack buffers dead.
pub fn run_memset_fwd(ctx: &mut Context, st: &mut State) {
    if !pliron_cfg::env_is("PLIRON_MEMSET_FWD", "1") {
        return;
    }
    let funcs: Vec<Ptr<Operation>> = st.funcs.iter().map(|(_, f)| f.op).collect();
    let mut forwarded = 0usize;
    let mut merged = 0usize;
    let mut dead = 0usize;
    for f in funcs {
        if !opt_body(ctx, st, f) {
            continue;
        }
        let (fw, mg, dd) = memset_fwd_fn(ctx, st, f);
        forwarded += fw;
        merged += mg;
        dead += dd;
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO) {
        tracing::info!(
            target: "pliron::stats",
            "memset_fwd {}: {forwarded} forwarded, {merged} merged, {dead} dead",
            st.cgu
        );
    }
}

/// True iff every use of `a` (through constant-offset GEPs) is non-volatile,
/// non-atomic memory access that cannot escape `a`'s address.
fn alloca_non_esc_simple(ctx: &Context, st: &State, a: Value) -> bool {
    if !st.allocas.contains(a) {
        return false;
    }
    let mut seen: FxHashSet<Value> = FxHashSet::default();
    let mut stack = vec![a];
    seen.insert(a);
    let mut steps = 0usize;
    while let Some(v) = stack.pop() {
        for u in v.uses(ctx) {
            steps += 1;
            if steps > 1024 {
                return false;
            }
            let op = u.user_op();
            let idx = u.find_index(ctx);
            if st.volatile.contains(op) || st.invokes.contains(op) {
                return false;
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if idx != 0 || gep_offset(ctx, st, op).is_none() {
                    return false;
                }
                let r = op.deref(ctx).get_result(ctx, 0);
                if seen.insert(r) {
                    stack.push(r);
                }
                continue;
            }
            if Operation::is_op::<LoadOp>(op, ctx) {
                if idx != 0 {
                    return false;
                }
                continue;
            }
            if Operation::is_op::<StoreOp>(op, ctx) {
                if idx != 1 {
                    return false;
                }
                continue;
            }
            match st.intrinsics.get(op).map(|s| s.as_str()) {
                Some("llvm.memset") if idx == 0 => continue,
                Some("llvm.memcpy" | "llvm.memmove") if idx <= 1 => continue,
                Some("llvm.lifetime.start" | "llvm.lifetime.end") => continue,
                _ => return false,
            }
        }
    }
    true
}

/// If `a` is used ONLY by constant GEPs, `llvm.lifetime.*`, and non-volatile
/// `llvm.memset` (as dst), returns the list of those `llvm.memset` ops.
fn dead_memset_ops(ctx: &Context, st: &State, a: Value) -> Option<Vec<Ptr<Operation>>> {
    if !st.allocas.contains(a) {
        return None;
    }
    let mut seen: FxHashSet<Value> = FxHashSet::default();
    let mut stack = vec![a];
    let mut memsets = Vec::new();
    let mut ms_seen: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    seen.insert(a);
    let mut steps = 0usize;
    while let Some(v) = stack.pop() {
        for u in v.uses(ctx) {
            steps += 1;
            if steps > 1024 {
                return None;
            }
            let op = u.user_op();
            let idx = u.find_index(ctx);
            if st.volatile.contains(op) || st.invokes.contains(op) {
                return None;
            }
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if idx != 0 || gep_offset(ctx, st, op).is_none() {
                    return None;
                }
                let r = op.deref(ctx).get_result(ctx, 0);
                if seen.insert(r) {
                    stack.push(r);
                }
                continue;
            }
            match st.intrinsics.get(op).map(|s| s.as_str()) {
                Some("llvm.memset") if idx == 0 => {
                    if ms_seen.insert(op) {
                        memsets.push(op);
                    }
                }
                Some("llvm.lifetime.start" | "llvm.lifetime.end") => {}
                _ => return None,
            }
        }
    }
    Some(memsets)
}

fn record_fill(ivals: &mut Vec<(u64, u64, u8)>, mut lo: u64, mut hi: u64, byte: u8) {
    let mut i = 0;
    while i < ivals.len() {
        let (ilo, ihi, ib) = ivals[i];
        if ib == byte && ilo <= hi && lo <= ihi {
            lo = lo.min(ilo);
            hi = hi.max(ihi);
            ivals.swap_remove(i);
        } else if ib != byte && ilo < hi && lo < ihi {
            ivals.swap_remove(i);
        } else {
            i += 1;
        }
    }
    if ivals.len() >= 16 {
        ivals.clear();
    }
    ivals.push((lo, hi, byte));
}

fn lookup_fill(ivals: &[(u64, u64, u8)], lo: u64, hi: u64) -> Option<u8> {
    ivals
        .iter()
        .find(|&&(ilo, ihi, _)| ilo <= lo && hi <= ihi)
        .map(|&(_, _, b)| b)
}

fn mk_memset_before(
    ctx: &mut Context,
    st: &mut State,
    before: Ptr<Operation>,
    dst: Value,
    byte: u8,
    len: u64,
    len_ty: TypeHandle,
) -> Ptr<Operation> {
    let i8_ty: TypeHandle = IntegerType::get(ctx, 8, Signedness::Signless).into();
    let val = crate::sroa::mk_const(ctx, st, i8_ty, ConstVal::Bits(byte as u128));
    let len_v = crate::sroa::mk_const(ctx, st, len_ty, ConstVal::Bits(len as u128));
    let void_ty: TypeHandle = VoidType::get(ctx).into();
    let fty = FuncType::get(ctx, void_ty, vec![dst.get_type(ctx), i8_ty, len_ty], false);
    let ms = CallIntrinsicOp::new(
        ctx,
        StringAttr::new("llvm.memset".to_string()),
        fty,
        vec![dst, val, len_v],
    )
    .get_operation();
    ms.insert_before(ctx, before);
    st.intrinsics.insert(ms, "llvm.memset".to_string());
    ms
}

fn memset_fwd_fn(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> (usize, usize, usize) {
    let xblk = pliron_cfg::env_is("PLIRON_MEMSET_FWD_XBLK", "1");
    memset_fwd_fn_inner(ctx, st, f, xblk)
}

fn intersect_known(
    preds: &[Ptr<BasicBlock>],
    exit_known: &FxHashMap<Ptr<BasicBlock>, FxHashMap<Value, Vec<(u64, u64, u8)>>>,
) -> FxHashMap<Value, Vec<(u64, u64, u8)>> {
    let mut out: FxHashMap<Value, Vec<(u64, u64, u8)>> = FxHashMap::default();
    let Some((&first, rest)) = preds.split_first() else {
        return out;
    };
    let Some(first_map) = exit_known.get(&first) else {
        return out;
    };
    if first_map.is_empty() {
        return out;
    }
    let mut rest_maps = Vec::with_capacity(rest.len());
    for p in rest {
        let Some(m) = exit_known.get(p) else {
            return out;
        };
        if m.is_empty() {
            return out;
        }
        rest_maps.push(m);
    }
    for (&base, ivs) in first_map {
        let mut kept = Vec::new();
        for &(lo, hi, byte) in ivs {
            if rest_maps
                .iter()
                .all(|m| m.get(&base).and_then(|v| lookup_fill(v, lo, hi)) == Some(byte))
            {
                kept.push((lo, hi, byte));
            }
        }
        if !kept.is_empty() {
            out.insert(base, kept);
        }
    }
    out
}

fn memset_fwd_fn_inner(
    ctx: &mut Context,
    st: &mut State,
    f: Ptr<Operation>,
    xblk: bool,
) -> (usize, usize, usize) {
    let blocks = crate::inline::blocks(ctx, f);
    let mut tracked: FxHashSet<Value> = FxHashSet::default();
    let mut allocas: Vec<Value> = Vec::new();
    for &b in &blocks {
        for op in crate::inline::ops(ctx, b) {
            if Operation::is_op::<AllocaOp>(op, ctx) {
                let a = op.deref(ctx).get_result(ctx, 0);
                if alloca_non_esc_simple(ctx, st, a) {
                    tracked.insert(a);
                    allocas.push(a);
                }
            }
        }
    }
    if tracked.is_empty() {
        return (0, 0, 0);
    }
    // Cross-block propagation (`PLIRON_MEMSET_FWD_XBLK=1`): only carry `known`
    // for tracked allocas that are both `memset`-filled and copied-from in
    // different blocks, keeping `exit_known` empty for 99%+ of functions/blocks.
    let (order, preds, xblk_srcs): (
        Vec<Ptr<BasicBlock>>,
        FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>>,
        FxHashSet<Value>,
    ) = if xblk && blocks.len() > 1 {
        let mut ms_blk: FxHashMap<Value, Option<Ptr<BasicBlock>>> = FxHashMap::default();
        let mut cp_blk: FxHashMap<Value, Option<Ptr<BasicBlock>>> = FxHashMap::default();
        let mut preds: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
        for &b in &blocks {
            for op in crate::inline::ops(ctx, b) {
                if st.volatile.contains(op) || st.invokes.contains(op) {
                    continue;
                }
                match st.intrinsics.get(op).map(|s| s.as_str()) {
                    Some("llvm.memset") => {
                        if let Some((base, _)) =
                            alloca_base(ctx, st, None, op.deref(ctx).get_operand(ctx, 0))
                            && tracked.contains(&base)
                        {
                            ms_blk
                                .entry(base)
                                .and_modify(|e| {
                                    if *e != Some(b) {
                                        *e = None;
                                    }
                                })
                                .or_insert(Some(b));
                        }
                    }
                    Some("llvm.memcpy" | "llvm.memmove") => {
                        if let Some((base, _)) =
                            alloca_base(ctx, st, None, op.deref(ctx).get_operand(ctx, 1))
                            && tracked.contains(&base)
                        {
                            cp_blk
                                .entry(base)
                                .and_modify(|e| {
                                    if *e != Some(b) {
                                        *e = None;
                                    }
                                })
                                .or_insert(Some(b));
                        }
                    }
                    _ => {}
                }
            }
            for s in crate::domcheck::succs(ctx, st, b) {
                let ps = preds.entry(s).or_default();
                if !ps.contains(&b) {
                    ps.push(b);
                }
            }
        }
        let xblk_srcs: FxHashSet<Value> = ms_blk
            .into_iter()
            .filter_map(|(base, mb)| {
                let cb = cp_blk.get(&base)?;
                (mb.is_none() || cb.is_none() || mb != *cb).then_some(base)
            })
            .collect();
        if xblk_srcs.is_empty() {
            (blocks, FxHashMap::default(), FxHashSet::default())
        } else {
            // Iterative RPO from entry block `blocks[0]`.
            let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
            let mut post: Vec<Ptr<BasicBlock>> = Vec::with_capacity(blocks.len());
            let mut stack: Vec<(Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>)> =
                vec![(blocks[0], crate::domcheck::succs(ctx, st, blocks[0]))];
            visited.insert(blocks[0]);
            while let Some((b, succ_it)) = stack.last_mut() {
                if let Some(s) = succ_it.pop() {
                    if visited.insert(s) {
                        let next_s = crate::domcheck::succs(ctx, st, s);
                        stack.push((s, next_s));
                    }
                } else {
                    post.push(*b);
                    stack.pop();
                }
            }
            post.reverse();
            (post, preds, xblk_srcs)
        }
    } else {
        (blocks, FxHashMap::default(), FxHashSet::default())
    };
    let mut exit_known: FxHashMap<Ptr<BasicBlock>, FxHashMap<Value, Vec<(u64, u64, u8)>>> =
        FxHashMap::default();
    let mut forwarded = 0usize;
    let mut merged = 0usize;
    let mut bname: Option<String> = None;
    for b in order {
        let mut known: FxHashMap<Value, Vec<(u64, u64, u8)>> = if !xblk_srcs.is_empty() {
            match preds.get(&b).map(|v| v.as_slice()) {
                Some([p]) => exit_known.get(p).cloned().unwrap_or_default(),
                Some(ps) if ps.len() >= 2 => intersect_known(ps, &exit_known),
                _ => FxHashMap::default(),
            }
        } else {
            FxHashMap::default()
        };
        // (lo, hi, byte, dst_ptr, op) of the most recent un-read memset per tracked alloca.
        // Strictly per-block so we never erase a dominating memset read on a sibling branch.
        let mut last_ms: FxHashMap<Value, (u64, u64, u8, Value, Ptr<Operation>)> =
            FxHashMap::default();
        let ops = crate::inline::ops(ctx, b);
        for op in ops {
            if st.volatile.contains(op) || st.invokes.contains(op) {
                continue;
            }
            let intr = st.intrinsics.get(op).map(|s| s.as_str());
            match intr {
                Some("llvm.memset") => {
                    let dst = op.deref(ctx).get_operand(ctx, 0);
                    let val_v = op.deref(ctx).get_operand(ctx, 1);
                    let len_v = op.deref(ctx).get_operand(ctx, 2);
                    let Some((base, off)) = alloca_base(ctx, st, None, dst) else {
                        continue;
                    };
                    if !tracked.contains(&base) {
                        continue;
                    }
                    let (Some(bv), Some(len)) = (const_int(ctx, st, val_v), const_int(ctx, st, len_v))
                    else {
                        known.remove(&base);
                        last_ms.remove(&base);
                        continue;
                    };
                    let len = len as u64;
                    let Some(hi) = (len > 0).then(|| off.checked_add(len)).flatten() else {
                        known.remove(&base);
                        last_ms.remove(&base);
                        continue;
                    };
                    let byte = (bv & 0xff) as u8;
                    record_fill(known.entry(base).or_default(), off, hi, byte);
                    if let Some(&(p_lo, p_hi, p_byte, p_dst, p_op)) = last_ms.get(&base)
                        && p_byte == byte
                        && p_lo <= hi
                        && off <= p_hi
                    {
                        let bn = bname.get_or_insert_with(|| crate::bisect_name(st, f));
                        if crate::bisect_in("memset_fwd", bn) {
                            let new_lo = p_lo.min(off);
                            let new_hi = p_hi.max(hi);
                            let new_len = new_hi - new_lo;
                            let new_dst = if off <= p_lo { dst } else { p_dst };
                            let len_ty = len_v.get_type(ctx);
                            let new_ms = mk_memset_before(ctx, st, op, new_dst, byte, new_len, len_ty);
                            st.intrinsics.remove(p_op);
                            Operation::erase(p_op, ctx);
                            st.intrinsics.remove(op);
                            Operation::erase(op, ctx);
                            last_ms.insert(base, (new_lo, new_hi, byte, new_dst, new_ms));
                            merged += 1;
                            continue;
                        }
                    }
                    last_ms.insert(base, (off, hi, byte, dst, op));
                }
                Some("llvm.memcpy" | "llvm.memmove") => {
                    let dst = op.deref(ctx).get_operand(ctx, 0);
                    let src = op.deref(ctx).get_operand(ctx, 1);
                    let len_v = op.deref(ctx).get_operand(ctx, 2);
                    let fill = const_int(ctx, st, len_v)
                        .map(|l| l as u64)
                        .filter(|&l| l > 0)
                        .and_then(|len| {
                            let (sb, soff) = alloca_base(ctx, st, None, src)?;
                            if !tracked.contains(&sb) {
                                return None;
                            }
                            let shi = soff.checked_add(len)?;
                            let byte = lookup_fill(known.get(&sb)?, soff, shi)?;
                            Some((len, byte))
                        });
                    if let Some((len, byte)) = fill {
                        let bn = bname.get_or_insert_with(|| crate::bisect_name(st, f));
                        if crate::bisect_in("memset_fwd", bn) {
                            let len_ty = len_v.get_type(ctx);
                            let new_ms = mk_memset_before(ctx, st, op, dst, byte, len, len_ty);
                            st.intrinsics.remove(op);
                            Operation::erase(op, ctx);
                            forwarded += 1;
                            if let Some((db, doff)) = alloca_base(ctx, st, None, dst)
                                && tracked.contains(&db)
                                && let Some(dhi) = doff.checked_add(len)
                            {
                                record_fill(known.entry(db).or_default(), doff, dhi, byte);
                                if let Some(&(p_lo, p_hi, p_byte, p_dst, p_op)) = last_ms.get(&db)
                                    && p_byte == byte
                                    && p_lo <= dhi
                                    && doff <= p_hi
                                {
                                    let new_lo = p_lo.min(doff);
                                    let new_hi = p_hi.max(dhi);
                                    let new_len = new_hi - new_lo;
                                    let new_dst = if doff <= p_lo { dst } else { p_dst };
                                    let m_ms = mk_memset_before(
                                        ctx, st, new_ms, new_dst, byte, new_len, len_ty,
                                    );
                                    st.intrinsics.remove(p_op);
                                    Operation::erase(p_op, ctx);
                                    st.intrinsics.remove(new_ms);
                                    Operation::erase(new_ms, ctx);
                                    last_ms.insert(db, (new_lo, new_hi, byte, new_dst, m_ms));
                                    merged += 1;
                                } else {
                                    last_ms.insert(db, (doff, dhi, byte, dst, new_ms));
                                }
                            }
                            continue;
                        }
                    }
                    if let Some((db, _)) = alloca_base(ctx, st, None, dst)
                        && tracked.contains(&db)
                    {
                        known.remove(&db);
                        last_ms.remove(&db);
                    }
                    if let Some((sb, _)) = alloca_base(ctx, st, None, src)
                        && tracked.contains(&sb)
                    {
                        last_ms.remove(&sb);
                    }
                }
                Some("llvm.lifetime.start" | "llvm.lifetime.end") => {
                    let nopds = op.deref(ctx).get_num_operands();
                    let ptr_idx = if nopds >= 2 { 1 } else { 0 };
                    if nopds > ptr_idx
                        && let Some((base, _)) =
                            alloca_base(ctx, st, None, op.deref(ctx).get_operand(ctx, ptr_idx))
                        && tracked.contains(&base)
                    {
                        known.remove(&base);
                        last_ms.remove(&base);
                    }
                }
                _ => {
                    if Operation::is_op::<StoreOp>(op, ctx) {
                        if let Some((base, _)) =
                            alloca_base(ctx, st, None, op.deref(ctx).get_operand(ctx, 1))
                            && tracked.contains(&base)
                        {
                            known.remove(&base);
                            last_ms.remove(&base);
                        }
                    } else if Operation::is_op::<LoadOp>(op, ctx) {
                        if let Some((base, _)) =
                            alloca_base(ctx, st, None, op.deref(ctx).get_operand(ctx, 0))
                            && tracked.contains(&base)
                        {
                            last_ms.remove(&base);
                        }
                    }
                }
            }
        }
        if !xblk_srcs.is_empty() {
            known.retain(|k, v| !v.is_empty() && xblk_srcs.contains(k));
            exit_known.insert(b, known);
        }
    }
    let mut dead = 0usize;
    if forwarded > 0 || merged > 0 {
        for a in allocas {
            if let Some(ms_ops) = dead_memset_ops(ctx, st, a) {
                for op in ms_ops {
                    st.intrinsics.remove(op);
                    Operation::erase(op, ctx);
                    dead += 1;
                }
            }
        }
    }
    (forwarded, merged, dead)
}

#[cfg(test)]
mod memset_fwd_tests {
    use super::*;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::parsable::parse_from_str;
    use pliron::printable::Printable;
    use pliron_llvm::ops::{AllocaOp, CallIntrinsicOp, FuncOp};

    fn parse_fixture(body: &str, alloca_sizes: &[u64]) -> (Context, State, Ptr<Operation>, Ptr<BasicBlock>) {
        let input = format!(
            "builtin.module @m {{\n  ^b0():\n    llvm.func @t: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {{\n    ^entry(dst: llvm.ptr (0)):\n{body}\n      llvm.return\n    }}\n  }}\n"
        );
        let mut ctx = Context::new();
        let mut st = State::default();
        let op = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, &input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, &ctx).unwrap();
        let fop = crate::inline::blocks(&ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| crate::inline::ops(&ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, &ctx))
            .unwrap();
        let bb = crate::inline::blocks(&ctx, fop)[0];
        let mut ai = 0usize;
        for o in crate::inline::ops(&ctx, bb) {
            if Operation::is_op::<AllocaOp>(o, &ctx) {
                let sz = alloca_sizes[ai];
                ai += 1;
                st.allocas.insert(o.deref(&ctx).get_result(&ctx, 0), (sz, 8));
            } else if Operation::is_op::<CallIntrinsicOp>(o, &ctx) {
                let s = o.disp(&ctx).to_string();
                let nm = s.split("@\"").nth(1).and_then(|r| r.split('"').next()).unwrap().to_string();
                st.intrinsics.insert(o, nm);
            } else if Operation::get_opid(o, &ctx).to_string() == "llvm.constant" {
                let v = o.deref(&ctx).get_result(&ctx, 0);
                let s = o.disp(&ctx).to_string();
                if let Some(rest) = s.split("<builtin.integer <").nth(1)
                    && let Some(num) = rest.split(':').next()
                {
                    if let Ok(bits) = num.trim().parse::<u128>() {
                        st.consts.insert(v, ConstVal::Bits(bits));
                    } else if let Ok(sbits) = num.trim().parse::<i128>() {
                        st.consts.insert(v, ConstVal::Bits(sbits as u128));
                    }
                }
            }
        }
        (ctx, st, fop, bb)
    }

    fn count_intr(ctx: &Context, st: &State, bb: Ptr<BasicBlock>, name: &str) -> Vec<(Ptr<Operation>, Option<u64>, Option<u64>)> {
        let mut out = Vec::new();
        for op in crate::inline::ops(ctx, bb) {
            if st.intrinsics.get(op).map(|s| s.as_str()) == Some(name) {
                let a1 = const_int(ctx, st, op.deref(ctx).get_operand(ctx, 1)).map(|x| x as u64);
                let a2 = const_int(ctx, st, op.deref(ctx).get_operand(ctx, 2)).map(|x| x as u64);
                out.push((op, a1, a2));
            }
        }
        out
    }

    #[test]
    fn huffman_default_chain_collapses() {
        let (mut ctx, mut st, fop, bb) = parse_fixture(
            r#"
      z = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
      c576 = llvm.constant <builtin.integer <576: i64>> : builtin.integer i64;
      c1152 = llvm.constant <builtin.integer <1152: i64>> : builtin.integer i64;
      c1728 = llvm.constant <builtin.integer <1728: i64>> : builtin.integer i64;
      a1 = llvm.alloca [builtin.integer i8 x c576] : llvm.ptr (0);
      a2 = llvm.alloca [builtin.integer i8 x c1728] : llvm.ptr (0);
      m0 = llvm.call_intrinsic @"llvm.memset" (a1, z, c576) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
      g1 = llvm.gep <builtin.integer i8> (a2, c576)[OperandIdx(1)] : llvm.ptr (0);
      g2 = llvm.gep <builtin.integer i8> (a2, c1152)[OperandIdx(1)] : llvm.ptr (0);
      k0 = llvm.call_intrinsic @"llvm.memcpy" (a2, a1, c576) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
      k1 = llvm.call_intrinsic @"llvm.memcpy" (g1, a1, c576) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
      k2 = llvm.call_intrinsic @"llvm.memcpy" (g2, a1, c576) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
      k3 = llvm.call_intrinsic @"llvm.memcpy" (dst, a2, c1728) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
"#,
            &[576, 1728],
        );
        let dst = bb.deref(&ctx).get_argument(&ctx, 0);
        let (fw, mg, dd) = memset_fwd_fn(&mut ctx, &mut st, fop);
        assert_eq!((fw, mg, dd), (4, 2, 2), "{}", fop.disp(&ctx));
        assert!(count_intr(&ctx, &st, bb, "llvm.memcpy").is_empty());
        let ms = count_intr(&ctx, &st, bb, "llvm.memset");
        assert_eq!(ms.len(), 1);
        assert_eq!((ms[0].1, ms[0].2), (Some(0), Some(1728)));
        assert_eq!(ms[0].0.deref(&ctx).get_operand(&ctx, 0), dst);
    }

    #[test]
    fn store_invalidates_memset_fwd() {
        let (mut ctx, mut st, fop, bb) = parse_fixture(
            r#"
      z = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
      one = llvm.constant <builtin.integer <1: i8>> : builtin.integer i8;
      c8 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
      c64 = llvm.constant <builtin.integer <64: i64>> : builtin.integer i64;
      a = llvm.alloca [builtin.integer i8 x c64] : llvm.ptr (0);
      m0 = llvm.call_intrinsic @"llvm.memset" (a, z, c64) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
      g = llvm.gep <builtin.integer i8> (a, c8)[OperandIdx(1)] : llvm.ptr (0);
      llvm.store *g <- one;
      k0 = llvm.call_intrinsic @"llvm.memcpy" (dst, a, c64) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
"#,
            &[64],
        );
        let (fw, _, dd) = memset_fwd_fn(&mut ctx, &mut st, fop);
        assert_eq!((fw, dd), (0, 0));
        assert_eq!(count_intr(&ctx, &st, bb, "llvm.memcpy").len(), 1);
    }

    #[test]
    fn different_byte_does_not_coalesce_and_load_blocks_merge() {
        let (mut ctx, mut st, fop, bb) = parse_fixture(
            r#"
      z = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
      one = llvm.constant <builtin.integer <1: i8>> : builtin.integer i8;
      c16 = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
      c32 = llvm.constant <builtin.integer <32: i64>> : builtin.integer i64;
      c48 = llvm.constant <builtin.integer <48: i64>> : builtin.integer i64;
      a = llvm.alloca [builtin.integer i8 x c48] : llvm.ptr (0);
      g1 = llvm.gep <builtin.integer i8> (a, c16)[OperandIdx(1)] : llvm.ptr (0);
      g2 = llvm.gep <builtin.integer i8> (a, c32)[OperandIdx(1)] : llvm.ptr (0);
      m0 = llvm.call_intrinsic @"llvm.memset" (a, z, c16) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
      m1 = llvm.call_intrinsic @"llvm.memset" (g1, one, c16) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
      lv = llvm.load g1 : builtin.integer i8;
      m2 = llvm.call_intrinsic @"llvm.memset" (g2, one, c16) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
"#,
            &[48],
        );
        let (fw, mg, dd) = memset_fwd_fn(&mut ctx, &mut st, fop);
        assert_eq!((fw, mg, dd), (0, 0, 0));
        assert_eq!(count_intr(&ctx, &st, bb, "llvm.memset").len(), 3);
    }

    #[test]
    fn memmove_self_overlap_forwards() {
        let (mut ctx, mut st, fop, bb) = parse_fixture(
            r#"
      aa = llvm.constant <builtin.integer <170: i8>> : builtin.integer i8;
      c8 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
      c32 = llvm.constant <builtin.integer <32: i64>> : builtin.integer i64;
      c40 = llvm.constant <builtin.integer <40: i64>> : builtin.integer i64;
      c48 = llvm.constant <builtin.integer <48: i64>> : builtin.integer i64;
      a = llvm.alloca [builtin.integer i8 x c48] : llvm.ptr (0);
      m0 = llvm.call_intrinsic @"llvm.memset" (a, aa, c32) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
      g8 = llvm.gep <builtin.integer i8> (a, c8)[OperandIdx(1)] : llvm.ptr (0);
      k0 = llvm.call_intrinsic @"llvm.memmove" (g8, a, c32) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
      k1 = llvm.call_intrinsic @"llvm.memcpy" (dst, a, c40) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
"#,
            &[48],
        );
        let (fw, mg, dd) = memset_fwd_fn(&mut ctx, &mut st, fop);
        assert_eq!((fw, mg, dd), (2, 1, 1));
        let ms = count_intr(&ctx, &st, bb, "llvm.memset");
        assert_eq!(ms.len(), 1);
        assert_eq!((ms[0].1.map(|x| x as u8), ms[0].2), (Some(0xaa), Some(40)));
    }

    #[test]
    fn cross_block_heap_dst_memset_fwd_and_negatives() {
        // Soundness / disjointness proof for cross-block forwarding to a
        // non-alloca (e.g. `__rust_alloc` heap) destination:
        // 1. `a` passes `alloca_non_esc_simple`, so its address never escapes:
        //    every use through constant GEPs is a non-volatile, non-atomic
        //    Load/Store, `llvm.memset` dst, `llvm.memcpy`/`llvm.memmove`
        //    src/dst, or `llvm.lifetime.*`. Thus no call, store, or external
        //    pointer (including `dst` from `__rust_alloc`) can alias or mutate
        //    `a`, so `known[a]` stays exact across unrelated ops and branches.
        // 2. `exit_known` only propagates across unique-predecessor edges or
        //    full multi-predecessor intersections where every predecessor has
        //    already been visited in RPO; `last_ms` stays strictly per-block so
        //    dominating memsets are only erased by `dead_memset_ops` after all
        //    readers are gone.
        // 3. Each `llvm.memcpy(dst, a, len)` is replaced *in place* by a single
        //    `llvm.memset(dst, byte, len)` at the exact same program point, so
        //    no caller or thread can observe `dst` mid-copy.
        let parse_xblk = |escape_src: bool, partial: bool, volatile_cp: bool| {
            let fill_c = if partial { "c4096" } else { "c85196" };
            let esc_line = if escape_src {
                r#"      e0 = llvm.call_intrinsic @"llvm.external_touch" (a) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;"#
            } else {
                ""
            };
            let input = format!(
                r#"builtin.module @m {{
  ^b0():
    llvm.func @t: llvm.func <llvm.void (llvm.ptr (0), builtin.integer i1) variadic = false> [] {{
    ^entry(dst: llvm.ptr (0), cond: builtin.integer i1):
      z = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
      c4096 = llvm.constant <builtin.integer <4096: i64>> : builtin.integer i64;
      c85196 = llvm.constant <builtin.integer <85196: i64>> : builtin.integer i64;
      a = llvm.alloca [builtin.integer i8 x c85196] : llvm.ptr (0);
{esc_line}
      m0 = llvm.call_intrinsic @"llvm.memset" (a, z, {fill_c}) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
      llvm.cond_br if cond ^copy() else ^done()
    ^copy():
      k0 = llvm.call_intrinsic @"llvm.memcpy" (dst, a, c85196) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
      llvm.br ^done()
    ^done():
      llvm.return
    }}
  }}"#
            );
            let mut ctx = Context::new();
            let mut st = State::default();
            let op = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, &input)
                .expect("parse");
            let mop = Operation::get_op::<ModuleOp>(op, &ctx).unwrap();
            let fop = crate::inline::blocks(&ctx, mop.get_operation())
                .into_iter()
                .flat_map(|b| crate::inline::ops(&ctx, b))
                .find(|&o| Operation::is_op::<FuncOp>(o, &ctx))
                .unwrap();
            let blks = crate::inline::blocks(&ctx, fop);
            let (b0, b1) = (blks[0], blks[1]);
            let dst = b0.deref(&ctx).get_argument(&ctx, 0);
            for b in blks {
                for o in crate::inline::ops(&ctx, b) {
                    if Operation::is_op::<AllocaOp>(o, &ctx) {
                        st.allocas.insert(o.deref(&ctx).get_result(&ctx, 0), (85196, 8));
                    } else if Operation::is_op::<CallIntrinsicOp>(o, &ctx) {
                        let s = o.disp(&ctx).to_string();
                        let nm = s
                            .split("@\"")
                            .nth(1)
                            .and_then(|r| r.split('"').next())
                            .unwrap()
                            .to_string();
                        if volatile_cp && nm == "llvm.memcpy" {
                            st.volatile.insert(o);
                        }
                        st.intrinsics.insert(o, nm);
                    } else if Operation::get_opid(o, &ctx).to_string() == "llvm.constant" {
                        let v = o.deref(&ctx).get_result(&ctx, 0);
                        let s = o.disp(&ctx).to_string();
                        if let Some(rest) = s.split("<builtin.integer <").nth(1)
                            && let Some(num) = rest.split(':').next()
                            && let Ok(bits) = num.trim().parse::<u128>()
                        {
                            st.consts.insert(v, ConstVal::Bits(bits));
                        }
                    }
                }
            }
            (ctx, st, fop, b0, b1, dst)
        };

        // Positive: `memset(a, 0, 85196)` in ^entry forwards across cond_br into
        // `memcpy(heap_dst, a, 85196)` in ^copy (unique pred ^entry), leaving
        // ^entry's memset dead and erased.
        let (mut ctx, mut st, fop, b0, b1, dst) = parse_xblk(false, false, false);
        assert_eq!(memset_fwd_fn_inner(&mut ctx, &mut st, fop, false), (0, 0, 0));
        let (fw, mg, dd) = memset_fwd_fn_inner(&mut ctx, &mut st, fop, true);
        assert_eq!((fw, mg, dd), (1, 0, 1));
        assert!(count_intr(&ctx, &st, b0, "llvm.memset").is_empty());
        assert!(count_intr(&ctx, &st, b1, "llvm.memcpy").is_empty());
        let ms = count_intr(&ctx, &st, b1, "llvm.memset");
        assert_eq!(ms.len(), 1);
        assert_eq!((ms[0].1, ms[0].2), (Some(0), Some(85196)));
        assert_eq!(ms[0].0.deref(&ctx).get_operand(&ctx, 0), dst);

        // Negative: escaping alloca must NOT forward.
        let (mut ctx, mut st, fop, _, b1, _) = parse_xblk(true, false, false);
        assert_eq!(memset_fwd_fn_inner(&mut ctx, &mut st, fop, true), (0, 0, 0));
        assert_eq!(count_intr(&ctx, &st, b1, "llvm.memcpy").len(), 1);

        // Negative: partial fill must NOT forward.
        let (mut ctx, mut st, fop, _, b1, _) = parse_xblk(false, true, false);
        assert_eq!(memset_fwd_fn_inner(&mut ctx, &mut st, fop, true), (0, 0, 0));
        assert_eq!(count_intr(&ctx, &st, b1, "llvm.memcpy").len(), 1);

        // Negative: volatile memcpy must NOT forward.
        let (mut ctx, mut st, fop, _, b1, _) = parse_xblk(false, false, true);
        assert_eq!(memset_fwd_fn_inner(&mut ctx, &mut st, fop, true), (0, 0, 0));
        assert_eq!(count_intr(&ctx, &st, b1, "llvm.memcpy").len(), 1);
    }

    #[test]
    fn pw_loop_gates_partial_non_sret_in_loop() {
        use crate::inline::{blocks, ops};
        let input = r#"
        builtin.module @m {
        ^b():
          llvm.func @f: llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i1) variadic = false> [] {
          ^entry(sret_p: llvm.ptr (0), local_p: llvm.ptr (0), c: builtin.integer i1):
            llvm.br ^hdr()
          ^hdr():
            llvm.cond_br if c ^body() else ^exit()
          ^body():
            llvm.br ^hdr()
          ^exit():
            llvm.return
          }
        }
        "#;
        let ctx = &mut Context::new();
        let st = State::default();
        let (f, _) = {
            let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).unwrap();
            let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
            let f = blocks(ctx, mop.get_operation())
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
                .unwrap();
            (f, ())
        };
        let bs = blocks(ctx, f);
        let entry = bs[0];
        let sret_p = entry.deref(ctx).get_argument(ctx, 0);
        let local_p = entry.deref(ctx).get_argument(ctx, 1);
        let entry_op = ops(ctx, entry)[0];
        let body_op = ops(ctx, bs[2])[0];
        let mut dom = None;
        let mut loops = None;

        // Knob off: always allowed.
        assert!(pathwin_ok_for_with(ctx, &st, &mut dom, &mut loops, f, &[sret_p], local_p, false, &[body_op], false));
        // Partial non-sret inside loop: refused when pw_loop is on.
        assert!(!pathwin_ok_for_with(ctx, &st, &mut dom, &mut loops, f, &[sret_p], local_p, false, &[body_op], true));
        // Cache populated once.
        assert!(loops.is_some());
        // Partial sret inside loop: allowed.
        assert!(pathwin_ok_for_with(ctx, &st, &mut dom, &mut loops, f, &[sret_p], sret_p, false, &[body_op], true));
        // Full-range non-sret inside loop: allowed.
        assert!(pathwin_ok_for_with(ctx, &st, &mut dom, &mut loops, f, &[sret_p], local_p, true, &[body_op], true));
        // Partial non-sret outside loop: allowed.
        assert!(pathwin_ok_for_with(ctx, &st, &mut dom, &mut loops, f, &[sret_p], local_p, false, &[entry_op], true));
        // Writer outside loop + copy inside loop: refused.
        assert!(!pathwin_ok_for_with(ctx, &st, &mut dom, &mut loops, f, &[sret_p], local_p, false, &[entry_op, body_op], true));
    }
}
