//! Partial inlining of a callee's entry guard (`PLIRON_PARTINLINE=1`,
//! opt-in), LLVM's `PartialInlining` for the shape enum drop glue has:
//!
//! ```text
//! drop_glue(p):  tag = load p; c = icmp eq tag, 2; cond_br c, work, ret
//!          ret:  return
//! ```
//!
//! A call the inliner kept (the whole body, with the variant that owns a
//! `Box<dyn ..>` dropped inline, is over its threshold) becomes
//!
//! ```text
//! tag' = load arg; c' = icmp eq tag', 2; cond_br c', call, cont
//! call: drop_glue(arg); br cont
//! ```
//!
//! The callee still tests its own guard, so this is exact. What it buys:
//! the caller now sees the test, and the passes after it fold it where the
//! caller knows the tag (a dominating compare or store of the variant), so
//! the call and the stack round trip around it leave the hot path.
//! lol_html's `finish_tag_name` called `drop_glue::<TreeBuilderFeedback>`
//! on every call (21,082 times) for a variant known to own nothing, and the
//! opaque call kept the `Option` result it had just stored on the stack
//! from forwarding.
//!
//! Guards taken: the callee's entry block is only constants, `gep`s,
//! non-volatile `load`s, `zext`/`trunc` and `icmp`s (with
//! `PLIRON_PARTINLINE_WIDE=1` also `select`, `sext` and integer
//! add/sub/and/or/xor), ending in a
//! `cond_br` with no block arguments whose one side is a block holding only
//! a bare `return`. Only void callees, direct calls, not recursive. Linear:
//! one scan for guards, one over call sites.

use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::CallOpInterface;
use pliron::context::{Context, Ptr};
use pliron::irbuild::cloning::{IrMapping, clone_operation};
use pliron::irbuild::inserter::OpInsertionPoint;
use pliron::irbuild::listener::DummyListener;
use pliron::irbuild::rewriter::{IRRewriter, Rewriter};
use pliron::location::Located;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::ICmpPredicateAttr as P;
use pliron_llvm::ops::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::inline::{blocks, direct_callee, ops};
use crate::state::{ConstVal, State};
use crate::types::{TyK, classify};

/// Guard ops copied per site (the entry block before its `cond_br`).
const MAX_GUARD_OPS: usize = 8;
/// Live guard ops copied across a multi-stage conjunctive drop-glue guard.
const MAX_MULTI_GUARD_OPS: usize = 16;
/// Conjunctive guard stages (`if c1 && c2 && ... { return }`).
const MAX_STAGES: usize = 4;
/// Blocks walked along the entry prefix when `PLIRON_PARTINLINE_MULTI=1`.
const MAX_WALK_BLOCKS: usize = 24;
/// Raw ops scanned along the entry prefix before dead-op slicing.
const MAX_SCAN_OPS: usize = 64;
/// Call sites rewritten per CGU.
const MAX_SITES: usize = 4096;
const MAX_SITES_MULTI: usize = 8192;

/// One step of a guard, in execution order.
enum Step {
    /// A pure op, cloned.
    Op(Ptr<Operation>),
    /// A jump binds block argument `.0` to value `.1`.
    Bind(Value, Value),
    /// A folded constant bound to value `.0`.
    Const(Value, TypeHandle, ConstVal),
}

/// One conjunctive stage of a callee's entry guard.
struct GuardStage {
    /// Pure ops and bindings executed before `cond`.
    steps: Vec<Step>,
    /// The `cond_br`'s condition.
    cond: Value,
    /// True when `cond == true` advances to the next stage / returns (skips
    /// the call), false when `cond == false` skips and `cond == true` calls.
    continue_on_true: bool,
}

/// A callee's entry guard (`1..=MAX_STAGES` conjunctive stages).
#[derive(Clone)]
struct Guard {
    /// The entry block's arguments (the parameters).
    params: Vec<Value>,
    /// Stages in execution order; all must take `continue_on_true` to skip
    /// calling the guarded function.
    stages: Vec<GuardStage>,
    /// Constant `i1` bit (`0` or `1`) returned when the guard skips an
    /// `i1`-returning callee (`PLIRON_PARTINLINE_PEEK=1`), or `None` for void
    /// drop-glue guards.
    ret_val: Option<u128>,
}

impl Clone for Step {
    fn clone(&self) -> Self {
        match self {
            Step::Op(o) => Step::Op(*o),
            Step::Bind(a, b) => Step::Bind(*a, *b),
            Step::Const(v, t, c) => Step::Const(*v, *t, c.clone()),
        }
    }
}

impl Clone for GuardStage {
    fn clone(&self) -> Self {
        GuardStage {
            steps: self.steps.clone(),
            cond: self.cond,
            continue_on_true: self.continue_on_true,
        }
    }
}

thread_local! {
    static TEST_PEEK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn peek_on() -> bool {
    TEST_PEEK
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_PARTINLINE_PEEK", "1"))
}

/// Override `PLIRON_PARTINLINE_PEEK` on the current thread for `f` (tests).
pub fn with_peek_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_PEEK.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_PEEK.with(|c| c.replace(Some(on))));
    f()
}

fn bare_return(ctx: &Context, st: &State, b: Ptr<BasicBlock>, wide: bool) -> bool {
    if !wide {
        if b.deref(ctx).get_num_arguments() != 0 {
            return false;
        }
        let os = ops(ctx, b);
        return os.len() == 1
            && Operation::get_op::<ReturnOp>(os[0], ctx).is_some()
            && os[0].deref(ctx).get_num_operands() == 0;
    }
    // `wide`: lifetime markers and jumps on the way to a void `return`.
    let mut b = b;
    for _ in 0..8 {
        let os = ops(ctx, b);
        let Some((&t, rest)) = os.split_last() else { return false };
        if !rest.iter().all(|&o| skippable(ctx, st, o, false)) {
            return false;
        }
        if Operation::get_op::<ReturnOp>(t, ctx).is_some() {
            return t.deref(ctx).get_num_operands() == 0;
        }
        if Operation::get_op::<BrOp>(t, ctx).is_none() {
            return false;
        }
        let Some(n) = t.deref(ctx).successors(ctx).next() else { return false };
        if n == b {
            return false;
        }
        b = n;
    }
    false
}

/// Ops a `wide` guard steps over without copying: the callee's allocas
/// and their lifetime/debug/assume markers.
fn skippable(ctx: &Context, st: &State, o: Ptr<Operation>, multi: bool) -> bool {
    Operation::get_op::<AllocaOp>(o, ctx).is_some()
        || (multi
            && (Operation::is_op::<ConstantOp>(o, ctx) || Operation::is_op::<UndefOp>(o, ctx))
            && o.deref(ctx).get_num_results() == 1
            && st.consts.get(o.deref(ctx).get_result(ctx, 0)).is_some())
        || st.intrinsics.get(o).is_some_and(|s| {
            matches!(s.as_str(), "llvm.lifetime.start" | "llvm.lifetime.end")
                || (multi && (s == "llvm.assume" || s.starts_with("llvm.dbg")))
        })
}

fn pure_guard_op(ctx: &Context, st: &State, o: Ptr<Operation>, wide: bool, multi: bool) -> bool {
    let pure = Operation::get_op::<GetElementPtrOp>(o, ctx).is_some()
        || Operation::get_op::<ICmpOp>(o, ctx).is_some()
        || Operation::get_op::<ZExtOp>(o, ctx).is_some()
        || Operation::get_op::<TruncOp>(o, ctx).is_some()
        || (wide
            && (Operation::get_op::<SelectOp>(o, ctx).is_some()
                || Operation::get_op::<SExtOp>(o, ctx).is_some()
                || Operation::get_op::<AddOp>(o, ctx).is_some()
                || Operation::get_op::<SubOp>(o, ctx).is_some()
                || Operation::get_op::<AndOp>(o, ctx).is_some()
                || Operation::get_op::<OrOp>(o, ctx).is_some()
                || Operation::get_op::<XorOp>(o, ctx).is_some()))
        || (wide
            && multi
            && (Operation::get_op::<PtrToIntOp>(o, ctx).is_some()
                || Operation::get_op::<IntToPtrOp>(o, ctx).is_some()
                || Operation::get_op::<BitcastOp>(o, ctx).is_some()
                || Operation::get_op::<FreezeOp>(o, ctx).is_some()))
        || (Operation::get_op::<LoadOp>(o, ctx).is_some() && !st.volatile.contains(o));
    pure && o.deref(ctx).num_regions() == 0
}

/// `PLIRON_TRACE=pliron::partinline=trace`: which rule refused a guard.
fn nog(why: u32) -> Option<Guard> {
    if pliron_cfg::tracing_on() {
        tracing::trace!(target: "pliron::partinline", "no guard: rule {why}");
    }
    None
}

fn int_width(ctx: &Context, v: Value) -> Option<u32> {
    match classify(ctx, v.get_type(ctx)) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        _ => None,
    }
}

fn bit_mask(w: u32) -> u128 {
    if w >= 128 { u128::MAX } else { (1u128 << w) - 1 }
}

fn sign_ext(b: u128, w: u32) -> i128 {
    ((b << (128 - w)) as i128) >> (128 - w)
}

fn all_void_args(ctx: &Context, b: Ptr<BasicBlock>) -> bool {
    let na = b.deref(ctx).get_num_arguments();
    (0..na).all(|i| {
        let a = b.deref(ctx).get_argument(ctx, i);
        !a.is_used(ctx) && matches!(classify(ctx, a.get_type(ctx)), TyK::Void)
    })
}

