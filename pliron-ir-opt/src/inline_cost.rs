//! Callsite-specialized callee size (`PLIRON_INLINE_SPEC=1`), LLVM's
//! `CallAnalyzer` approach: walk the callee as it would look inlined at one
//! callsite, with the site's constant arguments substituted, and count only
//! the ops that survive.
//!
//! - Values known constant: params whose actual is a constant at this site,
//!   values with a `ConstVal` fact, and results of integer arithmetic,
//!   compares, casts and selects over known values.
//! - Only live blocks count. A `cond_br`/`switch` on a known value makes
//!   only its taken edge live. A block param is known when the block has a
//!   single predecessor and that live edge passes a known value.
//! - Ops that emit no code cost nothing: slots, jumps, constants, no-op
//!   casts, freezes, lifetime/debug/assume markers, and ops that fold to a
//!   known value (including selects and branches on one).
//!
//! The raw op count (`CInfo::n`) instead sizes every callee as if no
//! callsite told it anything, so a helper called with constant arguments
//! at many sites looked as large as its general body (pulldown's
//! `HtmlWriter::write(&'static str)`).

use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::builtin::op_interfaces::BranchOpInterface;
use pliron::op::op_cast;
use pliron::operation::Operation;
use pliron::r#type::Typed;
use pliron::value::Value;
use pliron_llvm::attributes::ICmpPredicateAttr as P;
use pliron_llvm::ops::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::inline::blocks;
use crate::state::{ConstVal, State};
use crate::types::{TyK, classify};

/// Ops and calls left after specialization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpecCost {
    pub n: usize,
    pub ncalls: usize,
}

fn width(ctx: &Context, v: Value) -> Option<u32> {
    match classify(ctx, v.get_type(ctx)) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        _ => None,
    }
}

fn mask(w: u32) -> u128 {
    if w >= 128 { u128::MAX } else { (1u128 << w) - 1 }
}

fn sext(b: u128, w: u32) -> i128 {
    ((b << (128 - w)) as i128) >> (128 - w)
}

/// No code emitted for `op` itself.
fn free_op(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    Operation::is_op::<AllocaOp>(op, ctx)
        || Operation::is_op::<BrOp>(op, ctx)
        || Operation::is_op::<ConstantOp>(op, ctx)
        || Operation::is_op::<UndefOp>(op, ctx)
        || Operation::is_op::<PoisonOp>(op, ctx)
        || Operation::is_op::<BitcastOp>(op, ctx)
        || Operation::is_op::<AddrSpaceCastOp>(op, ctx)
        || Operation::is_op::<FreezeOp>(op, ctx)
        || st.intrinsics.get(op).is_some_and(|s| {
            s.starts_with("llvm.lifetime") || s.starts_with("llvm.dbg") || s == "llvm.assume"
        })
}

struct Known<'a> {
    st: &'a State,
    map: FxHashMap<Value, u128>,
}

impl Known<'_> {
    fn get(&self, v: Value) -> Option<u128> {
        if let Some(&k) = self.map.get(&v) {
            return Some(k);
        }
        match self.st.consts.get(v)? {
            ConstVal::Bits(b) => Some(*b),
            ConstVal::Zero => Some(0),
            _ => None,
        }
    }
}

