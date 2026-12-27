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
    /// Subset of `ncalls` whose callee is marked noreturn (`panic_*`, etc.).
    pub noret_calls: usize,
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

/// True for calls whose costing weight should be waived when
/// `PLIRON_INLINE_NOOPCALL=1` is enabled:
/// 1. Known no-op external marker symbols whose contract guarantees zero
///    observable behavior (the `__rust_no_alloc_shim_is_unstable*` family), or
/// 2. Non-preemptible in-CGU functions whose single-block body contains only
///    non-emitting ops (`free_op`) and a zero-operand `llvm.return`.
///
/// Costing waiver only: does not remove the call (the linker reference stays).
pub(crate) fn is_noop_callee(ctx: &Context, st: &State, sym: &str) -> bool {
    if sym.contains("___rust_no_alloc_shim_is_unstable") {
        return true;
    }
    let Some(fi) = st.funcs.get(sym) else {
        return false;
    };
    if fi.linkage == cranelift_module::Linkage::Preemptible || !crate::has_body(ctx, fi.op) {
        return false;
    }
    let mut blks = blocks(ctx, fi.op).into_iter();
    let Some(entry) = blks.next() else {
        return false;
    };
    if blks.next().is_some() {
        return false;
    }
    for op in entry.deref(ctx).iter(ctx) {
        if Operation::is_op::<ReturnOp>(op, ctx) {
            return op.deref(ctx).get_num_operands() == 0;
        }
        if !free_op(ctx, st, op) {
            return false;
        }
    }
    false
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
type EdgeList = smallvec::SmallVec<[(Ptr<BasicBlock>, smallvec::SmallVec<[Value; 2]>); 2]>;

fn live_edges(ctx: &Context, k: &Known, t: Ptr<Operation>) -> EdgeList {
    let mut out = EdgeList::new();
    if Operation::is_op::<BrOp>(t, ctx) {
        let o = t.deref(ctx);
        out.push((
            o.get_successor(ctx, 0),
            o.operands(ctx).collect(),
        ));
        return out;
    }
    if let Some(cb) = Operation::get_op::<CondBrOp>(t, ctx) {
        match k.get(t.deref(ctx).get_operand(ctx, 0)) {
            Some(c) if c & 1 != 0 => out.push((
                t.deref(ctx).get_successor(ctx, 0),
                smallvec::SmallVec::from_vec(cb.get_true_dest_operands(ctx)),
            )),
            Some(_) => out.push((
                t.deref(ctx).get_successor(ctx, 1),
                smallvec::SmallVec::from_vec(cb.get_false_dest_operands(ctx)),
            )),
            None => {
                out.push((
                    t.deref(ctx).get_successor(ctx, 0),
                    smallvec::SmallVec::from_vec(cb.get_true_dest_operands(ctx)),
                ));
                out.push((
                    t.deref(ctx).get_successor(ctx, 1),
                    smallvec::SmallVec::from_vec(cb.get_false_dest_operands(ctx)),
                ));
            }
        }
        return out;
    }
    if let Some(sw) = Operation::get_op::<SwitchOp>(t, ctx) {
        let c = t.deref(ctx).get_operand(ctx, 0);
        let cases = sw.cases(ctx);
        if let (Some(kv), Some(w)) = (k.get(c), width(ctx, c)) {
            let m = mask(w);
            match cases.iter().find(|x| x.value.value().to_u128() & m == kv & m) {
                Some(x) => out.push((x.dest, smallvec::SmallVec::from_slice(&x.dest_opds))),
                None => out.push((
                    sw.default_dest(ctx),
                    smallvec::SmallVec::from_vec(sw.default_dest_operands(ctx)),
                )),
            }
            return out;
        }
        out.push((
            sw.default_dest(ctx),
            smallvec::SmallVec::from_vec(sw.default_dest_operands(ctx)),
        ));
        out.extend(cases.into_iter().map(|x| (x.dest, smallvec::SmallVec::from_vec(x.dest_opds))));
        return out;
    }
    let o = Operation::get_op_dyn(t, ctx);
    let br = op_cast::<dyn BranchOpInterface>(&*o);
    out.extend(t.deref(ctx).successors(ctx).enumerate().map(|(i, s)| {
        (
            s,
            br.map(|b| smallvec::SmallVec::from_vec(b.successor_operands(ctx, i)))
                .unwrap_or_default(),
        )
    }));
    out
}

/// `callee`'s surviving ops and calls when called with `actuals`.
pub fn spec_cost(ctx: &Context, st: &State, callee: Ptr<Operation>, actuals: &[Value]) -> SpecCost {
    // `PLIRON_INLINE_SPECMEM=1` (opt-in): store-to-load constant
    // forwarding through non-escaped slots — see `cost_of`.
    spec_cost_mem(ctx, st, callee, actuals, crate::env_is("PLIRON_INLINE_SPECMEM", "1"))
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
    spec_cost_mem_with(ctx, st, callee, actuals, &ref_setup(ctx, st, callee, specmem))
}

/// [`spec_cost_mem`] with the callee's [`RefSetup`] precomputed — the
/// inliner's per-site calls reuse a memoized one.
pub fn spec_cost_mem_with(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    setup: &RefSetup,
) -> SpecCost {
    cost_of(ctx, st, callee, actuals, None, &[], setup)
}

/// One constant byte the caller left in a stack slot whose address a call
/// passes: `(argument index, byte offset from the argument, value)`.
pub type RefConst = (usize, i64, u8);

/// Bytes per by-reference argument [`ref_consts`] reports.
const REF_WINDOW: i64 = 64;
/// Ops and blocks of straight-line caller code [`ref_consts`] interprets
/// ahead of the call.
pub const REF_SCAN_OPS: usize = 256;
const REF_SCAN_BLOCKS: usize = 16;
/// Largest constant-length copy or fill [`ref_consts`] follows.
const REF_COPY_MAX: i64 = 128;

/// [`spec_cost`] for a site that also passes constants by reference
/// (`PLIRON_INLINE_SPECREF`): `refs` are the constant bytes [`ref_consts`]
/// found behind the pointer arguments. A callee load of those bytes folds
/// like a constant argument does, until the callee writes them or hands the
/// pointer to a call. Local-slot forwarding (`PLIRON_INLINE_SPECMEM`) is on
/// for the walk: a by-reference configuration is usually copied to a slot.
pub fn spec_cost_ref(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    refs: &[RefConst],
) -> SpecCost {
    spec_cost_ref_with(ctx, st, callee, actuals, refs, &ref_setup(ctx, st, callee, true))
}

/// [`spec_cost_ref`] with the callee's [`RefSetup`] precomputed.
pub fn spec_cost_ref_with(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    refs: &[RefConst],
    setup: &RefSetup,
) -> SpecCost {
    debug_assert!(setup.specmem, "spec_cost_ref walks with specmem on");
    cost_of_ref(ctx, st, callee, actuals, None, refs, setup, true)
}

/// The constant bytes a call's pointer arguments address when the call
/// runs, as far as the caller's straight-line code just ahead of it shows.
///
/// The blocks that reach the call through single-successor jumps into
/// single-predecessor blocks (what inlining a constructor leaves behind)
/// are interpreted in order, at most [`REF_SCAN_OPS`] ops of them: integer
/// ops over known values fold, a block parameter is its one incoming
/// argument, and local stack slots are tracked byte by byte through
/// constant stores, loads, constant-length `memcpy`/`memset` and loads and
/// copies out of immutable globals. winnow builds a combinator's
/// configuration (`take_while(0.., (b' ', b'\t'))`: a range and a byte set)
/// in one slot, copies it to a second and passes that slot's address to the
/// closure, whose `match (start, end)` then picks one of four scan loops.
///
/// A cost-model input only. A slot's bytes are dropped when a call receives
/// its address or once its address has been stored somewhere, but nothing
/// here is a proof: it estimates what the simplifier folds after inlining
/// and must never justify a transformation.
pub fn ref_consts(
    ctx: &Context,
    st: &State,
    images: &mut crate::constload::ImageCache,
    call: Ptr<Operation>,
    args: &[Value],
) -> Vec<RefConst> {
    ref_consts_in(ctx, st, images, call, args, REF_SCAN_OPS, false)
}

/// [`ref_consts`] with its budget as an argument (`max_ops` ops, a
/// sixteenth as many blocks). With `branches`, the chain also goes back
/// through a block that ends in a conditional branch or a switch: a block
/// with one predecessor is entered from that predecessor alone, whatever
/// else the predecessor may jump to, so what the chain left in a slot is
/// there on the edge taken. The call inside the inlined body of a
/// combinator sits behind that body's own tests.
pub fn ref_consts_in(
    ctx: &Context,
    st: &State,
    images: &mut crate::constload::ImageCache,
    call: Ptr<Operation>,
    args: &[Value],
    max_ops: usize,
    branches: bool,
) -> Vec<RefConst> {
    let mut out: Vec<RefConst> = Vec::new();
    let Some(cb) = call.deref(ctx).get_parent_block() else { return out };
    let max_blocks = (max_ops / (REF_SCAN_OPS / REF_SCAN_BLOCKS)).max(1);
    // The straight-line chain ending in the call's block, last block first,
    // and each parameter's one incoming argument.
    let mut chain = vec![cb];
    let mut on_chain: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    on_chain.insert(cb);
    let mut alias: FxHashMap<Value, Value> = FxHashMap::default();
    let mut nops = 0usize;
    let mut b = cb;
    while chain.len() < max_blocks {
        if b.num_preds(ctx) != 1 {
            break;
        }
        let p = b.get_pred(ctx, 0);
        if on_chain.contains(&p) {
            break;
        }
        let Some(t) = p.deref(ctx).get_terminator(ctx) else { break };
        if (t.deref(ctx).get_num_successors() != 1 && !branches) || st.invokes.contains(t) {
            break;
        }
        nops += p.deref(ctx).iter(ctx).take(max_ops + 1).count();
        if nops > max_ops {
            break;
        }
        let o = Operation::get_op_dyn(t, ctx);
        if let Some(br) = op_cast::<dyn BranchOpInterface>(&*o) {
            // One edge from `p` (one predecessor use): find it.
            let Some(si) = t.deref(ctx).successors(ctx).position(|x| x == b) else { break };
            for (prm, a) in b.deref(ctx).arguments(ctx).zip(br.successor_operands(ctx, si)) {
                if prm != a {
                    alias.insert(prm, a);
                }
            }
        } else if t.deref(ctx).get_num_successors() != 1 {
            break;
        }
        chain.push(p);
        on_chain.insert(p);
        b = p;
    }
    // Which slot each pointer argument addresses.
    let targets: Vec<(usize, Value, i64)> = args
        .iter()
        .enumerate()
        .filter_map(|(i, &a)| slot_base(ctx, st, a, &alias).map(|(slot, off)| (i, slot, off)))
        .collect();
    if targets.is_empty() {
        return out;
    }
    let mut k = Known { st, map: FxHashMap::default() };
    let mut mem: FxHashMap<(Value, i64), u8> = FxHashMap::default();
    // Slots whose address was stored somewhere: any call or store through
    // an unresolved pointer may write them.
    let mut escaped: FxHashSet<Value> = FxHashSet::default();
    let mut budget = max_ops;
    'walk: for &blk in chain.iter().rev() {
        // A parameter of a chain block is its one incoming argument.
        let known: Vec<(Value, u128)> = blk
            .deref(ctx)
            .arguments(ctx)
            .filter_map(|prm| Some((prm, k.get(*alias.get(&prm)?)?)))
            .collect();
        k.map.extend(known);
        for op in blk.deref(ctx).iter(ctx) {
            if op == call {
                break 'walk;
            }
            if budget == 0 {
                // The call's own block is longer than the budget: what its
                // unread part does to the slots is unknown.
                return out;
            }
            budget -= 1;
            let nopds = op.deref(ctx).get_num_operands();
            let opd = |i: usize| op.deref(ctx).get_operand(ctx, i);
            if let Some(name) = st.intrinsics.get(op).map(|s| s.as_str()) {
                if name.starts_with("llvm.dbg") || name == "llvm.assume" {
                    continue;
                }
                let copy = matches!(name, "llvm.memcpy" | "llvm.memmove");
                if !(copy || name == "llvm.memset") || nopds < 3 {
                    // Lifetime markers end what a slot held; any other
                    // intrinsic may write the slots it is handed.
                    for i in 0..nopds {
                        if let Some(base) = reaches_alloca(ctx, st, opd(i), &alias) {
                            mem.retain(|&(s, _), _| s != base);
                        }
                    }
                    continue;
                }
                let (d, src) = (opd(0), opd(1));
                let len = match st.consts.get(opd(2)) {
                    Some(ConstVal::Bits(l)) => i64::try_from(*l).ok(),
                    Some(ConstVal::Zero) => Some(0),
                    _ => None,
                }
                .filter(|l| (0..=REF_COPY_MAX).contains(l));
                let (Some((db, doff)), Some(l)) = (slot_base(ctx, st, d, &alias), len) else {
                    if let Some(base) = reaches_alloca(ctx, st, d, &alias) {
                        mem.retain(|&(s, _), _| s != base);
                    } else {
                        mem.retain(|&(s, _), _| !escaped.contains(&s));
                    }
                    continue;
                };
                let bytes: Vec<Option<u8>> = if !copy {
                    let fill = k.get(src).map(|v| v as u8);
                    vec![fill; l as usize]
                } else if let Some((sb, soff)) = slot_base(ctx, st, src, &alias) {
                    (0..l).map(|i| mem.get(&(sb, soff + i)).copied()).collect()
                } else if let Some((sym, soff)) = crate::constload::sym_off(ctx, st, src) {
                    global_bytes(ctx, st, images, &sym, soff, l)
                } else {
                    vec![None; l as usize]
                };
                for (i, byte) in bytes.into_iter().enumerate() {
                    match byte {
                        Some(v) => mem.insert((db, doff + i as i64), v),
                        None => mem.remove(&(db, doff + i as i64)),
                    };
                }
                continue;
            }
            if Operation::is_op::<CallOp>(op, ctx) || st.invokes.contains(op) {
                for i in 0..nopds {
                    if let Some(base) = reaches_alloca(ctx, st, opd(i), &alias) {
                        escaped.insert(base);
                    }
                }
                mem.retain(|&(s, _), _| !escaped.contains(&s));
                continue;
            }
            if Operation::is_op::<StoreOp>(op, ctx) {
                let (val, addr) = (opd(0), opd(1));
                if let Some(base) = reaches_alloca(ctx, st, val, &alias) {
                    escaped.insert(base);
                }
                let Some((base, off)) = slot_base(ctx, st, addr, &alias) else {
                    if let Some(base) = reaches_alloca(ctx, st, addr, &alias) {
                        mem.retain(|&(s, _), _| s != base);
                    } else {
                        mem.retain(|&(s, _), _| !escaped.contains(&s));
                    }
                    continue;
                };
                let sz = crate::types::size_align(ctx, val.get_type(ctx)).0.max(1) as i64;
                let bits = if st.volatile.contains(op) || sz > 16 { None } else { k.get(val) };
                for i in 0..sz {
                    match bits {
                        Some(v) => mem.insert((base, off + i), (v >> (8 * i as u32)) as u8),
                        None => mem.remove(&(base, off + i)),
                    };
                }
                continue;
            }
            if Operation::is_op::<LoadOp>(op, ctx) {
                if st.volatile.contains(op) {
                    continue;
                }
                let r = op.deref(ctx).get_result(ctx, 0);
                let Some(wb) = width(ctx, r) else { continue };
                let nb = crate::types::size_align(ctx, r.get_type(ctx)).0 as i64;
                if !(1..=16).contains(&nb) {
                    continue;
                }
                let addr = opd(0);
                let bytes: Vec<Option<u8>> = if let Some((sb, soff)) = slot_base(ctx, st, addr, &alias) {
                    (0..nb).map(|i| mem.get(&(sb, soff + i)).copied()).collect()
                } else if let Some((sym, soff)) = crate::constload::sym_off(ctx, st, addr) {
                    global_bytes(ctx, st, images, &sym, soff, nb)
                } else {
                    continue;
                };
                if let Some(v) = bytes
                    .iter()
                    .enumerate()
                    .try_fold(0u128, |acc, (i, b)| Some(acc | (u128::from((*b)?) << (8 * i as u32))))
                {
                    k.map.insert(r, v & mask(wb));
                }
                continue;
            }
            if op.deref(ctx).get_num_results() == 1
                && let Some(v) = eval(ctx, &k, op)
            {
                k.map.insert(op.deref(ctx).get_result(ctx, 0), v);
            }
        }
    }
    for (i, slot, off0) in targets {
        out.extend((0..REF_WINDOW).filter_map(|j| mem.get(&(slot, off0 + j)).map(|&byte| (i, j, byte))));
    }
    out
}