/// Constant state tracked along `guard_of_multi` so compile-time constant
/// branches along an inlined drop-glue prefix resolve without cloning dead ops.
#[derive(Clone, Default)]
struct SimState {
    consts: FxHashMap<Value, u128>,
    ptrs: FxHashMap<Value, (String, i64)>,
    aliases: FxHashMap<Value, Value>,
    local_ptr_off: FxHashMap<Value, (Value, i64)>,
    local_slots: FxHashMap<(Value, i64), (TypeHandle, Value, u64)>,
    local_bytes: FxHashMap<(Value, i64), u8>,
    agg_fields: FxHashMap<Value, Vec<Option<Value>>>,
    runtime_loads: FxHashMap<(Value, TypeHandle), Value>,
}

impl SimState {
    fn const_bits(&self, st: &State, v: Value) -> Option<u128> {
        if let Some(&b) = self.consts.get(&v) {
            return Some(b);
        }
        match st.consts.get(v)? {
            ConstVal::Bits(b) => Some(*b),
            ConstVal::Zero => Some(0),
            _ => None,
        }
    }

    fn eval_op(&self, ctx: &Context, st: &State, op: Ptr<Operation>) -> Option<u128> {
        let o = op.deref(ctx);
        if o.get_num_results() != 1 {
            return None;
        }
        let r = o.get_result(ctx, 0);
        let rw = int_width(ctx, r)?;
        let a: Vec<Value> = o.operands(ctx).collect();
        macro_rules! is {
            ($t:ty) => {
                Operation::is_op::<$t>(op, ctx)
            };
        }
        if is!(SelectOp) {
            let c = self.const_bits(st, *a.first()?)?;
            let chosen = if c & 1 != 0 { *a.get(1)? } else { *a.get(2)? };
            return self.const_bits(st, chosen).map(|x| x & bit_mask(rw));
        }
        if is!(ZExtOp) || is!(TruncOp) || is!(SExtOp) {
            let arg = *a.first()?;
            let w = int_width(ctx, arg)?;
            let x = self.const_bits(st, arg)? & bit_mask(w);
            return Some(if is!(SExtOp) {
                (sign_ext(x, w) as u128) & bit_mask(rw)
            } else {
                x & bit_mask(rw)
            });
        }
        if let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx) {
            let [lhs, rhs] = a.as_slice() else { return None };
            if matches!(classify(ctx, lhs.get_type(ctx)), TyK::Ptr) {
                let pa = self
                    .ptrs
                    .get(lhs)
                    .cloned()
                    .or_else(|| crate::constload::sym_off(ctx, st, *lhs));
                let pb = self
                    .ptrs
                    .get(rhs)
                    .cloned()
                    .or_else(|| crate::constload::sym_off(ctx, st, *rhs));
                let za = self.const_bits(st, *lhs) == Some(0);
                let zb = self.const_bits(st, *rhs) == Some(0);
                let gsize = |sym: &str| -> Option<u64> {
                    let g = st.globals.get(sym)?;
                    if g.tls
                        || matches!(
                            g.linkage,
                            cranelift_module::Linkage::Import
                                | cranelift_module::Linkage::Preemptible
                        )
                    {
                        return None;
                    }
                    let tsz = crate::types::size_align(ctx, g.ty).0;
                    let isz = g
                        .init
                        .map(|v| crate::types::size_align(ctx, v.get_type(ctx)).0)
                        .unwrap_or(0);
                    Some(tsz.max(isz))
                };
                if let (Some((sa, oa)), Some((sb, ob))) = (&pa, &pb)
                    && sa == sb
                    && let Some(sz) = gsize(sa)
                    && *oa >= 0
                    && *ob >= 0
                    && (*oa as u64) <= sz
                    && (*ob as u64) <= sz
                {
                    let res = match ic.predicate(ctx) {
                        P::EQ => oa == ob,
                        P::NE => oa != ob,
                        P::ULT => oa < ob,
                        P::ULE => oa <= ob,
                        P::UGT => oa > ob,
                        P::UGE => oa >= ob,
                        _ => return None,
                    };
                    return Some(u128::from(res));
                }
                if let (Some((sa, oa)), true) = (&pa, zb)
                    && let Some(sz) = gsize(sa)
                    && *oa >= 0
                    && (*oa as u64) <= sz
                {
                    return match ic.predicate(ctx) {
                        P::EQ | P::ULT | P::ULE => Some(0),
                        P::NE | P::UGT | P::UGE => Some(1),
                        _ => None,
                    };
                }
                if let (true, Some((sb, ob))) = (za, &pb)
                    && let Some(sz) = gsize(sb)
                    && *ob >= 0
                    && (*ob as u64) <= sz
                {
                    return match ic.predicate(ctx) {
                        P::EQ | P::UGT | P::UGE => Some(0),
                        P::NE | P::ULT | P::ULE => Some(1),
                        _ => None,
                    };
                }
            }
            let w = match classify(ctx, lhs.get_type(ctx)) {
                TyK::Int(w) if (1..=128).contains(&w) => w,
                TyK::Ptr => st.target.ptr_bits,
                _ => return None,
            };
            let (x, y) = (
                self.const_bits(st, *lhs)? & bit_mask(w),
                self.const_bits(st, *rhs)? & bit_mask(w),
            );
            let (sx, sy) = (sign_ext(x, w), sign_ext(y, w));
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
        let [lhs, rhs] = a.as_slice() else { return None };
        let m = bit_mask(rw);
        let x = self.const_bits(st, *lhs).map(|v| v & m);
        let y = self.const_bits(st, *rhs).map(|v| v & m);
        if is!(AndOp) && (x == Some(0) || y == Some(0)) {
            return Some(0);
        }
        if is!(OrOp) && (x == Some(m) || y == Some(m)) {
            return Some(m);
        }
        let (x, y) = (x?, y?);
        Some(
            if is!(AddOp) {
                x.wrapping_add(y)
            } else if is!(SubOp) {
                x.wrapping_sub(y)
            } else if is!(AndOp) {
                x & y
            } else if is!(OrOp) {
                x | y
            } else if is!(XorOp) {
                x ^ y
            } else {
                return None;
            } & m,
        )
    }

    fn bind_sim_only(
        &mut self,
        ctx: &Context,
        st: &State,
        nb: Ptr<BasicBlock>,
        opnds: &[Value],
    ) -> bool {
        let na = nb.deref(ctx).get_num_arguments();
        if opnds.is_empty() && (na == 0 || all_void_args(ctx, nb)) {
            return true;
        }
        if opnds.len() != na {
            return false;
        }
        for (i, &val) in opnds.iter().enumerate() {
            let arg = nb.deref(ctx).get_argument(ctx, i);
            if let Some(bits) = self.const_bits(st, val) {
                self.consts.insert(arg, bits);
            }
            if let Some(po) = self
                .ptrs
                .get(&val)
                .cloned()
                .or_else(|| crate::constload::sym_off(ctx, st, val))
            {
                self.ptrs.insert(arg, po);
            }
        }
        true
    }

    /// True when jumping to `start` with `start_opnds` deterministically
    /// reaches a void `ReturnOp` through skippable markers and unconditional
    /// `BrOp`s (including `llvm.void` continuation block args).
    fn reaches_return(
        &self,
        ctx: &Context,
        st: &State,
        start: Ptr<BasicBlock>,
        start_opnds: &[Value],
    ) -> bool {
        let mut sim = self.clone();
        if !sim.bind_sim_only(ctx, st, start, start_opnds) {
            return false;
        }
        let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
        let mut b = start;
        for _ in 0..12 {
            if !visited.insert(b) {
                return false;
            }
            let os = ops(ctx, b);
            let Some((&t, rest)) = os.split_last() else { return false };
            if !rest.iter().all(|&o| skippable(ctx, st, o, true)) {
                return false;
            }
            if Operation::is_op::<ReturnOp>(t, ctx) {
                return t.deref(ctx).get_num_operands() == 0;
            }
            if Operation::is_op::<BrOp>(t, ctx) {
                let Some(nb) = t.deref(ctx).successors(ctx).next() else { return false };
                let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
                if !sim.bind_sim_only(ctx, st, nb, &opnds) {
                    return false;
                }
                b = nb;
                continue;
            }
            return false;
        }
        false
    }
}

/// True when the branch arm `(start, start_opnds)` hits an impure op (`CallOp`,
/// `StoreOp`, `UnreachableOp`, `SwitchOp`, or a cycle) before any runtime
/// `CondBrOp` or `ReturnOp`. Disambiguates the slow-drop work arm from the
/// next-field stage arm in multi-field drop glue (`Decor`, `Formatted<T>`).
fn is_impure_arm(
    ctx: &Context,
    st: &State,
    base_sim: &SimState,
    start: Ptr<BasicBlock>,
    start_opnds: &[Value],
) -> bool {
    let mut sim = base_sim.clone();
    if !sim.bind_sim_only(ctx, st, start, start_opnds) {
        return true;
    }
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut b = start;
    for _ in 0..6 {
        if !visited.insert(b) {
            return true;
        }
        let os = ops(ctx, b);
        let Some((&t, rest)) = os.split_last() else { return true };
        for &o in rest {
            if skippable(ctx, st, o, true) {
                continue;
            }
            if !pure_guard_op(ctx, st, o, true, true) {
                return true;
            }
            if let Some(bits) = sim.eval_op(ctx, st, o) {
                sim.consts.insert(o.deref(ctx).get_result(ctx, 0), bits);
            }
        }
        if Operation::is_op::<CondBrOp>(t, ctx) || Operation::is_op::<ReturnOp>(t, ctx) {
            return false;
        }
        if Operation::is_op::<BrOp>(t, ctx) {
            let Some(nb) = t.deref(ctx).successors(ctx).next() else { return true };
            let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
            if !sim.bind_sim_only(ctx, st, nb, &opnds) {
                return true;
            }
            b = nb;
            continue;
        }
        return true;
    }
    true
}