/// The value `op`'s single integer result folds to, given `k`.
fn eval(ctx: &Context, k: &Known, op: Ptr<Operation>) -> Option<u128> {
    let o = op.deref(ctx);
    if o.get_num_results() != 1 {
        return None;
    }
    let r = o.get_result(ctx, 0);
    let rw = width(ctx, r)?;
    let a: Vec<Value> = o.operands(ctx).collect();
    macro_rules! is {
        ($t:ty) => {
            Operation::is_op::<$t>(op, ctx)
        };
    }
    if let Some(sel) = Operation::get_op::<SelectOp>(op, ctx) {
        let _ = sel;
        let c = k.get(*a.first()?)?;
        return k.get(if c & 1 != 0 { a[1] } else { a[2] }).map(|x| x & mask(rw));
    }
    if is!(ZExtOp) || is!(TruncOp) || is!(SExtOp) {
        let w = width(ctx, a[0])?;
        let x = k.get(a[0])? & mask(w);
        return Some(if is!(SExtOp) { (sext(x, w) as u128) & mask(rw) } else { x & mask(rw) });
    }
    if let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx) {
        let w = width(ctx, a[0])?;
        let (x, y) = (k.get(a[0])? & mask(w), k.get(a[1])? & mask(w));
        let (sx, sy) = (sext(x, w), sext(y, w));
        return Some(u128::from(match ic.predicate(ctx) {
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
        }));
    }
    if a.len() != 2 {
        return None;
    }
    let m = mask(rw);
    let x = k.get(a[0]).map(|v| v & m);
    let y = k.get(a[1]).map(|v| v & m);
    // Absorbing operands fold without the other side.
    if is!(AndOp) && (x == Some(0) || y == Some(0)) {
        return Some(0);
    }
    if is!(MulOp) && (x == Some(0) || y == Some(0)) {
        return Some(0);
    }
    if is!(OrOp) && (x == Some(m) || y == Some(m)) {
        return Some(m);
    }
    let (x, y) = (x?, y?);
    let sh = |y: u128| (y < rw as u128).then_some(y as u32);
    Some(
        if is!(AddOp) {
            x.wrapping_add(y)
        } else if is!(SubOp) {
            x.wrapping_sub(y)
        } else if is!(MulOp) {
            x.wrapping_mul(y)
        } else if is!(AndOp) {
            x & y
        } else if is!(OrOp) {
            x | y
        } else if is!(XorOp) {
            x ^ y
        } else if is!(ShlOp) {
            x << sh(y)?
        } else if is!(LShrOp) {
            x >> sh(y)?
        } else if is!(AShrOp) {
            (sext(x, rw) >> sh(y)?) as u128
        } else {
            return None;
        } & m,
    )
}

/// Successor edges of terminator `t` that stay live given `k`, with the
/// operands each passes.
fn live_edges(ctx: &Context, k: &Known, t: Ptr<Operation>) -> Vec<(Ptr<BasicBlock>, Vec<Value>)> {
    if let Some(cb) = Operation::get_op::<CondBrOp>(t, ctx) {
        let c = k.get(t.deref(ctx).get_operand(ctx, 0));
        let td = (t.deref(ctx).get_successor(ctx, 0), cb.get_true_dest_operands(ctx));
        let fd = (t.deref(ctx).get_successor(ctx, 1), cb.get_false_dest_operands(ctx));
        return match c {
            Some(c) if c & 1 != 0 => vec![td],
            Some(_) => vec![fd],
            None => vec![td, fd],
        };
    }
    if let Some(sw) = Operation::get_op::<SwitchOp>(t, ctx) {
        let c = t.deref(ctx).get_operand(ctx, 0);
        let cases = sw.cases(ctx);
        if let (Some(kv), Some(w)) = (k.get(c), width(ctx, c)) {
            let m = mask(w);
            return match cases.iter().find(|x| x.value.value().to_u128() & m == kv & m) {
                Some(x) => vec![(x.dest, x.dest_opds.clone())],
                None => vec![(sw.default_dest(ctx), sw.default_dest_operands(ctx))],
            };
        }
        let mut v = vec![(sw.default_dest(ctx), sw.default_dest_operands(ctx))];
        v.extend(cases.into_iter().map(|x| (x.dest, x.dest_opds)));
        return v;
    }
    let o = Operation::get_op_dyn(t, ctx);
    let br = op_cast::<dyn BranchOpInterface>(&*o);
    t.deref(ctx)
        .successors(ctx)
        .enumerate()
        .map(|(i, s)| (s, br.map(|b| b.successor_operands(ctx, i)).unwrap_or_default()))
        .collect()
}

/// `callee`'s surviving ops and calls when called with `actuals`.
pub fn spec_cost(ctx: &Context, st: &State, callee: Ptr<Operation>, actuals: &[Value]) -> SpecCost {
    // `PLIRON_INLINE_SPECMEM=1` (opt-in): store-to-load constant
    // forwarding through non-escaped slots — see `cost_of`.
    cost_of(ctx, st, callee, actuals, None, crate::env_is("PLIRON_INLINE_SPECMEM", "1"))
}

/// [`spec_cost`] with the memory forwarding explicit: the testable entry
/// (the `PLIRON_INLINE_SPECMEM` environment is process-wide, so a unit
/// test cannot toggle it without racing the other tests).
pub fn spec_cost_mem(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    specmem: bool,
) -> SpecCost {
    cost_of(ctx, st, callee, actuals, None, specmem)
}