/// `len` bytes of immutable global `sym` from `off`: `None` for a byte that
/// is unknown, out of range or part of a relocated pointer.
fn global_bytes(
    ctx: &Context,
    st: &State,
    images: &mut crate::constload::ImageCache,
    sym: &str,
    off: i64,
    len: i64,
) -> Vec<Option<u8>> {
    let unknown = vec![None; len.max(0) as usize];
    let (Ok(off), Ok(len)) = (usize::try_from(off), usize::try_from(len)) else { return unknown };
    let Some(img) = images.get(ctx, st, sym) else { return unknown };
    let Some(bytes) = img.bytes.get(off..off.saturating_add(len)) else { return unknown };
    // A relocation covers a pointer's worth of bytes from its offset.
    let ptr = st.target.ptr_bytes() as usize;
    if img.relocs.keys().any(|&r| r < off + len && r + ptr > off) {
        return unknown;
    }
    bytes.to_vec()
}

/// `p` resolved to (root, constant byte offset) for a root in `roots`:
/// [`slot_base`] for pointer parameters instead of allocas.
fn root_base(
    ctx: &Context,
    st: &State,
    mut p: Value,
    alias: &FxHashMap<Value, Value>,
    roots: &FxHashSet<Value>,
) -> Option<(Value, i64)> {
    let mut off: i64 = 0;
    for _ in 0..16 {
        if roots.contains(&p) {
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

/// `p` reaches a root in `roots` through any gep/bitcast chain.
fn reaches_root(
    ctx: &Context,
    mut p: Value,
    alias: &FxHashMap<Value, Value>,
    roots: &FxHashSet<Value>,
) -> Option<Value> {
    for _ in 0..16 {
        if roots.contains(&p) {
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
    let specmem = crate::env_is("PLIRON_INLINE_SPECMEM", "1");
    lean_cost_with(ctx, st, callee, pure, &ref_setup(ctx, st, callee, specmem))
}

/// [`lean_cost`] when only `n <= nmax && ncalls <= cmax` matters: `None`
/// as soon as the walk shows the callee is over either, else the full
/// [`lean_cost`]. A large callee asked whether it is a lean wrapper is
/// refused after a few dozen ops instead of a whole-body walk.
pub fn lean_cost_le(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    pure: &crate::cleanup::Pure,
    nmax: usize,
    cmax: usize,
) -> Option<SpecCost> {
    let specmem = crate::env_is("PLIRON_INLINE_SPECMEM", "1");
    let setup = ref_setup(ctx, st, callee, specmem);
    lean_cost_le_with(ctx, st, callee, pure, nmax, cmax, &setup)
}

/// [`lean_cost_le`] with the callee's [`RefSetup`] precomputed.
pub fn lean_cost_le_with(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    pure: &crate::cleanup::Pure,
    nmax: usize,
    cmax: usize,
    setup: &RefSetup,
) -> Option<SpecCost> {
    cost_of_ref_cap(ctx, st, callee, &[], Some(pure), &[], setup, true, Some((nmax, cmax)))
}

/// [`lean_cost`] with the callee's [`RefSetup`] precomputed.
pub fn lean_cost_with(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    pure: &crate::cleanup::Pure,
    setup: &RefSetup,
) -> SpecCost {
    cost_of(ctx, st, callee, &[], Some(pure), &[], setup)
}

/// [`lean_cost`] of `callee` as one call site sees it
/// (`PLIRON_INLINE_SPECREF_LEAN`): the site's constant arguments and the
/// constant bytes `refs` it passes by reference ([`ref_consts`]) fold as in
/// [`spec_cost_ref`]. With no `refs` and no constant argument this is the
/// lean cost with slot forwarding on, the number to compare it with.
pub fn lean_cost_ref(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    pure: &crate::cleanup::Pure,
    refs: &[RefConst],
) -> SpecCost {
    lean_cost_ref_with(ctx, st, callee, actuals, pure, refs, &ref_setup(ctx, st, callee, true))
}

/// [`lean_cost_ref`] with the callee's [`RefSetup`] precomputed.
pub fn lean_cost_ref_with(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    pure: &crate::cleanup::Pure,
    refs: &[RefConst],
    setup: &RefSetup,
) -> SpecCost {
    debug_assert!(setup.specmem, "lean_cost_ref walks with specmem on");
    cost_of_ref(ctx, st, callee, actuals, Some(pure), refs, setup, true)
}

/// Like [`lean_cost_ref_with`], with explicit `skip_slotmem`: when `false`,
/// un-forwarded loads/stores to local stack slots (e.g. SHA-256/512/BigInt
/// state buffers) remain counted while `free_op` scaffolding, forwarded
/// constant loads, folded branches, and dead pure ops are still excluded.
pub fn clean_cost_ref_with(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    pure: &crate::cleanup::Pure,
    refs: &[RefConst],
    setup: &RefSetup,
    skip_slotmem: bool,
) -> SpecCost {
    cost_of_ref(ctx, st, callee, actuals, Some(pure), refs, setup, skip_slotmem)
}

fn cost_of(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    lean: Option<&crate::cleanup::Pure>,
    refs: &[RefConst],
    setup: &RefSetup,
) -> SpecCost {
    cost_of_ref(ctx, st, callee, actuals, lean, refs, setup, true)
}

/// Per-callee data [`cost_of_ref`]'s walk needs, functions of the callee
/// body and `specmem` alone: the block list, predecessor counts,
/// single-predecessor block-param aliases, and the escaped-slot set. The
/// inliner memoizes one per callee across its call sites — the callsite
/// part of the cost (argument constants, by-ref bytes) stays per site.
pub struct RefSetup {
    /// `blocks(ctx, callee)`.
    bs: Vec<Ptr<BasicBlock>>,
    /// Predecessor counts over the whole CFG: a block param is only known
    /// through a block's sole edge (back edges keep loop headers unknown).
    npred: FxHashMap<Ptr<BasicBlock>, usize>,
    /// Block-param aliases: rustc's MIR lowering threads allocas through
    /// block arguments (`entry` allocates, then brs to a block taking the
    /// slot pointers as params), which hides the slot from `slot_base`.
    /// A param of a single-predecessor block is exactly the value the one
    /// incoming edge carries — resolve through it. Sound regardless of
    /// constants: this is control-flow structure, not value knowledge.
    /// `specmem`-only (empty otherwise).
    alias: FxHashMap<Value, Value>,
    /// Allocas whose address escapes a direct load/store/gep/bitcast use
    /// (a call operand, a stored value, a phi input, ...) are not tracked:
    /// anything may clobber them. `specmem`-only.
    escaped: FxHashSet<Value>,
    specmem: bool,
}

/// Build the per-callee [`RefSetup`] — three O(body) scans, memoizable
/// across sites (`specmem` (`PLIRON_INLINE_SPECMEM=1`) is threaded in as
/// a parameter so tests can exercise it — the environment is
/// process-wide).
pub fn ref_setup(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    specmem: bool,
) -> RefSetup {
    if crate::qstats::on() {
        crate::qstats::note(ctx, crate::qstats::SETUP, callee, specmem as u64);
    }
    let bs = blocks(ctx, callee);
    let mut npred: FxHashMap<Ptr<BasicBlock>, usize> = FxHashMap::default();
    for &b in &bs {
        let binv = st.invokes.may_be_in(ctx, b);
        for op in b.deref(ctx).iter(ctx) {
            for s in op.deref(ctx).successors(ctx) {
                *npred.entry(s).or_default() += 1;
            }
            if binv && let Some(&(l, _)) = st.invokes.get(op) {
                *npred.entry(l).or_default() += 1;
            }
        }
    }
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
    let mut escaped: FxHashSet<Value> = FxHashSet::default();
    for &b in bs.iter().filter(|_| specmem) {
        for op in b.deref(ctx).iter(ctx) {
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
    RefSetup { bs, npred, alias, escaped, specmem }
}

thread_local! {
    /// `PLIRON_INLINE_SMALLSLOT_LEAF=1`: the inliner clears this around the
    /// cost walks of a callee with a warm call, so the small-slot discount
    /// applies to leaves on their warm paths only.
    pub static SMALLSLOT_GATE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn slot_bytes(wb: u32) -> i64 {
    (i64::from(wb) + 7) / 8
}

/// `cost_of_ref`'s store-to-load forwarding state: (alloca, byte offset,
/// bit width) -> value, kept per alloca. Every store and copy retires the
/// entries of one slot; with one flat map each of them scanned every
/// tracked entry of every slot, quadratic in a callee's stores.
thread_local! {
    static TEST_SLOTFLOW: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with `PLIRON_INLINE_SLOTFLOW` forced on or off on this thread
/// (tests: the environment is read once per process).
pub fn with_slotflow_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SLOTFLOW.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_SLOTFLOW.with(|c| c.replace(Some(on))));
    f()
}

#[derive(Default, Clone)]
struct SlotMem(FxHashMap<Value, FxHashMap<(i64, u32), u128>>);

impl SlotMem {
    /// The entries every state of `ins` holds with the same value: what a
    /// join knows whichever edge it came in on.
    fn meet(mut ins: Vec<SlotMem>) -> SlotMem {
        let Some(mut acc) = ins.pop() else { return SlotMem::default() };
        for o in &ins {
            acc.0.retain(|b, m| {
                let Some(om) = o.0.get(b) else { return false };
                m.retain(|key, v| om.get(key) == Some(v));
                !m.is_empty()
            });
        }
        acc
    }
    fn get(&self, b: Value, o: i64, w: u32) -> Option<u128> {
        self.0.get(&b)?.get(&(o, w)).copied()
    }
    fn insert(&mut self, b: Value, o: i64, w: u32, v: u128) {
        self.0.entry(b).or_default().insert((o, w), v);
    }
    fn kill(&mut self, b: Value) {
        self.0.remove(&b);
    }
    /// Retire the entries of `b` that overlap bytes `[lo, lo + len)`.
    fn kill_range(&mut self, b: Value, lo: i64, len: i64) {
        if let Some(m) = self.0.get_mut(&b) {
            m.retain(|&(o, w), _| o + slot_bytes(w) <= lo || o >= lo + len);
        }
    }
    fn entries(&self, b: Value) -> Vec<((i64, u32), u128)> {
        self.0.get(&b).map_or_else(Vec::new, |m| m.iter().map(|(&k, &v)| (k, v)).collect())
    }
}

fn cost_of_ref(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    lean: Option<&crate::cleanup::Pure>,
    refs: &[RefConst],
    setup: &RefSetup,
    skip_slotmem: bool,
) -> SpecCost {
    cost_of_ref_cap(ctx, st, callee, actuals, lean, refs, setup, skip_slotmem, None)
        .expect("an uncapped walk always finishes")
}

/// [`cost_of_ref`] that gives up (`None`) as soon as the result is known to
/// exceed `cap = (n, ncalls)`: `ncalls` only grows, and the dead-op pass
/// at the end takes back at most the pure ops counted so far, so the ops
/// counted that are not such candidates bound the final `n` from below.
#[allow(clippy::too_many_arguments)]
fn cost_of_ref_cap(
    ctx: &Context,
    st: &State,
    callee: Ptr<Operation>,
    actuals: &[Value],
    lean: Option<&crate::cleanup::Pure>,
    refs: &[RefConst],
    setup: &RefSetup,
    skip_slotmem: bool,
    cap: Option<(usize, usize)>,
) -> Option<SpecCost> {
    let RefSetup { bs, npred, alias, escaped, specmem } = setup;
    let specmem = *specmem;
    let Some(&entry) = bs.first() else { return Some(SpecCost::default()) };
    let mut k = Known { st, map: FxHashMap::default() };
    for (p, a) in entry.deref(ctx).arguments(ctx).zip(actuals) {
        if let Some(v) = k.get(*a) {
            k.map.insert(p, v);
        }
    }
    // By-reference constants (`spec_cost_ref`): (pointer param, byte
    // offset) -> the byte the caller left there. `proots` are the params
    // that have any.
    let mut pmem: FxHashMap<(Value, i64), u8> = FxHashMap::default();
    let mut proots: FxHashSet<Value> = FxHashSet::default();
    if !refs.is_empty() {
        let params: Vec<Value> = entry.deref(ctx).arguments(ctx).collect();
        for &(i, off, byte) in refs {
            if let Some(&p) = params.get(i) {
                pmem.insert((p, off), byte);
                proots.insert(p);
            }
        }
    }
    let pref = !pmem.is_empty();
    if crate::qstats::on() {
        let pk: Vec<Option<u128>> = entry.deref(ctx).arguments(ctx).map(|p| k.map.get(&p).copied()).collect();
        let key = crate::qstats::key(&(pk, refs, lean.is_some(), skip_slotmem, specmem, cap));
        crate::qstats::note(ctx, crate::qstats::COST, callee, key);
    }
    // Store-to-load forwarding through untracked-escape local slots:
    // (alloca, byte offset, bit width) -> value. The callee's own constant
    // initialization (a fresh hasher's `len = 0`, a tag, a discriminant)
    // is invisible to the SSA-value walk because it round-trips through
    // memory; post-inline SROA undoes exactly that round-trip, so the
    // branches it controls really do fold — std `hash_one`'s SipHash tail
    // machinery is ~2/3 of the raw op count and all of it dies.
    let mut mem = SlotMem::default();
    // `PLIRON_INLINE_SLOTFLOW` (`DEFAULT_ON` since 2026-12-25, `=0` off,
    // `=2` the meet of visited edges only): `mem` follows the edges. A block
    // starts from the meet of the states its incoming edges carried (a
    // folded edge carries nothing to meet), or from nothing while one of
    // its edges is still unvisited (a back edge). Without it `mem` is one
    // state in layout order, and a join reads whatever the arm laid out
    // last stored: the two arms of `match (&*a, &*b)` in num-bigint's
    // `Mul::mul` store 1 and 0 to one flag, the join loaded 0 and folded
    // the dispatch, and a 1,000-op body with 21 warm calls scored 45 ops.
    let slotflow2 = crate::env_is("PLIRON_INLINE_SLOTFLOW", "2");
    let slotflow = specmem
        && TEST_SLOTFLOW
            .with(|c| c.get())
            .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_SLOTFLOW", "1") || slotflow2);
    let mut edge_mem: FxHashMap<Ptr<BasicBlock>, Vec<Option<SlotMem>>> = FxHashMap::default();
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
    // `PLIRON_INLINE_SMALLSLOT=<bytes>` (opt-in): in a walk that keeps slot
    // memory (`!skip_slotmem`: the two-pass score, for state buffers),
    // loads and stores of a non-escaping slot of at most this many bytes
    // are free anyway: CLIF's slot promotion takes such a temporary (an
    // `io::Result<usize>`, an `Option<ptr>`) whole. With it, the address
    // ops that feed only skipped accesses are dead in the pass below.
    let smallslot: u64 = if lean.is_some() && SMALLSLOT_GATE.with(|g| g.get()) {
        crate::env_get("PLIRON_INLINE_SMALLSLOT").and_then(|s| s.parse().ok()).unwrap_or(0)
    } else {
        0
    };
    let noopcall = crate::env_is("PLIRON_INLINE_NOOPCALL", "1");
    let mut skipped: Vec<Ptr<Operation>> = Vec::new();
    let mut live: FxHashSet<Ptr<BasicBlock>> =
        FxHashSet::with_capacity_and_hasher(bs.len(), Default::default());
    live.insert(entry);
    let mut cost = SpecCost::default();
    // `lean`: the counted pure ops, in visit order, for the dead-op pass.
    let mut counted: Vec<Ptr<Operation>> = Vec::new();
    // Layout order approximates RPO; a block first reached by a later
    // block's edge (a back edge) is visited in a second sweep.
    let mut done: FxHashSet<Ptr<BasicBlock>> =
        FxHashSet::with_capacity_and_hasher(bs.len(), Default::default());
    loop {
        let mut progressed = false;
        for &b in bs.iter() {
            if !live.contains(&b) || done.contains(&b) {
                continue;
            }
            done.insert(b);
            progressed = true;
            if slotflow && b != entry {
                let ins = edge_mem.remove(&b).unwrap_or_default();
                mem = if !slotflow2 && ins.len() < npred.get(&b).copied().unwrap_or(0) {
                    SlotMem::default()
                } else {
                    SlotMem::meet(ins.into_iter().flatten().collect())
                };
            }
            if tracing {
                tracing::debug!(target: "pliron::inline_cost", "costtrace-block {} npred={:?}", format!("{:?}", b), npred.get(&b));
            }
            let binv = st.invokes.may_be_in(ctx, b);
            for op in b.deref(ctx).iter(ctx) {
                if binv && let Some(&(l, _)) = st.invokes.get(op) {
                    live.insert(l);
                    if slotflow {
                        edge_mem.entry(l).or_default().push(Some(mem.clone()));
                    }
                }
                let is_term = op.deref(ctx).get_num_successors() > 0
                    || Operation::is_op::<ReturnOp>(op, ctx)
                    || Operation::is_op::<UnreachableOp>(op, ctx);
                if is_term {
                    let edges = live_edges(ctx, &k, op);
                    let folded = edges.len() < op.deref(ctx).get_num_successors();
                    if tracing && folded {
                        let c = (op.deref(ctx).get_num_operands() > 0).then(|| op.deref(ctx).get_operand(ctx, 0));
                        let cdef = c.map(|c| c.defining_op().map_or("arg".to_string(), |d| {
                            let dd = d.deref(ctx);
                            let srcs: Vec<String> = (0..dd.get_num_operands()).map(|i| {
                                let o = dd.get_operand(ctx, i);
                                o.defining_op().map_or("arg".to_string(), |e| Operation::get_opid(e, ctx).to_string())
                            }).collect();
                            format!("{} <- {:?}", Operation::get_opid(d, ctx), srcs)
                        }));
                        tracing::debug!(target: "pliron::inline_cost", "costtrace-fold {fname}: {} cond={:?} k={:?}", Operation::get_opid(op, ctx), cdef, c.and_then(|c| k.get(c)));
                    }
                    if !free_op(ctx, st, op) && !folded {
                        cost.n += 1;
                    }
                    if slotflow {
                        let nsucc = op.deref(ctx).get_num_successors();
                        for i in 0..nsucc {
                            let s = op.deref(ctx).get_successor(ctx, i);
                            let c = edges.iter().any(|(e, _)| *e == s).then(|| mem.clone());
                            edge_mem.entry(s).or_default().push(c);
                        }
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
                                    let snap = match ss {
                                        Some((sb, _)) if !is_set && !escaped.contains(&sb) => mem.entries(sb),
                                        _ => Vec::new(),
                                    };
                                    mem.kill_range(db, doff, l);
                                    if !is_set && let Some((_, soff)) = ss {
                                        for ((o, w), v) in snap {
                                            if o >= soff && o + slot_bytes(w) <= soff + l {
                                                mem.insert(db, o - soff + doff, w, v);
                                            }
                                        }
                                        dissolved = true;
                                    } else if !is_set
                                        && pref
                                        && let Some((pb, poff)) = root_base(ctx, st, src, &alias, &proots)
                                    {
                                        // A copy out of by-reference
                                        // constants: the slot holds them
                                        // byte for byte.
                                        for o in 0..l.min(REF_WINDOW) {
                                            if let Some(&byte) = pmem.get(&(pb, poff + o)) {
                                                mem.insert(db, doff + o, 8, u128::from(byte));
                                            }
                                        }
                                        dissolved = true;
                                    } else if is_set {
                                        dissolved = true;
                                    }
                                }
                                (None, _) => mem.kill(db),
                            }
                        }
                    } else if let Some(base) = reaches_alloca(ctx, st, d, &alias) {
                        mem.kill(base);
                    } else if pref && let Some(root) = reaches_root(ctx, d, &alias, &proots) {
                        pmem.retain(|&(b, _), _| b != root);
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
                            && let Some(v) = mem.get(base, off, wb)
                        {
                            k.map.insert(r, v);
                            n_fwd += 1;
                            if tracing {
                                tracing::debug!(target: "pliron::inline_cost", "costtrace-fwd {}@{:?} off={off} w={wb} v={v}", Operation::get_opid(op, ctx), op.deref(ctx).get_parent_block().map(|b| format!("{:?}", b)));
                            }
                            continue;
                        }
                        // Bytes copied out of by-reference constants.
                        if pref
                            && let Some(wb) = width(ctx, r)
                            && wb % 8 == 0
                            && let Some(v) = (0..i64::from(wb / 8)).try_fold(0u128, |acc, i| {
                                mem.get(base, off + i, 8).map(|b| acc | (b << (8 * i as u32)))
                            })
                        {
                            k.map.insert(r, v);
                            n_fwd += 1;
                            continue;
                        }
                    } else if pref
                        && let Some((root, off)) = root_base(ctx, st, addr, &alias, &proots)
                    {
                        let r = op.deref(ctx).get_result(ctx, 0);
                        let nb = i64::try_from(crate::types::size_align(ctx, r.get_type(ctx)).0).unwrap_or(0);
                        if let Some(wb) = width(ctx, r)
                            && (1..=16).contains(&nb)
                            && let Some(v) = (0..nb).try_fold(0u128, |acc, i| {
                                pmem.get(&(root, off + i)).map(|&b| acc | (u128::from(b) << (8 * i as u32)))
                            })
                        {
                            k.map.insert(r, v & mask(wb));
                            n_fwd += 1;
                            continue;
                        }
                    }
                }
                if specmem && Operation::is_op::<StoreOp>(op, ctx) && !st.volatile.contains(op) {
                    let val = op.deref(ctx).get_operand(ctx, 0);
                    let addr = op.deref(ctx).get_operand(ctx, 1);
                    if let Some((base, off)) = slot_base(ctx, st, addr, &alias) {
                        if !escaped.contains(&base) {
                            let mine = crate::types::size_align(ctx, val.get_type(ctx)).0.max(1) as i64;
                            // A store of anything overlapping retires the
                            // entries it covers, then a known value records.
                            mem.kill_range(base, off, mine);
                            if let Some(wb) = width(ctx, val)
                                && let Some(v) = k.get(val)
                            {
                                mem.insert(base, off, wb, v & mask(wb));
                                n_stored += 1;
                                if tracing {
                                    tracing::debug!(target: "pliron::inline_cost", "costtrace-store {}@{:?} off={off} w={wb} v={v}", Operation::get_opid(op, ctx), op.deref(ctx).get_parent_block().map(|b| format!("{:?}", b)));
                                }
                            }
                        }
                    } else if let Some(base) = reaches_alloca(ctx, st, addr, &alias) {
                        // A store through a variable offset of the slot:
                        // anything it holds may be clobbered.
                        mem.kill(base);
                    } else if pref {
                        if let Some((root, off)) = root_base(ctx, st, addr, &alias, &proots) {
                            let mine = crate::types::size_align(ctx, val.get_type(ctx)).0.max(1) as i64;
                            pmem.retain(|&(b, o), _| b != root || o < off || o >= off + mine);
                        } else if let Some(root) = reaches_root(ctx, addr, &alias, &proots) {
                            pmem.retain(|&(b, _), _| b != root);
                        }
                    }
                }
                // A call handed a by-reference pointer may write through it.
                if pref
                    && !pmem.is_empty()
                    && (Operation::is_op::<CallOp>(op, ctx)
                        || st.invokes.contains(op)
                        || st.intrinsics.get(op).is_some_and(|n| {
                            !matches!(n.as_str(), "llvm.memcpy" | "llvm.memmove" | "llvm.memset")
                        }))
                {
                    for i in 0..op.deref(ctx).get_num_operands() {
                        let v = op.deref(ctx).get_operand(ctx, i);
                        if let Some(root) = reaches_root(ctx, v, &alias, &proots) {
                            pmem.retain(|&(b, _), _| b != root);
                        }
                    }
                }
                if let Some(v) = eval(ctx, &k, op) {
                    let r = op.deref(ctx).get_result(ctx, 0);
                    k.map.insert(r, v);
                    continue;
                }
                if let Some(pure) = lean {
                    if skip_slotmem {
                        let slot_mem = (Operation::is_op::<LoadOp>(op, ctx)
                            && !st.volatile.contains(op)
                            && slot_addr(ctx, st, op.deref(ctx).get_operand(ctx, 0)))
                            || (Operation::is_op::<StoreOp>(op, ctx)
                                && !st.volatile.contains(op)
                                && slot_addr(ctx, st, op.deref(ctx).get_operand(ctx, 1)));
                        if slot_mem {
                            if smallslot > 0 {
                                skipped.push(op);
                            }
                            continue;
                        }
                    } else if smallslot > 0 && !st.volatile.contains(op) {
                        let addr = if Operation::is_op::<LoadOp>(op, ctx) {
                            Some(op.deref(ctx).get_operand(ctx, 0))
                        } else if Operation::is_op::<StoreOp>(op, ctx) {
                            Some(op.deref(ctx).get_operand(ctx, 1))
                        } else {
                            None
                        };
                        if let Some(a) = addr
                            && let Some((base, _)) = slot_base(ctx, st, a, &alias)
                            && !escaped.contains(&base)
                            && st.allocas.get(base).is_some_and(|&(sz, _)| sz <= smallslot)
                        {
                            skipped.push(op);
                            continue;
                        }
                    }
                    if pure.erasable(ctx, st, op) && op.deref(ctx).get_num_results() == 1 {
                        counted.push(op);
                    }
                }
                cost.n += 1;
                if tracing {
                    tracing::debug!(target: "pliron::inline_cost", "costtrace-op {}", Operation::get_opid(op, ctx));
                }
                if Operation::is_op::<CallOp>(op, ctx) {
                    let is_noop = noopcall
                        && st
                            .calls
                            .get(op)
                            .and_then(|i| i.callee.as_deref())
                            .or_else(|| crate::inline::direct_callee(ctx, st, op).map(String::as_str))
                            .is_some_and(|c| is_noop_callee(ctx, st, c));
                    if is_noop {
                        cost.n -= 1;
                        continue;
                    }
                    cost.ncalls += 1;
                    if st.calls.get(op).is_some_and(|i| i.noret) {
                        cost.noret_calls += 1;
                    }
                }
                if let Some((nmax, cmax)) = cap
                    && (cost.ncalls > cmax || cost.n - counted.len() > nmax)
                {
                    return None;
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
            "costtrace {fname}: n={} ncalls={} memcpy={n_memcpy}/{n_dissolved} fwd={n_fwd} stored={n_stored} escaped={} live={}/{} specmem={specmem} lean={} skip_slotmem={skip_slotmem}",
            cost.n, cost.ncalls, escaped.len(), live.len(), bs.len(), lean.is_some()
        );
    }
    // Dead pure ops, users before definitions (visit order is close to
    // dominance order; a use around a loop is missed and stays counted).
    let mut dead: FxHashSet<Ptr<Operation>> = skipped.into_iter().collect();
    for &op in counted.iter().rev() {
        let r = op.deref(ctx).get_result(ctx, 0);
        if r.uses_iter(ctx).all(|u| dead.contains(&u.user_op())) {
            dead.insert(op);
            cost.n = cost.n.saturating_sub(1);
        }
    }
    Some(cost)
}

#[cfg(test)]
mod noop_tests {
    use super::*;
    use crate::state::FuncInfo;
    use pliron::builtin::op_interfaces::SymbolOpInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::op::Op;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::FuncOp;

    fn load_mod(src: &str) -> (Context, State) {
        let mut ctx = Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, src)
            .expect("parse module");
        let mop = Operation::get_op::<ModuleOp>(m, &ctx)
            .unwrap()
            .get_operation();
        let mut st = State::default();
        for b in blocks(&ctx, mop) {
            for op in b.deref(&ctx).collect_vec(&ctx) {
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
                }
            }
        }
        (ctx, st)
    }

    #[test]
    fn noop_callee_recognizes_shim_and_empty_void_only() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @ext_unknown: llvm.func <llvm.void () variadic = false> [];
  llvm.func @empty_void: llvm.func <llvm.void () variadic = false> [] {
  ^entry():
    llvm.return
  };
  llvm.func @scaffold_void: llvm.func <llvm.void () variadic = false> [] {
  ^entry():
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    s = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    llvm.return
  };
  llvm.func @ret_val: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    llvm.return c1
  };
  llvm.func @does_store: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    llvm.store *p <- c1;
    llvm.return
  };
  llvm.func @preemptible_empty: llvm.func <llvm.void () variadic = false> [] {
  ^entry():
    llvm.return
  }
}"#;
        let (ctx, mut st) = load_mod(src);
        st.funcs.get_mut("preemptible_empty").unwrap().linkage =
            cranelift_module::Linkage::Preemptible;

        assert!(is_noop_callee(&ctx, &st, "_RNvCabc_7___rustc35___rust_no_alloc_shim_is_unstable_v2"));
        assert!(is_noop_callee(&ctx, &st, "empty_void"));
        assert!(is_noop_callee(&ctx, &st, "scaffold_void"));
        assert!(!is_noop_callee(&ctx, &st, "ret_val"));
        assert!(!is_noop_callee(&ctx, &st, "does_store"));
        assert!(!is_noop_callee(&ctx, &st, "preemptible_empty"));
        assert!(!is_noop_callee(&ctx, &st, "ext_unknown"));
    }
}