/// True when `start` reaches a merge block (`preds >= 2`) within a few
/// skippable-only `BrOp` hops. Disambiguates the outer `if skip { join } else
/// { drop_field(); join }` continuation arm when the `else` arm itself starts
/// with a bottom-up-copied sub-guard `CondBrOp`.
fn reaches_merge_via_empty_brs(
    ctx: &Context,
    st: &State,
    start: Ptr<BasicBlock>,
    start_opnds: &[Value],
) -> bool {
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut b = start;
    let mut opnds = start_opnds.to_vec();
    for _ in 0..4 {
        let na = b.deref(ctx).get_num_arguments();
        if !(opnds.is_empty() && (na == 0 || all_void_args(ctx, b)) || opnds.len() == na) {
            return false;
        }
        if b.preds(ctx).len() >= 2 {
            return true;
        }
        if !visited.insert(b) {
            return false;
        }
        let os = ops(ctx, b);
        let Some((&t, rest)) = os.split_last() else { return false };
        if !rest.iter().all(|&o| skippable(ctx, st, o, true)) || !Operation::is_op::<BrOp>(t, ctx) {
            return false;
        }
        let Some(nb) = t.deref(ctx).successors(ctx).next() else { return false };
        opnds = t.deref(ctx).operands(ctx).collect();
        b = nb;
    }
    false
}

fn bind_block_args(
    ctx: &Context,
    st: &State,
    nb: Ptr<BasicBlock>,
    opnds: &[Value],
    known: &mut FxHashSet<Value>,
    sim: &mut SimState,
    cur_steps: &mut Vec<Step>,
) -> bool {
    let na = nb.deref(ctx).get_num_arguments();
    if opnds.is_empty() && (na == 0 || all_void_args(ctx, nb)) {
        return true;
    }
    if opnds.len() != na {
        return false;
    }
    for (i, &val) in opnds.iter().enumerate() {
        let arg = nb.deref(ctx).get_argument(ctx, i);
        if let Some(bits) = sim.const_bits(st, val) {
            sim.consts.insert(arg, bits);
            known.insert(arg);
            cur_steps.push(Step::Const(arg, arg.get_type(ctx), ConstVal::Bits(bits)));
        } else if known.contains(&val) {
            known.insert(arg);
            cur_steps.push(Step::Bind(arg, val));
        }
    }
    true
}

/// Backward-slice dead pure ops (such as `assume` comparisons) out of `stages`
/// and return the count of surviving `Step::Op`s.
fn prune_guard(ctx: &Context, stages: &mut [GuardStage]) -> usize {
    let mut needed: FxHashSet<Value> = FxHashSet::default();
    let mut live_ops = 0usize;
    for stage in stages.iter_mut().rev() {
        needed.insert(stage.cond);
        let mut kept: Vec<Step> = Vec::with_capacity(stage.steps.len());
        for step in stage.steps.drain(..).rev() {
            match step {
                Step::Op(o) => {
                    if o.deref(ctx).results(ctx).any(|r| needed.contains(&r)) {
                        needed.extend(o.deref(ctx).operands(ctx));
                        live_ops += 1;
                        kept.push(Step::Op(o));
                    }
                }
                Step::Bind(a, v) => {
                    if needed.contains(&a) {
                        needed.insert(v);
                        kept.push(Step::Bind(a, v));
                    }
                }
                Step::Const(r, ty, cv) => {
                    if needed.contains(&r) {
                        kept.push(Step::Const(r, ty, cv));
                    }
                }
            }
        }
        kept.reverse();
        stage.steps = kept;
    }
    live_ops
}

/// `PLIRON_PARTINLINE_SLOT` (default on): `guard_of_multi`'s callee-own slot rule.
fn slot_rule() -> bool {
    crate::env_is("PLIRON_PARTINLINE_SLOT", "1")
}

/// `PLIRON_PARTINLINE_SLOTGEP=1` (opt-in): the slot rule also keys
/// constant-offset `gep`s of the callee's allocas.
fn slotgep_rule() -> bool {
    crate::env_is("PLIRON_PARTINLINE_SLOTGEP", "1")
}