/// `p` resolved to (alloca, constant byte offset): a plain alloca or a
/// constant-offset `getelementptr`/`bitcast` chain on one.
fn slot_base(ctx: &Context, st: &State, mut p: Value, alias: &FxHashMap<Value, Value>) -> Option<(Value, i64)> {
    let mut off: i64 = 0;
    for _ in 0..16 {
        if st.allocas.contains(p) {
            return Some((p, off));
        }
        if let Some(&a) = alias.get(&p) {
            p = a;
            continue;
        }
        let op = p.defining_op()?;
        if Operation::is_op::<BitcastOp>(op, ctx) {
            p = op.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        if Operation::is_op::<GetElementPtrOp>(op, ctx) {
            off = off.checked_add(crate::sroa::gep_offset(ctx, st, op)?)?;
            p = op.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        return None;
    }
    None
}

/// `p` reaches an alloca through any gep/bitcast chain (constant or not):
/// the escape scan's version of [`slot_base`], returning the base.
fn reaches_alloca(ctx: &Context, st: &State, mut p: Value, alias: &FxHashMap<Value, Value>) -> Option<Value> {
    for _ in 0..16 {
        if st.allocas.contains(p) {
            return Some(p);
        }
        if let Some(&a) = alias.get(&p) {
            p = a;
            continue;
        }
        let op = p.defining_op()?;
        if !(Operation::is_op::<GetElementPtrOp>(op, ctx) || Operation::is_op::<BitcastOp>(op, ctx)) {
            return None;
        }
        p = op.deref(ctx).get_operand(ctx, 0);
    }
    None
}

/// `p` is a local slot's address: an `alloca`, or a constant-offset
/// `getelementptr`/`bitcast` chain on one.
fn slot_addr(ctx: &Context, st: &State, mut p: Value) -> bool {
    for _ in 0..4 {
        if st.allocas.contains(p) {
            return true;
        }
        let Some(op) = p.defining_op() else { return false };
        if !(Operation::is_op::<GetElementPtrOp>(op, ctx) || Operation::is_op::<BitcastOp>(op, ctx)) {
            return false;
        }
        p = op.deref(ctx).get_operand(ctx, 0);
    }
    false
}

/// The callee's size as the code generator will see it, with no callsite
/// knowledge (`PLIRON_INLINE_LEAN`): [`spec_cost`]'s walk (constant
/// branches folded, marker ops free), and additionally nothing for
///
/// - loads and stores whose address is a local slot (the CLIF pipeline
///   promotes them: the IR-level SROA leaves an `Option<(ptr, Layout)>`
///   temporary as three slots written on one path and read on the next);
/// - pure ops whose result nothing live reads (rustc's layout
///   preconditions leave compares nobody branches on).
///
/// The inliner's own count is of raw ops, which is five to ten times the
/// machine code for std's thin wrappers: `drop_glue::<RawVec<u8>>` is 63
/// ops and ten instructions, `if cap != 0 { __rust_dealloc(ptr, cap, 1) }`.
pub fn lean_cost(ctx: &Context, st: &State, callee: Ptr<Operation>, pure: &crate::cleanup::Pure) -> SpecCost {
    cost_of(ctx, st, callee, &[], Some(pure), crate::env_is("PLIRON_INLINE_SPECMEM", "1"))
}

fn cost_of(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    lean: Option<&crate::cleanup::Pure>,
    specmem: bool,
) -> SpecCost {
    let bs = blocks(ctx, callee);
    let Some(&entry) = bs.first() else { return SpecCost::default() };
    let mut k = Known { st, map: FxHashMap::default() };
    for (p, a) in entry.deref(ctx).arguments(ctx).zip(actuals) {
        if let Some(v) = k.get(*a) {
            k.map.insert(p, v);
        }
    }
    // Predecessor counts over the whole CFG: a block param is only known
    // through a block's sole edge (back edges keep loop headers unknown).
    // `specmem` (opt-in `PLIRON_INLINE_SPECMEM=1`, threaded in as a
    // parameter so tests can exercise it — the environment is
    // process-wide): memory-carried constants fold like SSA ones.
    let mut npred: FxHashMap<Ptr<BasicBlock>, usize> = FxHashMap::default();
    for &b in &bs {
        for op in b.deref(ctx).iter(ctx) {
            for s in op.deref(ctx).successors(ctx) {
                *npred.entry(s).or_default() += 1;
            }
            if let Some(&(l, _)) = st.invokes.get(op) {
                *npred.entry(l).or_default() += 1;
            }
        }
    }
    // Block-param aliases: rustc's MIR lowering threads allocas through
    // block arguments (`entry` allocates, then brs to a block taking the
    // slot pointers as params), which hides the slot from `slot_base`.
    // A param of a single-predecessor block is exactly the value the one
    // incoming edge carries — resolve through it. Sound regardless of
    // constants: this is control-flow structure, not value knowledge.
    let mut alias: FxHashMap<Value, Value> = FxHashMap::default();
    if specmem {
        for &b in &bs {
            for op in b.deref(ctx).iter(ctx) {
                if op.deref(ctx).get_num_successors() == 0 {
                    continue;
                }
                let o = Operation::get_op_dyn(op, ctx);
                let Some(br) = op_cast::<dyn BranchOpInterface>(&*o) else { continue };
                for i in 0..op.deref(ctx).get_num_successors() {
                    let s = op.deref(ctx).get_successor(ctx, i);
                    if npred.get(&s).copied() != Some(1) {
                        continue;
                    }
                    for (prm, a) in s.deref(ctx).arguments(ctx).zip(br.successor_operands(ctx, i)) {
                        if prm != a {
                            alias.entry(prm).or_insert(a);
                        }
                    }
                }
            }
        }
    }
    // Allocas whose address escapes a direct load/store/gep/bitcast use
    // (a call operand, a stored value, a phi input, ...) are not tracked:
    // anything may clobber them.
    let mut escaped: FxHashSet<Value> = FxHashSet::default();
    for &b in &bs {
        for op in b.deref(ctx).iter(ctx) {
            if !specmem {
                continue;
            }
            // Control-flow ops hand values to successor blocks as params;
            // the hand-off itself escapes nothing — every downstream use
            // of the param is scanned through `alias` (this is exactly the
            // case the alias resolution exists for: MIR lowering threads
            // the hasher-state allocas through block arguments).
            if op.deref(ctx).get_num_successors() > 0 {
                continue;
            }
            let is_gep = Operation::is_op::<GetElementPtrOp>(op, ctx)
                || Operation::is_op::<BitcastOp>(op, ctx);
            let is_load = Operation::is_op::<LoadOp>(op, ctx);
            let is_store = Operation::is_op::<StoreOp>(op, ctx);
            for i in 0..op.deref(ctx).get_num_operands() {
                let v = op.deref(ctx).get_operand(ctx, i);
                let benign = (is_load && i == 0)
                    || (is_store && i == 1)
                    || (is_gep && i == 0)
                    || st.intrinsics.get(op).is_some_and(|n| {
                        matches!(
                            n.as_str(),
                            "llvm.memcpy" | "llvm.memmove" | "llvm.memset"
                        ) || n.starts_with("llvm.lifetime")
                            || n.starts_with("llvm.dbg")
                    });
                if !benign && let Some(base) = reaches_alloca(ctx, st, v, &alias) {
                    escaped.insert(base);
                }
            }
        }
    }
    // Store-to-load forwarding through untracked-escape local slots:
    // (alloca, byte offset, bit width) -> value. The callee's own constant
    // initialization (a fresh hasher's `len = 0`, a tag, a discriminant)
    // is invisible to the SSA-value walk because it round-trips through
    // memory; post-inline SROA undoes exactly that round-trip, so the
    // branches it controls really do fold — std `hash_one`'s SipHash tail
    // machinery is ~2/3 of the raw op count and all of it dies.
    let mut mem: FxHashMap<(Value, i64, u32), u128> = FxHashMap::default();
    // PLIRON_INLINE_COSTTRACE=<substr>: per-callee walk counters.
    static COSTTRACE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let trace = COSTTRACE.get_or_init(|| crate::env_get("PLIRON_INLINE_COSTTRACE").unwrap_or_default().to_string());
    let tracing = !trace.is_empty()
        && st.funcs.iter().find(|(_, f)| f.op == callee).is_some_and(|(n, _)| n.contains(trace.as_str()));
    let fname = if tracing {
        st.funcs.iter().find(|(_, f)| f.op == callee).map(|(n, _)| n.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    let (mut n_memcpy, mut n_dissolved, mut n_fwd, mut n_stored) = (0usize, 0usize, 0usize, 0usize);
    let mut live: FxHashSet<Ptr<BasicBlock>> = [entry].into_iter().collect();
    let mut cost = SpecCost::default();
    // `lean`: the counted pure ops, in visit order, for the dead-op pass.
    let mut counted: Vec<Ptr<Operation>> = Vec::new();
    // Layout order approximates RPO; a block first reached by a later
    // block's edge (a back edge) is visited in a second sweep.
    let mut done: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    loop {
        let mut progressed = false;
        for &b in &bs {
            if !live.contains(&b) || done.contains(&b) {
                continue;
            }
            done.insert(b);
            progressed = true;
            for op in b.deref(ctx).iter(ctx) {
                if let Some(&(l, _)) = st.invokes.get(op) {
                    live.insert(l);
                }
                let is_term = op.deref(ctx).get_num_successors() > 0
                    || Operation::is_op::<ReturnOp>(op, ctx)
                    || Operation::is_op::<UnreachableOp>(op, ctx);
                if is_term {
                    let edges = live_edges(ctx, &k, op);
                    let folded = edges.len() < op.deref(ctx).get_num_successors();
                    if !free_op(ctx, st, op) && !folded {
                        cost.n += 1;
                    }
                    for (s, opds) in edges {
                        live.insert(s);
                        if npred.get(&s).copied() == Some(1) {
                            for (p, a) in s.deref(ctx).arguments(ctx).zip(opds) {
                                if let Some(v) = k.get(a) {
                                    k.map.insert(p, v);
                                }
                            }
                        }
                    }
                    continue;
                }
                if free_op(ctx, st, op) {
                    continue;
                }
                // memcpy/memmove between non-escaped slots copies the
                // tracked entries across (rustc's MIR lowering moves
                // aggregates like the hasher state through a chain of
                // temporary copies before the initialized one reaches its
                // final slot; memcpyopt/SROA dissolve the chain after
                // inlining, so the copy itself is no code). memset just
                // clobbers. An unresolvable copy kills the destination's
                // entries: it may write anything.
                if specmem
                    && matches!(
                        st.intrinsics.get(op).map(|n| n.as_str()),
                        Some("llvm.memcpy" | "llvm.memmove" | "llvm.memset")
                    )
                {
                    let is_set = st.intrinsics.get(op).map(|n| n.as_str()) == Some("llvm.memset");
                    let d = op.deref(ctx).get_operand(ctx, 0);
                    let src = op.deref(ctx).get_operand(ctx, 1);
                    let len = op.deref(ctx).get_operand(ctx, 2);
                    let len = k.get(len).map(|l| l as i64);
                    let ds = slot_base(ctx, st, d, &alias);
                    let ss = slot_base(ctx, st, src, &alias);
                    let mut dissolved = false;
                    if let Some((db, doff)) = ds {
                        if !escaped.contains(&db) {
                            match (len, is_set) {
                                (Some(l), _) => {
                                    let bytes = |wb: u32| (i64::from(wb) + 7) / 8;
                                    let snap: Vec<((Value, i64, u32), u128)> =
                                        mem.iter().map(|(&k, &v)| (k, v)).collect();
                                    mem.retain(|&(b, o, w), _| {
                                        b != db || o + bytes(w) <= doff || o >= doff + l
                                    });
                                    if !is_set && let Some((sb, soff)) = ss {
                                        if !escaped.contains(&sb) {
                                            for ((b, o, w), v) in snap {
                                                if b == sb && o >= soff && o + bytes(w) <= soff + l {
                                                    mem.insert((db, o - soff + doff, w), v);
                                                }
                                            }
                                        }
                                        dissolved = true;
                                    } else if is_set {
                                        dissolved = true;
                                    }
                                }
                                (None, _) => {
                                    mem.retain(|&(b, _, _), _| b != db);
                                }
                            }
                        }
                    } else if let Some(base) = reaches_alloca(ctx, st, d, &alias) {
                        mem.retain(|&(b, _, _), _| b != base);
                    }
                    n_memcpy += 1;
                    if dissolved {
                        n_dissolved += 1;
                        continue;
                    }
                    if tracing {
                        tracing::info!(
                            target: "pliron::inline_cost",
                            "costtrace-memcpy {fname}: ds={:?} ss={:?} len={:?} esc_d={}",
                            ds, ss, len, ds.is_some_and(|(b, _)| escaped.contains(&b))
                        );
                    }
                }
                // Store-to-load forwarding through non-escaped slots (see
                // `mem` above): a forwarded load is no code at all — the
                // constant replaces it — so it folds like `eval` does.
                if specmem && Operation::is_op::<LoadOp>(op, ctx) && !st.volatile.contains(op) {
                    let addr = op.deref(ctx).get_operand(ctx, 0);
                    if let Some((base, off)) = slot_base(ctx, st, addr, &alias) {
                        let r = op.deref(ctx).get_result(ctx, 0);
                        if let Some(wb) = width(ctx, r)
                            && let Some(&v) = mem.get(&(base, off, wb))
                        {
                            k.map.insert(r, v);
                            n_fwd += 1;
                            continue;
                        }
                    }
                }
                if specmem && Operation::is_op::<StoreOp>(op, ctx) && !st.volatile.contains(op) {
                    let val = op.deref(ctx).get_operand(ctx, 0);
                    let addr = op.deref(ctx).get_operand(ctx, 1);
                    let bytes = |wb: u32| (i64::from(wb) + 7) / 8;
                    if let Some((base, off)) = slot_base(ctx, st, addr, &alias) {
                        if !escaped.contains(&base) {
                            let mine = crate::types::size_align(ctx, val.get_type(ctx)).0.max(1) as i64;
                            // A store of anything overlapping retires the
                            // entries it covers, then a known value records.
                            mem.retain(|&(b, o, w), _| {
                                b != base || o + bytes(w) <= off || o >= off + mine
                            });
                            if let Some(wb) = width(ctx, val)
                                && let Some(v) = k.get(val)
                            {
                                mem.insert((base, off, wb), v & mask(wb));
                                n_stored += 1;
                            }
                        }
                    } else if let Some(base) = reaches_alloca(ctx, st, addr, &alias) {
                        // A store through a variable offset of the slot:
                        // anything it holds may be clobbered.
                        mem.retain(|&(b, _, _), _| b != base);
                    }
                }
                if let Some(v) = eval(ctx, &k, op) {
                    let r = op.deref(ctx).get_result(ctx, 0);
                    k.map.insert(r, v);
                    continue;
                }
                if let Some(pure) = lean {
                    let slot_mem = (Operation::is_op::<LoadOp>(op, ctx)
                        && !st.volatile.contains(op)
                        && slot_addr(ctx, st, op.deref(ctx).get_operand(ctx, 0)))
                        || (Operation::is_op::<StoreOp>(op, ctx)
                            && !st.volatile.contains(op)
                            && slot_addr(ctx, st, op.deref(ctx).get_operand(ctx, 1)));
                    if slot_mem {
                        continue;
                    }
                    if pure.erasable(ctx, st, op) && op.deref(ctx).get_num_results() == 1 {
                        counted.push(op);
                    }
                }
                cost.n += 1;
                if Operation::is_op::<CallOp>(op, ctx) {
                    cost.ncalls += 1;
                }
            }
        }
        if !progressed {
            break;
        }
    }
    if tracing {
        tracing::info!(
            target: "pliron::inline_cost",
            "costtrace {fname}: n={} ncalls={} memcpy={n_memcpy}/{n_dissolved} fwd={n_fwd} stored={n_stored} escaped={} live={}/{} specmem={specmem}",
            cost.n, cost.ncalls, escaped.len(), live.len(), bs.len()
        );
    }
    // Dead pure ops, users before definitions (visit order is close to
    // dominance order; a use around a loop is missed and stays counted).
    let mut dead: FxHashSet<Ptr<Operation>> = FxHashSet::default();
    for &op in counted.iter().rev() {
        let r = op.deref(ctx).get_result(ctx, 0);
        if r.uses_iter(ctx).all(|u| dead.contains(&u.user_op())) {
            dead.insert(op);
            cost.n = cost.n.saturating_sub(1);
        }
    }
    cost
}