fn guard_of_multi(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<Guard> {
    let bs = blocks(ctx, f);
    let Some(&entry) = bs.first() else { return None };
    let n = entry.deref(ctx).get_num_arguments();
    let params: Vec<Value> = (0..n).map(|i| entry.deref(ctx).get_argument(ctx, i)).collect();
    let mut known: FxHashSet<Value> = params.iter().copied().collect();
    let ok = |v: &Value, known: &FxHashSet<Value>| known.contains(v) || st.consts.get(*v).is_some();
    let mut sim = SimState::default();
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    visited.insert(entry);
    let mut stages: Vec<GuardStage> = Vec::new();
    let mut cur_steps: Vec<Step> = Vec::new();
    let mut scanned_ops = 0usize;
    let mut b = entry;
    // `PLIRON_PARTINLINE_SLOT` (default on, `=0` off): the prefix may keep values in
    // the callee's own allocas, as a slice's drop glue keeps its loop
    // counter before sroa (`alloca; store 0; br header; header: load; icmp
    // eq _, len`). A store of a known value to one of them records it, and
    // a load of the same slot and type reads it (nothing is cloned for
    // either). Any other use of such an alloca is not a known operand and
    // refuses the guard; the allocas themselves are never copied.
    let slot_on = slot_rule();
    // `PLIRON_PARTINLINE_SLOTGEP`: a constant-offset `gep` of such an
    // alloca is a slot too, keyed by (alloca, byte offset): tokio's
    // `RestoreOnPending` drop glue copies its 2-byte `Budget` into a temp
    // before sroa (`store tag, t; store v, gep t, 1; load t; load gep t,
    // 1`). A store drops every entry of its alloca that it overlaps.
    let slotgep_on = slot_on && slotgep_rule();
    // Pointer -> (alloca, byte offset).
    let mut own: FxHashMap<Value, (Value, i64)> = FxHashMap::default();
    // (alloca, offset) -> (size, stored value).
    let mut slots: FxHashMap<(Value, i64), (u64, Value)> = FxHashMap::default();

    for _ in 0..MAX_WALK_BLOCKS {
        let os = ops(ctx, b);
        let Some((&t, rest)) = os.split_last() else { return nog(100) };
        for &o in rest {
            if slot_on && Operation::get_op::<AllocaOp>(o, ctx).is_some() {
                let r = o.deref(ctx).get_result(ctx, 0);
                own.insert(r, (r, 0));
                continue;
            }
            if slotgep_on
                && Operation::is_op::<GetElementPtrOp>(o, ctx)
                && let Some(&(base, off)) = own.get(&o.deref(ctx).get_operand(ctx, 0))
                && let Some(k) = crate::sroa::gep_offset(ctx, st, o)
            {
                own.insert(o.deref(ctx).get_result(ctx, 0), (base, off.wrapping_add(k)));
                continue;
            }
            if slot_on && Operation::is_op::<StoreOp>(o, ctx) {
                let val = o.deref(ctx).get_operand(ctx, 0);
                let ptr = o.deref(ctx).get_operand(ctx, 1);
                let Some(&(base, off)) = own.get(&ptr) else { return nog(10) };
                if st.volatile.contains(o) || !ok(&val, &known) {
                    return nog(10);
                }
                let sz = crate::types::size_align(ctx, val.get_type(ctx)).0;
                if slotgep_on {
                    let end = off.saturating_add(sz as i64);
                    slots.retain(|&(b, o2), &mut (s2, _)| b != base || o2 >= end || o2.saturating_add(s2 as i64) <= off);
                }
                slots.insert((base, off), (sz, val));
                continue;
            }
            if slot_on
                && Operation::get_op::<LoadOp>(o, ctx).is_some()
                && !st.volatile.contains(o)
                && let Some(&key) = own.get(&o.deref(ctx).get_operand(ctx, 0))
                && let Some(&(_, val)) = slots.get(&key)
            {
                let r = o.deref(ctx).get_result(ctx, 0);
                if r.get_type(ctx) != val.get_type(ctx) {
                    return nog(11);
                }
                if let Some(bits) = sim.const_bits(st, val) {
                    sim.consts.insert(r, bits);
                    cur_steps.push(Step::Const(r, r.get_type(ctx), ConstVal::Bits(bits)));
                } else {
                    cur_steps.push(Step::Bind(r, val));
                }
                known.insert(r);
                continue;
            }
            if skippable(ctx, st, o, true) {
                continue;
            }
            if !pure_guard_op(ctx, st, o, true, true) {
                return nog(1);
            }
            if !o.deref(ctx).operands(ctx).all(|v| ok(&v, &known)) {
                if pliron_cfg::tracing_on() {
                    use pliron::printable::Printable;
                    tracing::trace!(target: "pliron::partinline", "rule 7 at {}", o.disp(ctx));
                }
                return nog(7);
            }
            scanned_ops += 1;
            if scanned_ops > MAX_SCAN_OPS {
                return nog(2);
            }
            if let Some(bits) = sim.eval_op(ctx, st, o) {
                let r = o.deref(ctx).get_result(ctx, 0);
                sim.consts.insert(r, bits);
                known.insert(r);
                cur_steps.push(Step::Const(r, r.get_type(ctx), ConstVal::Bits(bits)));
            } else {
                known.extend(o.deref(ctx).results(ctx));
                cur_steps.push(Step::Op(o));
            }
        }

        if Operation::is_op::<BrOp>(t, ctx) {
            let Some(nb) = t.deref(ctx).successors(ctx).next() else { return nog(101) };
            if !visited.insert(nb) {
                return nog(4);
            }
            let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
            if !bind_block_args(ctx, st, nb, &opnds, &mut known, &mut sim, &mut cur_steps) {
                return nog(4);
            }
            b = nb;
            continue;
        }

        let Some(cb) = Operation::get_op::<CondBrOp>(t, ctx) else { return nog(3) };
        let succs: Vec<Ptr<BasicBlock>> = t.deref(ctx).successors(ctx).collect();
        if succs.len() != 2 {
            return nog(5);
        }
        let cond = t.deref(ctx).get_operand(ctx, 0);
        if let Some(k) = sim.const_bits(st, cond) {
            let take_true = (k & 1) != 0;
            let nb = if take_true { succs[0] } else { succs[1] };
            let opnds = if take_true {
                cb.get_true_dest_operands(ctx)
            } else {
                cb.get_false_dest_operands(ctx)
            };
            if !visited.insert(nb)
                || !bind_block_args(ctx, st, nb, &opnds, &mut known, &mut sim, &mut cur_steps)
            {
                return nog(4);
            }
            b = nb;
            continue;
        }

        if succs[0] == succs[1] || !known.contains(&cond) {
            return nog(9);
        }
        let opnds0 = cb.get_true_dest_operands(ctx);
        let opnds1 = cb.get_false_dest_operands(ctx);
        let ret0 = sim.reaches_return(ctx, st, succs[0], &opnds0);
        let ret1 = sim.reaches_return(ctx, st, succs[1], &opnds1);
        match (ret0, ret1) {
            (true, false) | (false, true) => {
                stages.push(GuardStage {
                    steps: cur_steps,
                    cond,
                    continue_on_true: ret0,
                });
                let live_ops = prune_guard(ctx, &mut stages);
                let cap = if stages.len() == 1 { MAX_GUARD_OPS } else { MAX_MULTI_GUARD_OPS };
                if live_ops > cap {
                    return nog(2);
                }
                return Some(Guard {
                    params,
                    stages,
                    ret_val: None,
                });
            }
            (false, false) if stages.len() + 1 < MAX_STAGES => {
                let imp0 = is_impure_arm(ctx, st, &sim, succs[0], &opnds0);
                let imp1 = is_impure_arm(ctx, st, &sim, succs[1], &opnds1);
                let (continue_on_true, nb, opnds) = match (imp0, imp1) {
                    (false, true) => (true, succs[0], opnds0),
                    (true, false) => (false, succs[1], opnds1),
                    (false, false) => {
                        let m0 = reaches_merge_via_empty_brs(ctx, st, succs[0], &opnds0);
                        let m1 = reaches_merge_via_empty_brs(ctx, st, succs[1], &opnds1);
                        match (m0, m1) {
                            (true, false) => (true, succs[0], opnds0),
                            (false, true) => (false, succs[1], opnds1),
                            _ => return nog(6),
                        }
                    }
                    _ => return nog(6),
                };
                if !visited.insert(nb) {
                    return nog(4);
                }
                stages.push(GuardStage {
                    steps: std::mem::take(&mut cur_steps),
                    cond,
                    continue_on_true,
                });
                if !bind_block_args(ctx, st, nb, &opnds, &mut known, &mut sim, &mut cur_steps) {
                    return nog(4);
                }
                b = nb;
            }
            _ => return nog(6),
        }
    }
    nog(3)
}

fn guard_of(ctx: &Context, st: &State, f: Ptr<Operation>, wide: bool, multi: bool) -> Option<Guard> {
    if wide && multi {
        return guard_of_multi(ctx, st, f);
    }
    let bs = blocks(ctx, f);
    let Some(&entry) = bs.first() else { return None };
    let n = entry.deref(ctx).get_num_arguments();
    let params: Vec<Value> = (0..n).map(|i| entry.deref(ctx).get_argument(ctx, i)).collect();
    // `wide`: the guard may run on through `br`s, each into a block whose
    // only way in it is (inlining leaves a body's real entry a jump or
    // two in, its params passed as block arguments), with pure ops and
    // allocas (not copied) before each jump.
    let mut steps: Vec<Step> = Vec::new();
    let mut nops = 0usize;
    let mut b = entry;
    let term = loop {
        let os = ops(ctx, b);
        let Some((&t, rest)) = os.split_last() else { return nog(100) };
        for &o in rest {
            if wide && skippable(ctx, st, o, false) {
                continue;
            }
            if !pure_guard_op(ctx, st, o, wide, false) {
                return nog(1);
            }
            nops += 1;
            steps.push(Step::Op(o));
        }
        if nops > MAX_GUARD_OPS {
            return nog(2);
        }
        if Operation::get_op::<CondBrOp>(t, ctx).is_some() {
            break t;
        }
        if !wide || Operation::get_op::<BrOp>(t, ctx).is_none() || steps.len() > 4 * MAX_GUARD_OPS {
            return nog(3);
        }
        let Some(nb) = t.deref(ctx).successors(ctx).next() else { return nog(101) };
        let na = nb.deref(ctx).get_num_arguments();
        if nb == b || nb == entry || t.deref(ctx).get_num_operands() != na || nb.preds(ctx).len() != 1 {
            return nog(4);
        }
        for i in 0..na {
            steps.push(Step::Bind(nb.deref(ctx).get_argument(ctx, i), t.deref(ctx).get_operand(ctx, i)));
        }
        b = nb;
    };
    let succs: Vec<Ptr<BasicBlock>> = term.deref(ctx).successors(ctx).collect();
    if succs.len() != 2 || succs[0] == succs[1] || term.deref(ctx).get_num_operands() != 1 {
        return nog(5);
    }
    let ret_on_true = match (bare_return(ctx, st, succs[0], wide), bare_return(ctx, st, succs[1], wide)) {
        (true, false) => true,
        (false, true) => false,
        _ => return nog(6),
    };
    // Every operand is a parameter, a constant or an earlier step's
    // result: the clone can bind each of them at the call site.
    let mut known: FxHashSet<Value> = params.iter().copied().collect();
    let ok = |v: &Value, known: &FxHashSet<Value>| known.contains(v) || st.consts.get(*v).is_some();
    for step in &steps {
        match *step {
            Step::Op(o) => {
                if !o.deref(ctx).operands(ctx).all(|v| ok(&v, &known)) {
                    return nog(7);
                }
                known.extend(o.deref(ctx).results(ctx));
            }
            Step::Bind(a, v) => {
                if !ok(&v, &known) {
                    return nog(8);
                }
                known.insert(a);
            }
            Step::Const(r, _, _) => {
                known.insert(r);
            }
        }
    }
    let cond = term.deref(ctx).get_operand(ctx, 0);
    if !known.contains(&cond) {
        return nog(9);
    }
    Some(Guard {
        params,
        stages: vec![GuardStage {
            steps,
            cond,
            continue_on_true: ret_on_true,
        }],
        ret_val: None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PeekArg {
    ConstInt(u128),
    ConstSym(String, i64),
    Runtime,
}

fn is_i1_call(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    Operation::get_op::<CallOp>(op, ctx).is_some()
        && !st.invokes.contains(op)
        && op.deref(ctx).get_num_results() == 1
        && {
            let r = op.deref(ctx).get_result(ctx, 0);
            r.is_used(ctx) && matches!(classify(ctx, r.get_type(ctx)), TyK::Int(1))
        }
}

impl SimState {
    fn canon(&self, mut v: Value) -> Value {
        for _ in 0..16 {
            if let Some(&u) = self.aliases.get(&v)
                && u != v
            {
                v = u;
            } else {
                break;
            }
        }
        v
    }

    fn gep_byte_offset(&self, ctx: &Context, st: &State, op: Ptr<Operation>) -> Option<i64> {
        let gep = Operation::get_op::<GetElementPtrOp>(op, ctx)?;
        let mut cur = gep.src_elem_type(ctx);
        let mut off: i64 = 0;
        for (k, idx) in gep.indices(ctx).iter().enumerate() {
            let c: i64 = match idx {
                GepIndex::Constant(c) => *c as i64,
                GepIndex::Value(v) => {
                    let w = int_width(ctx, *v)?;
                    let bits = self.const_bits(st, *v)? & bit_mask(w);
                    i64::try_from(sign_ext(bits, w)).ok()?
                }
            };
            if k == 0 {
                let esz = crate::types::size_align(ctx, cur).0 as i64;
                off = off.checked_add(c.checked_mul(esz)?)?;
                continue;
            }
            match classify(ctx, cur) {
                TyK::Struct(fs, packed) => {
                    let cu = usize::try_from(c).ok()?;
                    let offs = crate::types::struct_offsets(ctx, &fs, packed).0;
                    off = off.checked_add(*offs.get(cu)? as i64)?;
                    cur = *fs.get(cu)?;
                }
                TyK::Array(e, _) | TyK::Vector(e, _) => {
                    cur = e;
                    let esz = crate::types::size_align(ctx, e).0 as i64;
                    off = off.checked_add(c.checked_mul(esz)?)?;
                }
                _ => return None,
            }
        }
        Some(off)
    }

    fn step_local_or_eval(
        &mut self,
        ctx: &Context,
        st: &State,
        images: &mut crate::constload::ImageCache,
        o: Ptr<Operation>,
        known: &mut FxHashSet<Value>,
        mut out_steps: Option<&mut Vec<Step>>,
        allow_runtime_loads: bool,
    ) -> bool {
        if Operation::is_op::<AllocaOp>(o, ctx) {
            let a = o.deref(ctx).get_result(ctx, 0);
            self.local_ptr_off.insert(a, (a, 0));
            return true;
        }
        if st.intrinsics.get(o).is_some_and(|s| {
            matches!(s.as_str(), "llvm.lifetime.start" | "llvm.lifetime.end")
                || s == "llvm.assume"
                || s.starts_with("llvm.dbg")
        }) {
            return true;
        }
        if st.intrinsics.get(o).map(|s| s.as_str()) == Some("llvm.memcpy") {
            if o.deref(ctx).get_num_operands() < 3 {
                return false;
            }
            let dst = o.deref(ctx).get_operand(ctx, 0);
            let src = o.deref(ctx).get_operand(ctx, 1);
            let len_v = o.deref(ctx).get_operand(ctx, 2);
            let (Some(&(droot, doff)), Some(&(sroot, soff)), Some(len_u)) = (
                self.local_ptr_off.get(&dst),
                self.local_ptr_off.get(&src),
                self.const_bits(st, len_v),
            ) else {
                return false;
            };
            if len_u > 64 {
                return false;
            }
            let len = len_u as i64;
            if (droot, doff) == (sroot, soff) || len == 0 {
                return true;
            }
            let copied_bytes: Vec<(i64, Option<u8>)> = (0..len)
                .map(|k| (doff + k, self.local_bytes.get(&(sroot, soff + k)).copied()))
                .collect();
            let copied_slots: Vec<(i64, (TypeHandle, Value, u64))> = self
                .local_slots
                .iter()
                .filter_map(|(&(r, o2), &entry)| {
                    if r == sroot && o2 >= soff && o2 + (entry.2 as i64) <= soff + len {
                        Some((doff + (o2 - soff), entry))
                    } else {
                        None
                    }
                })
                .collect();
            self.local_slots.retain(|&(r2, o2), &mut (_, _, sz2)| {
                r2 != droot || o2 + (sz2 as i64) <= doff || doff + len <= o2
            });
            for (at, mb) in copied_bytes {
                match mb {
                    Some(b) => {
                        self.local_bytes.insert((droot, at), b);
                    }
                    None => {
                        self.local_bytes.remove(&(droot, at));
                    }
                }
            }
            for (at, entry) in copied_slots {
                self.local_slots.insert((droot, at), entry);
            }
            return true;
        }
        if (Operation::is_op::<ConstantOp>(o, ctx)
            || Operation::is_op::<UndefOp>(o, ctx)
            || Operation::is_op::<PoisonOp>(o, ctx))
            && o.deref(ctx).get_num_results() == 1
        {
            let r = o.deref(ctx).get_result(ctx, 0);
            if st.consts.get(r).is_some() {
                return true;
            }
            if let TyK::Struct(fs, _) = classify(ctx, r.get_type(ctx)) {
                self.agg_fields.insert(r, vec![None; fs.len()]);
                return true;
            }
        }
        if let Some(iv) = Operation::get_op::<InsertValueOp>(o, ctx) {
            let idxs = iv.indices(ctx);
            if idxs.len() == 1 {
                let agg = o.deref(ctx).get_operand(ctx, 0);
                let val = o.deref(ctx).get_operand(ctx, 1);
                let idx = idxs[0] as usize;
                if (known.contains(&val) || st.consts.get(val).is_some())
                    && let Some(mut fs) = self.agg_fields.get(&agg).cloned()
                    && idx < fs.len()
                {
                    fs[idx] = Some(val);
                    self.agg_fields.insert(o.deref(ctx).get_result(ctx, 0), fs);
                    return true;
                }
            }
            return false;
        }
        if let Some(ev) = Operation::get_op::<ExtractValueOp>(o, ctx) {
            let idxs = ev.indices(ctx);
            if idxs.len() == 1 {
                let agg = o.deref(ctx).get_operand(ctx, 0);
                let idx = idxs[0] as usize;
                let res = o.deref(ctx).get_result(ctx, 0);
                let rty = res.get_type(ctx);
                if let Some(fs) = self.agg_fields.get(&agg)
                    && let Some(Some(fval)) = fs.get(idx).copied()
                {
                    if let Some(bits) = self.const_bits(st, fval) {
                        self.consts.insert(res, bits);
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Const(res, rty, ConstVal::Bits(bits)));
                        }
                    } else {
                        let root_f = self.canon(fval);
                        self.aliases.insert(res, root_f);
                        if let Some(po) = self
                            .ptrs
                            .get(&fval)
                            .cloned()
                            .or_else(|| crate::constload::sym_off(ctx, st, fval))
                        {
                            self.ptrs.insert(res, po);
                        }
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Bind(res, root_f));
                        }
                    }
                    return true;
                }
            }
            return false;
        }
        if Operation::is_op::<StoreOp>(o, ctx) && !st.volatile.contains(o) {
            let val = o.deref(ctx).get_operand(ctx, 0);
            let ptr = o.deref(ctx).get_operand(ctx, 1);
            let Some(&(root, off)) = self.local_ptr_off.get(&ptr) else {
                return false;
            };
            if !(known.contains(&val) || st.consts.get(val).is_some()) {
                return false;
            }
            let vty = val.get_type(ctx);
            let sz = crate::types::size_align(ctx, vty).0;
            if sz == 0 || sz > 16 {
                return false;
            }
            self.local_slots.retain(|&(r2, o2), &mut (_, _, sz2)| {
                r2 != root || o2 + (sz2 as i64) <= off || off + (sz as i64) <= o2
            });
            for k in 0..(sz as i64) {
                self.local_bytes.remove(&(root, off + k));
            }
            if let Some(bits) = self.const_bits(st, val) {
                let le = bits.to_le_bytes();
                for k in 0..(sz as usize) {
                    self.local_bytes.insert((root, off + (k as i64)), le[k]);
                }
            }
            self.local_slots.insert((root, off), (vty, val, sz));
            return true;
        }
        if Operation::is_op::<GetElementPtrOp>(o, ctx) {
            let base = o.deref(ctx).get_operand(ctx, 0);
            if let Some(&(root, boff)) = self.local_ptr_off.get(&base) {
                let Some(doff) = self.gep_byte_offset(ctx, st, o) else {
                    return false;
                };
                let Some(noff) = boff.checked_add(doff) else {
                    return false;
                };
                self.local_ptr_off
                    .insert(o.deref(ctx).get_result(ctx, 0), (root, noff));
                return true;
            }
            if let Some((sym, boff)) = self
                .ptrs
                .get(&base)
                .cloned()
                .or_else(|| crate::constload::sym_off(ctx, st, base))
                && let Some(doff) = self.gep_byte_offset(ctx, st, o)
                && let Some(noff) = boff.checked_add(doff)
            {
                self.ptrs
                    .insert(o.deref(ctx).get_result(ctx, 0), (sym, noff));
            }
        } else if Operation::is_op::<BitcastOp>(o, ctx) || Operation::is_op::<FreezeOp>(o, ctx) {
            let base = o.deref(ctx).get_operand(ctx, 0);
            if let Some(&loc) = self.local_ptr_off.get(&base) {
                self.local_ptr_off
                    .insert(o.deref(ctx).get_result(ctx, 0), loc);
                return true;
            }
            if let Some(po) = self
                .ptrs
                .get(&base)
                .cloned()
                .or_else(|| crate::constload::sym_off(ctx, st, base))
            {
                self.ptrs.insert(o.deref(ctx).get_result(ctx, 0), po);
            }
        }
        if Operation::is_op::<LoadOp>(o, ctx) && !st.volatile.contains(o) {
            let ptr = o.deref(ctx).get_operand(ctx, 0);
            let res = o.deref(ctx).get_result(ctx, 0);
            let rty = res.get_type(ctx);
            if let Some(&(root, off)) = self.local_ptr_off.get(&ptr) {
                if let Some(&(sty, sval, _)) = self.local_slots.get(&(root, off))
                    && sty == rty
                {
                    if let Some(bits) = self.const_bits(st, sval) {
                        self.consts.insert(res, bits);
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Const(res, rty, ConstVal::Bits(bits)));
                        }
                    } else {
                        let root_s = self.canon(sval);
                        self.aliases.insert(res, root_s);
                        if let Some(po) = self
                            .ptrs
                            .get(&sval)
                            .cloned()
                            .or_else(|| crate::constload::sym_off(ctx, st, sval))
                        {
                            self.ptrs.insert(res, po);
                        }
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Bind(res, root_s));
                        }
                    }
                    return true;
                }
                let sz = crate::types::size_align(ctx, rty).0;
                if let TyK::Int(rw) = classify(ctx, rty)
                    && (1..=128).contains(&rw)
                    && (1..=16).contains(&sz)
                {
                    let mut buf = [0u8; 16];
                    let mut all_ok = true;
                    for k in 0..(sz as usize) {
                        if let Some(&b) = self.local_bytes.get(&(root, off + (k as i64))) {
                            buf[k] = b;
                        } else {
                            all_ok = false;
                            break;
                        }
                    }
                    if all_ok {
                        let bits = u128::from_le_bytes(buf) & bit_mask(rw);
                        self.consts.insert(res, bits);
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Const(res, rty, ConstVal::Bits(bits)));
                        }
                        return true;
                    }
                }
                return false;
            }
            if let Some((sym, off)) = self
                .ptrs
                .get(&ptr)
                .cloned()
                .or_else(|| crate::constload::sym_off(ctx, st, ptr))
                && let Some(cv) = crate::constload::fold_at(ctx, st, images, &sym, off, rty)
            {
                match cv {
                    ConstVal::Bits(bits) => {
                        self.consts.insert(res, bits);
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Const(res, rty, ConstVal::Bits(bits)));
                        }
                        return true;
                    }
                    ConstVal::Zero => {
                        self.consts.insert(res, 0);
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Const(res, rty, ConstVal::Zero));
                        }
                        return true;
                    }
                    ConstVal::Sym { sym: s2, off: o2 } => {
                        self.ptrs.insert(res, (s2.clone(), o2));
                        known.insert(res);
                        if let Some(steps) = out_steps.as_mut() {
                            steps.push(Step::Const(res, rty, ConstVal::Sym { sym: s2, off: o2 }));
                        }
                        return true;
                    }
                    _ => {}
                }
            }
            let cptr = self.canon(ptr);
            if let Some(&prev) = self.runtime_loads.get(&(cptr, rty)) {
                let root_p = self.canon(prev);
                self.aliases.insert(res, root_p);
                known.insert(res);
                if let Some(steps) = out_steps.as_mut() {
                    steps.push(Step::Bind(res, root_p));
                }
                return true;
            }
            if !allow_runtime_loads {
                return false;
            }
            self.runtime_loads.insert((cptr, rty), res);
        }
        if !pure_guard_op(ctx, st, o, true, true) {
            return false;
        }
        if !o
            .deref(ctx)
            .operands(ctx)
            .all(|v| known.contains(&v) || st.consts.get(v).is_some())
        {
            return false;
        }
        if let Some(bits) = self.eval_op(ctx, st, o) {
            let r = o.deref(ctx).get_result(ctx, 0);
            self.consts.insert(r, bits);
            known.insert(r);
            if let Some(steps) = out_steps.as_mut() {
                steps.push(Step::Const(r, r.get_type(ctx), ConstVal::Bits(bits)));
            }
        } else {
            known.extend(o.deref(ctx).results(ctx));
            if let Some(steps) = out_steps.as_mut() {
                steps.push(Step::Op(o));
            }
        }
        true
    }

    fn reaches_i1_return(
        &self,
        ctx: &Context,
        st: &State,
        images: &mut crate::constload::ImageCache,
        base_known: &FxHashSet<Value>,
        start: Ptr<BasicBlock>,
        start_opnds: &[Value],
    ) -> Option<u128> {
        let mut sim = self.clone();
        let mut known = base_known.clone();
        let mut dummy_steps = Vec::new();
        if !bind_block_args_ext(ctx, st, start, start_opnds, &mut known, &mut sim, &mut dummy_steps)
        {
            return None;
        }
        let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
        let mut b = start;
        for _ in 0..8 {
            if !visited.insert(b) {
                return None;
            }
            let os = ops(ctx, b);
            let (&t, rest) = os.split_last()?;
            for &o in rest {
                if !sim.step_local_or_eval(ctx, st, images, o, &mut known, None, false) {
                    return None;
                }
            }
            if Operation::is_op::<ReturnOp>(t, ctx) {
                if t.deref(ctx).get_num_operands() != 1 {
                    return None;
                }
                let rv = t.deref(ctx).get_operand(ctx, 0);
                return sim.const_bits(st, rv).map(|x| x & 1);
            }
            if Operation::is_op::<BrOp>(t, ctx) {
                let nb = t.deref(ctx).successors(ctx).next()?;
                let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
                if !bind_block_args_ext(
                    ctx,
                    st,
                    nb,
                    &opnds,
                    &mut known,
                    &mut sim,
                    &mut dummy_steps,
                ) {
                    return None;
                }
                b = nb;
                continue;
            }
            if let Some(cb) = Operation::get_op::<CondBrOp>(t, ctx) {
                let succs: Vec<Ptr<BasicBlock>> = t.deref(ctx).successors(ctx).collect();
                if succs.len() != 2 {
                    return None;
                }
                let k = sim.const_bits(st, t.deref(ctx).get_operand(ctx, 0))?;
                let take_true = (k & 1) != 0;
                let nb = if take_true { succs[0] } else { succs[1] };
                let opnds = if take_true {
                    cb.get_true_dest_operands(ctx)
                } else {
                    cb.get_false_dest_operands(ctx)
                };
                if !bind_block_args_ext(
                    ctx,
                    st,
                    nb,
                    &opnds,
                    &mut known,
                    &mut sim,
                    &mut dummy_steps,
                ) {
                    return None;
                }
                b = nb;
                continue;
            }
            return None;
        }
        None
    }

    fn reaches_zero_load_false_condbr(
        &self,
        ctx: &Context,
        st: &State,
        images: &mut crate::constload::ImageCache,
        base_known: &FxHashSet<Value>,
        start: Ptr<BasicBlock>,
        start_opnds: &[Value],
    ) -> bool {
        let mut sim = self.clone();
        let mut known = base_known.clone();
        let mut dummy_steps = Vec::new();
        if !bind_block_args_ext(ctx, st, start, start_opnds, &mut known, &mut sim, &mut dummy_steps)
        {
            return false;
        }
        let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
        let mut b = start;
        for _ in 0..4 {
            if !visited.insert(b) {
                return false;
            }
            let os = ops(ctx, b);
            let Some((&t, rest)) = os.split_last() else {
                return false;
            };
            for &o in rest {
                if !sim.step_local_or_eval(ctx, st, images, o, &mut known, None, false) {
                    return false;
                }
            }
            if Operation::is_op::<BrOp>(t, ctx) {
                let Some(nb) = t.deref(ctx).successors(ctx).next() else {
                    return false;
                };
                let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
                if !bind_block_args_ext(
                    ctx,
                    st,
                    nb,
                    &opnds,
                    &mut known,
                    &mut sim,
                    &mut dummy_steps,
                ) {
                    return false;
                }
                b = nb;
                continue;
            }
            if let Some(cb) = Operation::get_op::<CondBrOp>(t, ctx) {
                let succs: Vec<Ptr<BasicBlock>> = t.deref(ctx).successors(ctx).collect();
                if succs.len() != 2 {
                    return false;
                }
                if let Some(k) = sim.const_bits(st, t.deref(ctx).get_operand(ctx, 0)) {
                    let take_true = (k & 1) != 0;
                    let nb = if take_true { succs[0] } else { succs[1] };
                    let opnds = if take_true {
                        cb.get_true_dest_operands(ctx)
                    } else {
                        cb.get_false_dest_operands(ctx)
                    };
                    if !bind_block_args_ext(
                        ctx,
                        st,
                        nb,
                        &opnds,
                        &mut known,
                        &mut sim,
                        &mut dummy_steps,
                    ) {
                        return false;
                    }
                    b = nb;
                    continue;
                }
                let opnds0 = cb.get_true_dest_operands(ctx);
                let opnds1 = cb.get_false_dest_operands(ctx);
                let r0 = sim.reaches_i1_return(ctx, st, images, &known, succs[0], &opnds0);
                let r1 = sim.reaches_i1_return(ctx, st, images, &known, succs[1], &opnds1);
                return matches!((r0, r1), (Some(0), None) | (None, Some(0)));
            }
            return false;
        }
        false
    }
}

fn bind_block_args_ext(
    ctx: &Context,
    st: &State,
    nb: Ptr<BasicBlock>,
    opnds: &[Value],
    known: &mut FxHashSet<Value>,
    sim: &mut SimState,
    cur_steps: &mut Vec<Step>,
) -> bool {
    let na = nb.deref(ctx).get_num_arguments();
    if opnds.is_empty() && (na == 0 || all_void_args(ctx, nb)) {
        return true;
    }
    if opnds.len() != na {
        return false;
    }
    for (i, &val) in opnds.iter().enumerate() {
        let arg = nb.deref(ctx).get_argument(ctx, i);
        if let Some(&loc) = sim.local_ptr_off.get(&val) {
            sim.local_ptr_off.insert(arg, loc);
            continue;
        }
        if let Some(fs) = sim.agg_fields.get(&val).cloned() {
            sim.agg_fields.insert(arg, fs);
            continue;
        }
        if let Some(po) = sim
            .ptrs
            .get(&val)
            .cloned()
            .or_else(|| crate::constload::sym_off(ctx, st, val))
        {
            sim.ptrs.insert(arg, po);
        }
        if let Some(bits) = sim.const_bits(st, val) {
            sim.consts.insert(arg, bits);
            known.insert(arg);
            cur_steps.push(Step::Const(arg, arg.get_type(ctx), ConstVal::Bits(bits)));
        } else if known.contains(&val) {
            let root_v = sim.canon(val);
            sim.aliases.insert(arg, root_v);
            known.insert(arg);
            cur_steps.push(Step::Bind(arg, root_v));
        } else {
            return false;
        }
    }
    true
}

/// Extract a compact (`<= 1` runtime load, `<= 4` runtime ops, `<= 2` stages)
/// fast `return false` (`0: i1`) entry guard for an out-of-line `bool` callee
/// specialized to `args_key` (`PLIRON_PARTINLINE_PEEK=1`).
fn peek_guard_of(
    ctx: &Context,
    st: &State,
    images: &mut crate::constload::ImageCache,
    f: Ptr<Operation>,
    args_key: &[PeekArg],
) -> Option<Guard> {
    const MAX_PEEK_BLOCKS: usize = 24;
    const MAX_PEEK_SCAN_OPS: usize = 96;
    const MAX_PEEK_LIVE_OPS: usize = 16;
    const MAX_PEEK_LIVE_LOADS: usize = 1;

    let bs = blocks(ctx, f);
    let &entry = bs.first()?;
    let n = entry.deref(ctx).get_num_arguments();
    if n != args_key.len() {
        return None;
    }
    let params: Vec<Value> = (0..n).map(|i| entry.deref(ctx).get_argument(ctx, i)).collect();
    let mut known: FxHashSet<Value> = params.iter().copied().collect();
    let mut sim = SimState::default();
    for (i, ka) in args_key.iter().enumerate() {
        match ka {
            PeekArg::ConstInt(bits) => {
                sim.consts.insert(params[i], *bits);
            }
            PeekArg::ConstSym(sym, off) => {
                sim.ptrs.insert(params[i], (sym.clone(), *off));
            }
            PeekArg::Runtime => {}
        }
    }

    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    visited.insert(entry);
    let mut stages: Vec<GuardStage> = Vec::new();
    let mut cur_steps: Vec<Step> = Vec::new();
    let mut scanned_ops = 0usize;
    let mut b = entry;

    for _ in 0..MAX_PEEK_BLOCKS {
        let os = ops(ctx, b);
        let (&t, rest) = os.split_last()?;
        for &o in rest {
            scanned_ops += 1;
            if scanned_ops > MAX_PEEK_SCAN_OPS {
                return None;
            }
            if !sim.step_local_or_eval(ctx, st, images, o, &mut known, Some(&mut cur_steps), true) {
                return None;
            }
        }
        if Operation::is_op::<BrOp>(t, ctx) {
            let nb = t.deref(ctx).successors(ctx).next()?;
            if !visited.insert(nb) {
                return None;
            }
            let opnds: Vec<Value> = t.deref(ctx).operands(ctx).collect();
            if !bind_block_args_ext(ctx, st, nb, &opnds, &mut known, &mut sim, &mut cur_steps) {
                return None;
            }
            b = nb;
            continue;
        }
        let cb = Operation::get_op::<CondBrOp>(t, ctx)?;
        let succs: Vec<Ptr<BasicBlock>> = t.deref(ctx).successors(ctx).collect();
        if succs.len() != 2 {
            return None;
        }
        let cond = t.deref(ctx).get_operand(ctx, 0);
        if let Some(k) = sim.const_bits(st, cond) {
            let take_true = (k & 1) != 0;
            let nb = if take_true { succs[0] } else { succs[1] };
            let opnds = if take_true {
                cb.get_true_dest_operands(ctx)
            } else {
                cb.get_false_dest_operands(ctx)
            };
            if !visited.insert(nb)
                || !bind_block_args_ext(ctx, st, nb, &opnds, &mut known, &mut sim, &mut cur_steps)
            {
                return None;
            }
            b = nb;
            continue;
        }
        if succs[0] == succs[1] || !known.contains(&cond) {
            return None;
        }
        let opnds0 = cb.get_true_dest_operands(ctx);
        let opnds1 = cb.get_false_dest_operands(ctx);
        let r0 = sim.reaches_i1_return(ctx, st, images, &known, succs[0], &opnds0);
        let r1 = sim.reaches_i1_return(ctx, st, images, &known, succs[1], &opnds1);
        match (r0, r1) {
            (Some(0), None) | (None, Some(0)) => {
                stages.push(GuardStage {
                    steps: cur_steps,
                    cond,
                    continue_on_true: r0 == Some(0),
                });
                let live_ops = prune_guard(ctx, &mut stages);
                let live_loads: usize = stages
                    .iter()
                    .flat_map(|s| &s.steps)
                    .filter(|st_op| matches!(st_op, Step::Op(o) if Operation::is_op::<LoadOp>(*o, ctx)))
                    .count();
                if live_ops > MAX_PEEK_LIVE_OPS || live_loads > MAX_PEEK_LIVE_LOADS {
                    return None;
                }
                return Some(Guard {
                    params,
                    stages,
                    ret_val: Some(0),
                });
            }
            (None, None) if stages.is_empty() => {
                let z0 =
                    sim.reaches_zero_load_false_condbr(ctx, st, images, &known, succs[0], &opnds0);
                let z1 =
                    sim.reaches_zero_load_false_condbr(ctx, st, images, &known, succs[1], &opnds1);
                let (continue_on_true, nb, opnds) = match (z0, z1) {
                    (true, false) => (true, succs[0], opnds0),
                    (false, true) => (false, succs[1], opnds1),
                    _ => return None,
                };
                if !visited.insert(nb) {
                    return None;
                }
                stages.push(GuardStage {
                    steps: std::mem::take(&mut cur_steps),
                    cond,
                    continue_on_true,
                });
                if !bind_block_args_ext(ctx, st, nb, &opnds, &mut known, &mut sim, &mut cur_steps)
                {
                    return None;
                }
                b = nb;
            }
            _ => return None,
        }
    }
    None
}

fn is_void_call(ctx: &Context, op: Ptr<Operation>) -> bool {
    Operation::get_op::<CallOp>(op, ctx).is_some()
        && op.deref(ctx).get_num_results() <= 1
        && (op.deref(ctx).get_num_results() == 0
            || !op.deref(ctx).get_result(ctx, 0).is_used(ctx))
}

fn rewrite_site(
    ctx: &mut Context,
    st: &mut State,
    rw: &mut IRRewriter<DummyListener>,
    call: Ptr<Operation>,
    cs: &str,
    g: &Guard,
    expect: bool,
    tron: bool,
) -> bool {
    let args = Operation::get_op::<CallOp>(call, ctx).unwrap().args(ctx);
    if args.len() != g.params.len() || !pliron_cfg::bisect("partinline") {
        return false;
    }
    let block = call.deref(ctx).get_parent_block().unwrap();
    let region = block.deref(ctx).get_parent_region().unwrap();
    let loc = call.deref(ctx).loc();
    let bcount = st.prof_bcount.get(block).copied();

    // Split right after `call`: `block` holds stage 0, `callb` holds `call`,
    // any intermediate conjunctive stages get fresh blocks `stage_bs`, and
    // everything after `call` continues in `cont`.
    let cont = rw.split_block(ctx, block, OpInsertionPoint::AfterOperation(call), None);
    let (call_br_args, fast_ret) = if let Some(bit) = g.ret_val {
        let orig_res = call.deref(ctx).get_result(ctx, 0);
        let i1_ty = orig_res.get_type(ctx);
        let phi_idx = BasicBlock::push_argument(cont, ctx, i1_ty);
        let phi_val = cont.deref(ctx).get_argument(ctx, phi_idx);
        orig_res.replace_all_uses_with(ctx, &phi_val);
        let fret = crate::sroa::mk_const(ctx, st, i1_ty, ConstVal::Bits(bit & 1));
        (vec![orig_res], Some(fret))
    } else {
        (vec![], None)
    };
    let callb = BasicBlock::new(ctx, None, vec![]);
    callb.insert_at_back(region, ctx);
    call.unlink(ctx);
    call.insert_at_back(callb, ctx);
    let br = BrOp::new(ctx, cont, call_br_args).get_operation();
    br.deref_mut(ctx).set_loc(loc.clone());
    br.insert_at_back(callb, ctx);

    let m = g.stages.len();
    let mut stage_bs: Vec<Ptr<BasicBlock>> = Vec::with_capacity(m.saturating_sub(1));
    for _ in 1..m {
        let sb = BasicBlock::new(ctx, None, vec![]);
        sb.insert_at_back(region, ctx);
        if let Some(c) = bcount {
            st.prof_bcount.insert(sb, c);
        }
        stage_bs.push(sb);
    }

    // Bind params to args; constants are side-table values so the caller gets
    // its own copies.
    let mut map = IrMapping::new();
    for (&p, &a) in g.params.iter().zip(&args) {
        map.map_value(p, a);
    }
    for (j, stage) in g.stages.iter().enumerate() {
        let cur_b = if j == 0 { block } else { stage_bs[j - 1] };
        let next_b = if j + 1 < m { stage_bs[j] } else { cont };
        for step in &stage.steps {
            match step {
                Step::Const(r, ty, cv) => {
                    let nv = crate::sroa::mk_const(ctx, st, *ty, cv.clone());
                    map.map_value(*r, nv);
                }
                Step::Bind(a, v) => {
                    let nv = match map.lookup_value(*v) {
                        Some(nv) => nv,
                        None => {
                            let cv = st.consts.get(*v).cloned().expect("guard_of checked the binding");
                            crate::sroa::mk_const(ctx, st, v.get_type(ctx), cv)
                        }
                    };
                    map.map_value(*a, nv);
                }
                Step::Op(o) => {
                    let operands: Vec<Value> = o.deref(ctx).operands(ctx).collect();
                    for v in operands {
                        if let Some(cv) = st.consts.get(v).cloned()
                            && map.lookup_value(v).is_none()
                        {
                            let nv = crate::sroa::mk_const(ctx, st, v.get_type(ctx), cv);
                            map.map_value(v, nv);
                        }
                    }
                    let no = clone_operation(*o, ctx, rw, &mut map);
                    no.insert_at_back(cur_b, ctx);
                }
            }
        }
        let cond = map
            .lookup_value(stage.cond)
            .expect("guard_of checked cond binding");
        let cont_args: Vec<Value> = if j + 1 == m {
            fast_ret.into_iter().collect()
        } else {
            vec![]
        };
        let (t, ta, f, fa) = if stage.continue_on_true {
            (next_b, cont_args, callb, vec![])
        } else {
            (callb, vec![], next_b, cont_args)
        };
        let cbr = CondBrOp::new(ctx, cond, t, ta, f, fa).get_operation();
        cbr.deref_mut(ctx).set_loc(loc.clone());
        cbr.insert_at_back(cur_b, ctx);
        // Expect the side where the callee skips work: the inliner kept the
        // call because the rest is big, and skipping is what the copy is for.
        // `PLIRON_PARTINLINE_EXPECT=0`: no expectation.
        if expect {
            st.expect.insert(cbr, stage.continue_on_true);
        }
    }
    if let Some(c) = bcount {
        st.prof_bcount.insert(cont, c);
    }
    if tron {
        let caller = region.deref(ctx).get_parent_op();
        let cname = st
            .funcs
            .iter()
            .find(|(_, fi)| fi.op == caller)
            .map(|(s, _)| s.as_str())
            .unwrap_or("?");
        tracing::debug!(target: "pliron::partinline", "guard of {cs} ({} stages) copied into {cname}", g.stages.len());
    }
    true
}

/// Deterministic post-order over direct void-call edges among `fns` so a
/// wrapper drop-glue function (`Vec<T>`, `Formatted<T>`) receives its leaf
/// callees' guards (`RawVec<T>`, `Decor`) before `guard_of` inspects it.
fn bottom_up_order(ctx: &Context, st: &State, fns: &[(String, Ptr<Operation>)]) -> Vec<usize> {
    let idx_of: FxHashMap<&str, usize> = fns
        .iter()
        .enumerate()
        .map(|(i, (s, _))| (s.as_str(), i))
        .collect();
    let mut callees: Vec<Vec<usize>> = Vec::with_capacity(fns.len());
    for (i, (_, f)) in fns.iter().enumerate() {
        let mut cs: Vec<usize> = Vec::new();
        for b in blocks(ctx, *f) {
            for op in ops(ctx, b) {
                if !is_void_call(ctx, op) {
                    continue;
                }
                if let Some(c) = direct_callee(ctx, st, op)
                    && let Some(&ci) = idx_of.get(c.as_str())
                    && ci != i
                    && !cs.contains(&ci)
                {
                    cs.push(ci);
                }
            }
        }
        callees.push(cs);
    }
    let mut state = vec![0u8; fns.len()];
    let mut order = Vec::with_capacity(fns.len());
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for root in 0..fns.len() {
        if state[root] != 0 {
            continue;
        }
        state[root] = 1;
        stack.push((root, 0));
        while let Some((u, pos)) = stack.last_mut() {
            if *pos < callees[*u].len() {
                let v = callees[*u][*pos];
                *pos += 1;
                if state[v] == 0 {
                    state[v] = 1;
                    stack.push((v, 0));
                }
            } else {
                let done = *u;
                state[done] = 2;
                stack.pop();
                order.push(done);
            }
        }
    }
    order
}

pub fn run(ctx: &mut Context, st: &mut State) -> usize {
    let n = run_with_multi(ctx, st, crate::env_is("PLIRON_PARTINLINE_MULTI", "1"));
    // `PLIRON_FASTPATH` (opt-in): value-returning callees, by cloning the
    // blocks themselves instead of extracting a condition.
    n + crate::fastpath::run(ctx, st)
}

pub fn run_with_multi(ctx: &mut Context, st: &mut State, multi: bool) -> usize {
    let mut guards: FxHashMap<String, Guard> = FxHashMap::default();
    let fns: Vec<(String, Ptr<Operation>)> = st
        .funcs
        .iter()
        .filter(|(_, fi)| crate::opt_body(ctx, st, fi.op))
        .map(|(s, fi)| (s.clone(), fi.op))
        .collect();
    let tron = pliron_cfg::tracing_on();
    // `PLIRON_PARTINLINE_WIDE=1`: drop glue guards may also `select`,
    // `sext` and add/sub/and/or/xor (a niche decoded before the compare:
    // `Cow`'s drop glue is `tag = cap == MIN ? 1 : 0; if tag != 0 {
    // return }`), and run on through jumps, allocas and lifetime markers.
    let wide_cfg = crate::env_is("PLIRON_PARTINLINE_WIDE", "1");
    let expect = !crate::env_is("PLIRON_PARTINLINE_EXPECT", "0");
    let mut rw = IRRewriter::<DummyListener>::default();

    if multi {
        let order = bottom_up_order(ctx, st, &fns);
        let mut sites_done = 0usize;
        let mut n = 0usize;
        for idx in order {
            let (ref s, f) = fns[idx];
            if !guards.is_empty() && sites_done < MAX_SITES_MULTI {
                let mut doomed: Option<FxHashSet<Ptr<BasicBlock>>> = None;
                let mut calls_in_f: Vec<(Ptr<Operation>, String)> = Vec::new();
                'b: for b in blocks(ctx, f) {
                    for op in ops(ctx, b) {
                        if !is_void_call(ctx, op) {
                            continue;
                        }
                        let Some(cs) = direct_callee(ctx, st, op) else { continue };
                        if cs == s || !guards.contains_key(cs) {
                            continue;
                        }
                        if doomed
                            .get_or_insert_with(|| crate::inline::doomed_blocks(ctx, st, f))
                            .contains(&b)
                        {
                            break;
                        }
                        calls_in_f.push((op, cs.clone()));
                        if sites_done + calls_in_f.len() >= MAX_SITES_MULTI {
                            break 'b;
                        }
                    }
                }
                for (call, cs) in calls_in_f {
                    sites_done += 1;
                    let g = &guards[&cs];
                    if rewrite_site(ctx, st, &mut rw, call, &cs, g, expect, tron) {
                        n += 1;
                    }
                }
            }
            let wide = wide_cfg && crate::inline::is_drop_glue_sym(s);
            if let Some(g) = guard_of(ctx, st, f, wide, true) {
                if tron {
                    tracing::debug!(target: "pliron::partinline", "guard {s} ({} stages)", g.stages.len());
                }
                guards.insert(s.clone(), g);
            } else if tron && crate::inline::is_drop_glue_sym(s) {
                let entry_ops: Vec<String> = blocks(ctx, f)
                    .first()
                    .map(|&b| ops(ctx, b).iter().map(|&o| Operation::get_opid(o, ctx).to_string()).collect())
                    .unwrap_or_default();
                tracing::debug!(target: "pliron::partinline", "no guard {s}: entry {entry_ops:?}");
            }
        }
        if tron {
            tracing::debug!(target: "pliron::partinline", "{} functions, {} guards, {} sites", fns.len(), guards.len(), n);
        }
        if peek_on() && sites_done < MAX_SITES_MULTI {
            n += run_peek(ctx, st, &mut rw, &fns, expect, tron, MAX_SITES_MULTI - sites_done);
        }
        return n;
    }

    for (s, f) in &fns {
        // Wide shapes on drop glue only: there the guard usually skips the
        // call. On a plain function's fast-path test (serde_json's
        // `parse_str`, pulldown-cmark's byte scanner) the copy mostly
        // falls through to a call that tests again: json +0.23%.
        let wide = wide_cfg && crate::inline::is_drop_glue_sym(s);
        if let Some(g) = guard_of(ctx, st, *f, wide, false) {
            if tron {
                tracing::debug!(target: "pliron::partinline", "guard {s}");
            }
            guards.insert(s.clone(), g);
        } else if tron && crate::inline::is_drop_glue_sym(s) {
            let entry_ops: Vec<String> = blocks(ctx, *f)
                .first()
                .map(|&b| ops(ctx, b).iter().map(|&o| Operation::get_opid(o, ctx).to_string()).collect())
                .unwrap_or_default();
            tracing::debug!(target: "pliron::partinline", "no guard {s}: entry {entry_ops:?}");
        }
    }
    if tron {
        tracing::debug!(target: "pliron::partinline", "{} functions, {} guards", fns.len(), guards.len());
    }
    if guards.is_empty() {
        return 0;
    }
    // Sites: direct void calls to a guarded callee from another function.
    let mut sites: Vec<(Ptr<Operation>, String)> = Vec::new();
    'f: for (caller, f) in &fns {
        for b in blocks(ctx, *f) {
            for op in ops(ctx, b) {
                if !is_void_call(ctx, op) {
                    continue;
                }
                let Some(cs) = direct_callee(ctx, st, op) else { continue };
                if cs == caller || !guards.contains_key(cs) {
                    continue;
                }
                sites.push((op, cs.clone()));
                if sites.len() >= MAX_SITES {
                    break 'f;
                }
            }
        }
    }
    let mut n = 0;
    for (call, cs) in sites {
        let g = &guards[&cs];
        if rewrite_site(ctx, st, &mut rw, call, &cs, g, expect, tron) {
            n += 1;
        }
    }
    if peek_on() && n < MAX_SITES {
        n += run_peek(ctx, st, &mut rw, &fns, expect, tron, MAX_SITES - n);
    }
    n
}

fn run_peek(
    ctx: &mut Context,
    st: &mut State,
    rw: &mut IRRewriter<DummyListener>,
    fns: &[(String, Ptr<Operation>)],
    expect: bool,
    tron: bool,
    budget: usize,
) -> usize {
    let mut cands: FxHashMap<&str, Ptr<Operation>> = FxHashMap::default();
    for (s, f) in fns {
        let Some(fi) = st.funcs.get(s.as_str()) else {
            continue;
        };
        if fi.cold {
            continue;
        }
        let TyK::Func(ret_ty, _, false) = classify(ctx, fi.ty) else {
            continue;
        };
        if !matches!(classify(ctx, ret_ty), TyK::Int(1)) {
            continue;
        }
        let nops: usize = blocks(ctx, *f).into_iter().map(|b| ops(ctx, b).len()).sum();
        if (24..=1200).contains(&nops) {
            cands.insert(s.as_str(), *f);
        }
    }
    if cands.is_empty() {
        return 0;
    }
    let mut images = crate::constload::ImageCache::default();
    let mut cache: FxHashMap<(String, Vec<PeekArg>), Option<Guard>> = FxHashMap::default();
    let mut sites: Vec<(Ptr<Operation>, String, Guard)> = Vec::new();
    'f: for (caller, f) in fns {
        let mut doomed: Option<FxHashSet<Ptr<BasicBlock>>> = None;
        for b in blocks(ctx, *f) {
            for op in ops(ctx, b) {
                if !is_i1_call(ctx, st, op) {
                    continue;
                }
                let Some(cs) = direct_callee(ctx, st, op) else {
                    continue;
                };
                if cs == caller {
                    continue;
                }
                let Some(&cf) = cands.get(cs.as_str()) else {
                    continue;
                };
                if doomed
                    .get_or_insert_with(|| crate::inline::doomed_blocks(ctx, st, *f))
                    .contains(&b)
                {
                    break;
                }
                let args = Operation::get_op::<CallOp>(op, ctx).unwrap().args(ctx);
                let key: Vec<PeekArg> = args
                    .iter()
                    .map(|&a| match st.consts.get(a) {
                        Some(ConstVal::Bits(bits)) => PeekArg::ConstInt(*bits),
                        Some(ConstVal::Zero) => PeekArg::ConstInt(0),
                        _ => match crate::constload::sym_off(ctx, st, a) {
                            Some((sym, off)) => PeekArg::ConstSym(sym, off),
                            None => PeekArg::Runtime,
                        },
                    })
                    .collect();
                let cs_owned = cs.to_string();
                let maybe_g = cache
                    .entry((cs_owned.clone(), key))
                    .or_insert_with_key(|(_, k)| peek_guard_of(ctx, st, &mut images, cf, k))
                    .clone();
                if let Some(g) = maybe_g {
                    sites.push((op, cs_owned, g));
                    if sites.len() >= budget {
                        break 'f;
                    }
                }
            }
        }
    }
    let mut n = 0;
    for (call, cs, g) in sites {
        if rewrite_site(ctx, st, rw, call, &cs, &g, expect, tron) {
            n += 1;
        }
    }
    if tron && n > 0 {
        tracing::debug!(target: "pliron::partinline", "peek guards: {n} sites rewritten");
    }
    n
}
