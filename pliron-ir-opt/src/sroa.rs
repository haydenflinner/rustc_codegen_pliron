//! SROA + mem2reg. codegen_ssa puts every non-SSA local in a byte-array
//! alloca; this splits each non-escaping alloca into one alloca per accessed
//! slice (expanding constant-size memcpy/memmove/memset into per-slice
//! loads/stores) and marks the slices in `State::promoted`. Lowering turns a
//! promoted alloca into Cranelift `Variable`s, so SSA construction (including
//! across `try_call` exception edges) is done by cranelift-frontend.
//! `PLIRON_SROA=0` disables it.

use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::{CallOpCallable, CallOpInterface};
use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed, TypedHandle};
use pliron::value::Value;
use pliron_llvm::attributes::{GepIndexAttr, IntegerOverflowFlagsAttr};
use pliron_llvm::op_interfaces::{
    BinArithOp, CastOpInterface, CastOpWithNNegInterface, IntBinArithOpWithOverflowFlag,
};
use pliron_llvm::ops::{
    AllocaOp, AndOp, BrOp, CallIntrinsicOp, CallOp, GepIndex, GetElementPtrOp, ICmpOp, IntToPtrOp,
    LShrOp, LoadOp, MulOp, OrOp, PtrToIntOp, ShlOp, StoreOp, TruncOp, UndefOp, UnreachableOp,
    ZExtOp,
};
use pliron_llvm::types::{ArrayType, FuncType};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::has_body;
use crate::state::{ConstVal, State, mask};
use crate::types::{TyK, classify, leaves, size_align};

/// The largest alloca sroa scalarizes (memcpyopt's `BIGTMP` rule reads it).
pub(crate) const MAX_SIZE: u64 = 512;
const MAX_SLICES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Load,
    Store,
    /// memcpy/memmove; `dst` says which side the alloca is on.
    Copy {
        dst: bool,
        n: u64,
    },
    Set {
        n: u64,
        /// `Some(b)` for a constant byte; `None` keeps the memset operand
        /// (`bval`) so the rewrite can splat it into covered int slices.
        byte: Option<u8>,
        bval: Value,
    },
    /// Operand `idx` of a call straight before `unreachable`: gets a fresh
    /// copy of the whole alloca, so the rest can still be split.
    Escape {
        idx: usize,
    },
    /// Operand `idx` of a call the callee may legally read/write within
    /// `n` bytes of this pointer (the arg's pointee extent, recorded in
    /// `CallInfo::arg_extent`). The slices covering `[off, off+n)` stay
    /// real stack memory and the operand is retargeted into them — sound
    /// for any callee, unlike the copy `Escape` makes.
    Pin {
        idx: usize,
        n: u64,
    },
    /// The pointer value itself escapes as an operand — `store *q <- p`,
    /// `ptrtoint p`, `icmp p, x`: its target byte must stay a real stack
    /// address (`off` inside the pin span), and operand `idx` is retargeted
    /// into `pin_a`. Accesses discovered downstream of a loaded-back
    /// pointer are only *maybe* ours, so they pin instead of rewriting.
    Flow {
        idx: usize,
    },
}

#[derive(Clone, Copy)]
struct Access {
    op: Ptr<Operation>,
    off: u64,
    kind: Kind,
    /// Reached through a pointer read back out of a temp slot: the op's
    /// operand isn't provably a pointer into this alloca, so it isn't
    /// rewritten — it just pins the bytes it may touch.
    flow: bool,
}

/// The function op an alloca sits in (debug output only).
fn alloca_fn(ctx: &Context, alloca: Ptr<Operation>) -> Ptr<Operation> {
    let b = alloca.deref(ctx).get_parent_block().unwrap();
    let r = b.deref(ctx).get_parent_region().unwrap();
    r.deref(ctx).get_parent_op()
}

struct Slice {
    off: u64,
    size: u64,
    ty: TypeHandle,
    /// True when a call operand reaches into this slice (a `Pin` access):
    /// the bytes must stay real memory, so the slice is alloca'd but not
    /// promoted.
    pinned: bool,
}

pub fn const_int(ctx: &Context, st: &State, v: Value) -> Option<i128> {
    let b = match st.consts.get(v)? {
        ConstVal::Bits(b) => *b,
        ConstVal::Zero => return Some(0),
        _ => return None,
    };
    let w = match classify(ctx, v.get_type(ctx)) {
        TyK::Int(w) => w,
        _ => 64,
    };
    Some(if w < 128 && (b >> (w - 1)) & 1 == 1 {
        (b | (!0u128 << w)) as i128
    } else {
        b as i128
    })
}

/// Constant byte offset of a GEP, if all indices are constant.
pub fn gep_offset(ctx: &Context, st: &State, op: Ptr<Operation>) -> Option<i64> {
    // Reads the index attribute in place (no `indices()` Vec) and a struct
    // step's one field offset (no `classify` field Vec, no
    // `struct_offsets` Vec): ~20 passes call this per GEP visit.
    let gep = Operation::get_op::<GetElementPtrOp>(op, ctx)?;
    let mut cur = gep.src_elem_type(ctx);
    let mut off: i64 = 0;
    let ixs = gep.get_attr_llvm_gep_indices(ctx)?;
    let opr = op.deref(ctx);
    for (k, idx) in ixs.0.iter().enumerate() {
        let c = match *idx {
            GepIndexAttr::Constant(c) => c as i128,
            GepIndexAttr::OperandIdx(i) => const_int(ctx, st, opr.get_operand(ctx, i))?,
        } as i64;
        if k == 0 {
            off = off.wrapping_add(c.wrapping_mul(size_align(ctx, cur).0 as i64));
            continue;
        }
        let (step, next) = crate::types::gep_step(ctx, cur, c)?;
        off = match step {
            crate::types::GepStep::Field(fo) => off + fo as i64,
            crate::types::GepStep::Elem(es) => off.wrapping_add(c.wrapping_mul(es as i64)),
        };
        cur = next;
    }
    Some(off)
}

// Knobs the per-access helpers below read, memoized: they run once per
// use of every alloca.
static K_ESCAPE: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| crate::pass_enabled("PLIRON_SROA_ESCAPE"));
static K_PIN: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| crate::pass_enabled("PLIRON_SROA_PIN"));
static K_SYNC: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| crate::pass_enabled("PLIRON_SROA_SYNC"));
static K_PINFULL: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| crate::env_is("PLIRON_SROA_PINFULL", "1"));
static K_SYNC_INVOKE: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| crate::env_is("PLIRON_SROA_SYNC_INVOKE", "1"));
static K_SUBINT: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| crate::pass_enabled("PLIRON_SROA_SUBINT"));
static K_SUBINT_NPOT: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| crate::env_is("PLIRON_SROA_SUBINT_NPOT", "1"));
static K_NO_PINCOPY_GAP: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| crate::env_is("PLIRON_SROA_NO_PINCOPY_GAP", "1"));

/// `p` is an argument (not the callee) of `op`, a plain call that diverges:
/// nothing after it can read the alloca, and an unwind leaves the frame.
fn diverging_arg(ctx: &Context, op: Ptr<Operation>, p: Value) -> bool {
    let Some(c) = Operation::get_op::<CallOp>(op, ctx) else {
        return false;
    };
    op.get_next(ctx)
        .is_some_and(|n| Operation::is_op::<UnreachableOp>(n, ctx))
        && !matches!(c.callee(ctx), CallOpCallable::Indirect(f) if f == p)
        && *K_ESCAPE
}

/// `p` is argument `idx` of `op`, a call whose callee can't observe that it
/// got a fresh copy of the alloca rather than the real slot — either rustc
/// deduced `captures(none)` on a by-value (Indirect) param (the callee gets
/// a private copy and can't retain the pointer), or our own inference shows
/// arg `idx` isn't retained and the callee writes nothing a path returning
/// to us could see. A panic-path writer is fine for a plain call — unwinding
/// skips our frame — but not an invoke, whose catch pad must see pre-panic
/// writes made through a shared pointer.
fn copyable_arg(ctx: &Context, st: &State, op: Ptr<Operation>, _p: Value, idx: usize) -> bool {
    let Some(c) = Operation::get_op::<CallOp>(op, ctx) else {
        return false;
    };
    let direct = c.get_attr_llvm_call_callee(ctx).is_some();
    // Operand 0 of an indirect call is the callee, not an argument.
    if !direct && idx == 0 {
        return false;
    }
    let ai = idx - usize::from(!direct);
    if st
        .calls
        .get(op)
        .and_then(|i| i.nocap.as_ref())
        .is_some_and(|n| n.get(ai) == Some(&true))
    {
        return true;
    }
    let Some(id) = c.get_attr_llvm_call_callee(ctx) else {
        return false;
    };
    let Some(sym) = st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())) else {
        return false;
    };
    let Some(&strict) = st.nowrite.get(sym) else {
        return false;
    };
    if !strict && st.invokes.contains(op) {
        return false;
    }
    st.nocapture
        .get(sym)
        .is_some_and(|s| s.contains(&(ai as u32)))
        && *K_ESCAPE
}

/// `p` is operand `idx` of `op`: if `op` is a call whose `idx`-th argument
/// has a known pointee extent (a ref arg or a sized Indirect param —
/// `CallInfo::arg_extent`), the callee may legally touch `(size, align)`
/// bytes from `p`. The slices covering them must stay memory; anything
/// else in the alloca can still promote.
/// Whether an integer that holds a pointer (a `ptrtoint` result, an integer
/// load of pointer bytes) can become a pointer again where this pass does not
/// see it. Compares and integer arithmetic and casts whose results stay so
/// are the only safe uses; a store, call, block argument or return hands the
/// number on unseen. polars' `numeric_transpose` stores `&mut values_buf as
/// usize` into a closure's capture, and the closure, run under
/// `RAYON.install`, writes through it: with only a direct `inttoptr` counted
/// as a round trip, sroa split `values_buf` and the closure read a `Vec`
/// header nobody had written (2026-12-22).
fn int_may_repoint(ctx: &Context, v: Value) -> bool {
    const BUDGET: usize = 64;
    let mut work = vec![v];
    let mut seen = FxHashSet::default();
    while let Some(v) = work.pop() {
        if !seen.insert(v) {
            continue;
        }
        if seen.len() > BUDGET {
            return true;
        }
        for u in v.uses_iter(ctx) {
            let op = u.user_op();
            if Operation::is_op::<ICmpOp>(op, ctx) {
                continue;
            }
            if Operation::is_op::<IntToPtrOp>(op, ctx) {
                return true;
            }
            let o = Operation::get_op_dyn(op, ctx);
            let arith = pliron::op::op_impls::<dyn BinArithOp>(&*o)
                || pliron::op::op_impls::<dyn CastOpInterface>(&*o);
            if !arith || op.deref(ctx).get_num_results() != 1 {
                return true;
            }
            let r = op.deref(ctx).get_result(ctx, 0);
            if !matches!(classify(ctx, r.get_type(ctx)), TyK::Int(_)) {
                return true;
            }
            work.push(r);
        }
    }
    false
}

fn pin_extent(ctx: &Context, st: &State, op: Ptr<Operation>, idx: usize) -> Option<(u64, u64)> {
    if !*K_PIN {
        return None;
    }
    let c = Operation::get_op::<CallOp>(op, ctx)?;
    let indirect = c.get_attr_llvm_call_callee(ctx).is_none();
    if indirect && idx == 0 {
        // Operand 0 of an indirect call is the callee, not an argument.
        return None;
    }
    let ai = idx - usize::from(indirect);
    let r = st
        .calls
        .get(op)
        .and_then(|i| i.arg_extent.as_ref())
        .and_then(|e| e.get(ai))
        .copied()
        .filter(|&e| e.0 > 0);
    if r.is_none()
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::sroa", tracing::Level::DEBUG)
        && let CallOpCallable::Direct(id) = c.callee(ctx)
    {
        let got = st
            .calls
            .get(op)
            .map(|i| format!("extent={:?}", i.arg_extent))
            .unwrap_or_else(|| "no CallInfo".into());
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::sroa", "pinmiss {id} #{idx}: {got}")
        };
    }
    r
}

/// `PLIRON_SROA_PINE` (opt-in): a consuming drop's operand pins only the
/// callee's arg extent instead of `Escape`-copying the whole alloca.
fn sroa_pine() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::env_is("PLIRON_SROA_PINE", "1"));
    TEST_PINE.with(|c| c.get()).unwrap_or(*ON)
}

thread_local! {
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_PINE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_PERSLICE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// `Some(on)` overrides the environment, `None` reads it (tests).
    static TEST_CALLREAD: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `PLIRON_SROA_CALLREAD` (opt-in): do not mark a pinned slice `syncable`
/// when no access in the function directly reads it — promoting a store-only
/// call-pinned slice moves initialization stores into per-call writebacks,
/// adds post-call reloads, and extends live ranges across loops.
fn sroa_callread() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::env_is("PLIRON_SROA_CALLREAD", "1"));
    TEST_CALLREAD.with(|c| c.get()).unwrap_or(*ON)
}

/// `PLIRON_SROA_PERSLICE=1` (opt-in): per-slice passthrough discrimination —
/// a slice whose SSA values would only ever round-trip memory->SSA->memory
/// stays memory-resident even when sibling slices promote. See `split`.
fn sroa_perslice() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::env_is("PLIRON_SROA_PERSLICE", "1"));
    TEST_PERSLICE.with(|c| c.get()).unwrap_or(*ON)
}

/// A direct call to `core::ptr`'s drop glue (`drop_glue`/`drop_in_place`,
/// v0 and Itanium mangled components — the `4core3ptr` anchor keeps a
/// same-named user function from matching). The call consumes the object:
/// its pinned operand needs the writeback (the glue reads the fields)
/// but no reload on either edge — the caller cannot read the object after
/// it, unwind included.
fn consuming_drop(ctx: &Context, op: Ptr<Operation>) -> bool {
    let Some(c) = Operation::get_op::<CallOp>(op, ctx) else {
        return false;
    };
    let Some(id) = c.get_attr_llvm_call_callee(ctx) else {
        return false;
    };
    let n = AsRef::<str>::as_ref(id.as_ref());
    n.contains("4core3ptr9drop_glue")
        || n.contains("4core3ptr14drop_in_place")
        || n.contains("4core3ptr13drop_in_place")
}

/// Operand `idx` of call `op` cannot be retained by the callee past the
/// call's end: rustc's `nocapture` bit on the arg (`nocap`) or our own
/// `nocapture` inference. `noalias` alone does NOT suffice: `f(&'a mut
/// self) -> Entry<'a>`-style reborrows legally hand a pointer into this
/// alloca back through the return value or an out-param, and a later call
/// writing through it would bypass the `pin_a` sync below.
/// A slice pinned only through such operands can promote after all: the
/// callee sees real memory in `pin_a`, and `split` writes the SSA value
/// back before the call and reloads it on the call's return edges.
fn nonretaining(ctx: &Context, st: &State, op: Ptr<Operation>, idx: usize) -> bool {
    if !*K_SYNC {
        return false;
    }
    let Some(c) = Operation::get_op::<CallOp>(op, ctx) else {
        return false;
    };
    let direct = c.get_attr_llvm_call_callee(ctx).is_some();
    // Operand 0 of an indirect call is the callee, not an argument.
    if !direct && idx == 0 {
        return false;
    }
    // `PLIRON_SROA_PINFULL` (default on, `=0` off): a
    // `drop_in_place`/drop-glue call consumes the object: keeping the
    // pointer past it is UB, so the operand is
    // non-retaining even where IPO capture can't prove it (nested drops
    // pass derived pointers to callees the solver conservatively marks
    // captured) — and even on an invoke's unwind edge, which has no
    // legal read of the object. Its pin is synced by writeback only:
    // `split` emits no reloads for it, so the `get_next`/invoke
    // structural gates below don't apply.
    if *K_PINFULL && consuming_drop(ctx, op) {
        return true;
    }
    // A call with no following op has no normal edge to reload on; an
    // invoke whose pad takes arguments can't take a reload trampoline —
    // treat both as retaining.
    if op.get_next(ctx).is_none() {
        return false;
    }
    if let Some(&(pad, _)) = st.invokes.get(op)
        && pad.deref(ctx).arguments(ctx).next().is_some()
    {
        return false;
    }
    // Invokes are retaining unless `PLIRON_SROA_SYNC_INVOKE=1`: syncing a
    // pinned slot across a `try_call` miscompiled cranelift-codegen's
    // `constructor_simplify` (the 24-byte `ContextIter::next` result read
    // back stale on the normal edge; sightglass-cli's
    // `instrumented_component_validates` crashed). The IR after the split
    // reads correct and the trampoline isn't involved; the defect is
    // downstream of sroa and not yet found — see
    // docs/history/2026-10-24-cranelift-sightglass.md.
    if st.invokes.contains(op) && !*K_SYNC_INVOKE {
        return false;
    }
    let ai = idx - usize::from(!direct);
    let info = st.calls.get(op);
    if info
        .and_then(|i| i.nocap.as_ref())
        .is_some_and(|n| n.get(ai) == Some(&true))
    {
        return true;
    }
    let Some(id) = c.get_attr_llvm_call_callee(ctx) else {
        return false;
    };
    st.ident_to_sym
        .get(AsRef::<str>::as_ref(id.as_ref()))
        .and_then(|sym| st.nocapture.get(sym))
        .is_some_and(|s| s.contains(&(ai as u32)))
}

/// Operand `idx` of `op` pins alloca bytes and belongs to a direct call
/// whose callee has no body in this CGU: `nonretaining` failed only for
/// want of a nocapture/nowrite fact, which the xfacts-adopt merge in
/// `iropt_tail` may still supply. The structural `nonretaining` gates
/// that adopted facts can't change (no next op, invoke) are rechecked
/// here so a defer only lands on a call a retry could actually sync.
/// Operand `idx` of call `op` is the callee's `sret` argument.
fn sret_arg(ctx: &Context, st: &State, op: Ptr<Operation>, idx: usize) -> bool {
    let Some(ci) = st.calls.get(op) else {
        return false;
    };
    let nopd = op.deref(ctx).get_num_operands();
    let first_arg = nopd - ci.exts.params.len().min(nopd);
    idx.checked_sub(first_arg)
        .is_some_and(|ai| ci.exts.params.get(ai) == Some(&crate::state::ArgExt::SRet))
}

fn bodiless_pin(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    let Some(c) = Operation::get_op::<CallOp>(op, ctx) else {
        return false;
    };
    let Some(id) = c.get_attr_llvm_call_callee(ctx) else {
        return false;
    };
    if op.get_next(ctx).is_none() || st.invokes.contains(op) {
        return false;
    }
    let Some(sym) = st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref())) else {
        return false;
    };
    st.funcs
        .get(sym)
        .is_some_and(|f| !crate::has_body(ctx, f.op))
}

/// `PLIRON_SROA_PINFULL` (default on, `=0` off): operand `idx` of `op`
/// is this alloca's base passed to a call that is neither diverging,
/// copyable nor extent-pinned — `drop_glue` is the shape, handed a
/// whole local aggregate on a bail path after the aggregate was moved
/// on the function's main path. When the callee provably can't retain the
/// pointer (or is bodiless, so a cross-CGU fact may still make it
/// syncable) the operand is a `Pin` over the whole alloca: `split`
/// syncs the slices into `pin_a` around the call and everything else
/// scalarizes, instead of `accesses` refusing the alloca outright.
fn pin_full(
    ctx: &Context,
    st: &State,
    op: Ptr<Operation>,
    idx: usize,
    base: i64,
    size: u64,
    flow: bool,
) -> Option<Access> {
    if flow || base != 0 || !*K_PINFULL {
        return None;
    }
    let c = Operation::get_op::<CallOp>(op, ctx)?;
    // Operand 0 of an indirect call is the callee, not an argument.
    if c.get_attr_llvm_call_callee(ctx).is_none() && idx == 0 {
        return None;
    }
    // A consuming drop is writeback-only (no reload, no pad trampoline),
    // so an invoke operand is fine.
    if st.invokes.contains(op) && !consuming_drop(ctx, op) {
        return None;
    }
    if !nonretaining(ctx, st, op, idx) && !bodiless_pin(ctx, st, op) {
        return None;
    }
    Some(Access {
        op,
        off: 0,
        kind: Kind::Pin { idx, n: size },
        flow: false,
    })
}

fn intrinsic<'a>(st: &'a State, op: Ptr<Operation>) -> Option<&'a str> {
    st.intrinsics.get(op).map(|s| s.as_str())
}

/// Clone `a`'s `llvm.lifetime` markers onto escape copy `c`. The copy's
/// bytes back a call operand: a callee retaining the pointer can only
/// legally dereference it inside the original local's storage window —
/// the parent's markers therefore bound the copy's escape the same way
/// they bound `a` — without them the copy's slot reads as live to
/// function end and poisons stack-slot coloring.
fn inherit_markers(ctx: &mut Context, st: &mut State, a: Value, c: Value) {
    let markers: Vec<Ptr<Operation>> = a
        .uses_iter(ctx)
        .map(|u| u.user_op())
        .filter(|&m| {
            matches!(
                intrinsic(st, m),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) && m.deref(ctx).operands(ctx).any(|v| v == a)
        })
        .collect();
    for m in markers {
        let name = intrinsic(st, m).unwrap().to_string();
        let ci = Operation::get_op::<CallIntrinsicOp>(m, ctx).unwrap();
        let iname = ci.get_attr_llvm_intrinsic_name(ctx).unwrap().clone();
        let fty = TypedHandle::<FuncType>::from_handle(
            ci.get_attr_llvm_intrinsic_type(ctx).unwrap().clone().into(),
            ctx,
        )
        .unwrap();
        let args: Vec<Value> = m
            .deref(ctx)
            .operands(ctx)
            .map(|v| if v == a { c } else { v })
            .collect();
        let new = CallIntrinsicOp::new(ctx, iname, fty, args).get_operation();
        new.insert_before(ctx, m);
        st.intrinsics.insert(new, name);
    }
}

/// `PLIRON_LTUNDEF` gating (called from lowering): may `llvm.lifetime`
/// marker `m` restart the promoted variables of object `a`? Only when no
/// read of `a` can observe the value the restart replaces — every read
/// strictly precedes `m`, or is dominated by a write `m` dominates.
/// rustc emits `write -> lifetime.start -> load` for moved temporaries:
/// the marker bounds the documented lifetime, not the physical bytes, so
/// an unchecked restart turns a defined read into the zero `ltundef`
/// emits at the marker.
pub fn lt_marker_bounded(
    ctx: &Context,
    st: &State,
    slot: &mut Option<crate::domcheck::Dom>,
    a: Value,
    m: Ptr<Operation>,
) -> bool {
    let Some(f) = m.deref(ctx).get_parent_block().and_then(|b| {
        b.deref(ctx)
            .get_parent_region()
            .map(|r| r.deref(ctx).get_parent_op())
    }) else {
        return false;
    };
    // `a`'s use-cone through GEPs as byte ranges relative to `a`: reads
    // and writes. Anything else — a call operand, `ptrtoint`, a block
    // arg — leaves the answer unproven; a promoted object's cone is
    // clean anyway, so refusing only costs the restart, never
    // correctness.
    let mut reads: Vec<(Ptr<Operation>, i64, u64)> = Vec::new();
    let mut writes: Vec<(Ptr<Operation>, i64, u64)> = Vec::new();
    let mut work = vec![(a, 0i64)];
    let mut seen = 0usize;
    while let Some((p, off)) = work.pop() {
        for u in p.uses_iter(ctx) {
            seen += 1;
            if seen > 512 {
                return false;
            }
            let op = u.user_op();
            let i = u.find_index(ctx);
            if Operation::is_op::<GetElementPtrOp>(op, ctx) && i == 0 {
                let Some(g) = gep_offset(ctx, st, op) else {
                    return false;
                };
                work.push((op.deref(ctx).get_result(ctx, 0), off.wrapping_add(g)));
                continue;
            }
            if let Some(name) = st.intrinsics.get(op).map(|s| s.as_str()) {
                match name {
                    "llvm.lifetime.start" | "llvm.lifetime.end" => continue,
                    "llvm.memcpy" | "llvm.memmove" | "llvm.memset" if i <= 1 => {
                        // memset's operand 1 is the byte, not a pointer.
                        if i == 1 && name == "llvm.memset" {
                            return false;
                        }
                        let Some(n) = const_int(
                            ctx,
                            st,
                            op.deref(ctx).get_operand(ctx, 2),
                        )
                        .and_then(|n| u64::try_from(n).ok()) else {
                            return false;
                        };
                        if i == 1 {
                            reads.push((op, off, n));
                        } else {
                            writes.push((op, off, n));
                        }
                    }
                    _ => return false,
                }
            } else if Operation::is_op::<LoadOp>(op, ctx) && i == 0 {
                let t = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
                reads.push((op, off, size_align(ctx, t).0));
            } else if Operation::is_op::<StoreOp>(op, ctx) && i == 1 {
                let t = op.deref(ctx).get_operand(ctx, 0).get_type(ctx);
                writes.push((op, off, size_align(ctx, t).0));
            } else {
                return false;
            }
        }
    }
    reads.iter().all(|&(r, ro, rl)| {
        crate::domcheck::op_dominates(ctx, st, slot, f, r, m)
            || writes.iter().any(|&(w, wo, wl)| {
                wo <= ro
                    && ro + rl as i64 <= wo + wl as i64
                    && crate::domcheck::op_dominates(ctx, st, slot, f, m, w)
                    && crate::domcheck::op_dominates(ctx, st, slot, f, w, r)
            })
    })
}

/// Deepest `store *q <- p` chain the flow walk will chase (a pointer stored
/// into a temp, loaded back, then stored into another temp, ...).
const MAX_FLOW_DEPTH: u32 = 6;
/// Total (value, offset, flow) states one `accesses` walk may visit.
/// A flow-dense graph — a temp slot stored through K offsets, each
/// store pushing every load of its copy-out closure under that base —
/// otherwise re-walks the same use-subgraphs per base (the stage2
/// `aho_corasick` build spent 20+ minutes here). Past the cap the
/// alloca simply stays unpromoted.
const MAX_ACC_WALK: usize = 1 << 14;

/// `accesses` results shared across one analysis pass's nested walks: a
/// `store *q <- p` use runs `accesses` on `q`, and K stores into `q` (or a
/// load-back store chain) would otherwise re-walk `q`'s whole use graph K
/// times — the failure mode that made stage2's `aho_corasick` spin for
/// hours. Keyed `(root, depth)` so results computed at different flow
/// depths don't mix. Valid only while the function's use-lists are
/// untouched — never carry it across a rewrite (sroa's `split` mutates, so
/// each `accesses` call gets a fresh memo; pure passes like `nocapture`
/// may share one for the whole body).
pub(crate) struct AccMemo {
    acc: FxHashMap<(Value, u32), Option<(Vec<Access>, Vec<Ptr<Operation>>)>>,
    /// `slot_loads` results per (resolved alloca, depth) — a hot temp
    /// slot otherwise re-walks its whole copy-out closure for every
    /// `store *q <- p` use.
    loads: FxHashMap<(Value, u32, Option<i64>), Option<Vec<Value>>>,
    /// `gep_offset` per op — a GEP re-visited under another root or
    /// depth re-decodes its index attr otherwise.
    geps: FxHashMap<Ptr<Operation>, Option<i64>>,
    /// Shared exploration budget across the memo's nested walks: the
    /// per-walk `visited` cap alone still lets K distinct (root,depth)
    /// subgraphs each burn `MAX_ACC_WALK`. `accesses` caps one
    /// top-level query's total work at `MAX_ACC_WALK`; long-lived memos
    /// (nocapture's whole-body pass) keep the default unbounded budget
    /// and rely on the per-walk cap as before.
    budget: usize,
}

impl Default for AccMemo {
    fn default() -> Self {
        Self {
            acc: Default::default(),
            loads: Default::default(),
            geps: Default::default(),
            budget: usize::MAX,
        }
    }
}

/// `gep_offset` through an `AccMemo` — a GEP's decoded offset is
/// use-independent, so it survives across the memo's whole lifetime.
fn gep_offset_m(ctx: &Context, st: &State, op: Ptr<Operation>, memo: &mut AccMemo) -> Option<i64> {
    if let Some(&r) = memo.geps.get(&op) {
        return r;
    }
    let r = gep_offset(ctx, st, op);
    memo.geps.insert(op, r);
    r
}

/// `dst` is the address operand of `store *dst <- p` that carried a pointer
/// derived from the alloca being collected. If `dst` resolves to a temp
/// slot whose bytes never leave this walk — every use is a load, a store
/// into it, or a memset/copy *into* it — return the results of its loads:
/// each may carry `p` again, so their uses are walked as accesses on the
/// original alloca. Anything else (a call handed the bytes, a memcpy *out*
/// of them, a nested pointer store) means the pointer can roam where this
/// pass can't see — the escape stands.
pub(crate) fn slot_loads(
    ctx: &Context,
    st: &State,
    dst: Value,
    depth: u32,
    memo: &mut AccMemo,
) -> Option<Vec<Value>> {
    slot_loads_at(ctx, st, dst, Some(0), depth, memo)
}

/// `slot_loads` with the pointer stored at `at` bytes past `dst` (None =
/// unknown): integer loads overlapping those bytes carry it too.
fn slot_loads_at(
    ctx: &Context,
    st: &State,
    dst: Value,
    at: Option<i64>,
    depth: u32,
    memo: &mut AccMemo,
) -> Option<Vec<Value>> {
    // `off`: where in the slot the pointer lands (None = unknown).
    let mut q = dst;
    let mut off = at;
    while !st.allocas.contains(q) {
        let op = q.defining_op()?;
        if !Operation::is_op::<GetElementPtrOp>(op, ctx) {
            return None;
        }
        off = off.zip(gep_offset_m(ctx, st, op, memo)).map(|(a, b)| a + b);
        q = op.deref(ctx).get_operand(ctx, 0);
    }
    if let Some(r) = memo.loads.get(&(q, depth, off)) {
        return r.clone();
    }
    let r = slot_loads_inner(ctx, st, q, depth, off, memo);
    memo.loads.insert((q, depth, off), r.clone());
    r
}

fn slot_loads_inner(
    ctx: &Context,
    st: &State,
    q: Value,
    depth: u32,
    off: Option<i64>,
    memo: &mut AccMemo,
) -> Option<Vec<Value>> {
    let &(qsize, _) = st.allocas.get(q)?;
    let (qacc, _) = accesses_m(ctx, st, q, qsize, depth + 1, memo)?;
    let mut loads = Vec::new();
    for qa in &qacc {
        match qa.kind {
            Kind::Load => {
                let r = qa.op.deref(ctx).get_result(ctx, 0);
                // An integer load overlapping the pointer's bytes carries it
                // too: stored elsewhere it is a byte copy of the pointer
                // (`extract_if` returning `&mut self.length` through i64
                // scratch slots, serde_json test_retain, 2026-10-21).
                let overlaps = || {
                    let n = size_align(ctx, r.get_type(ctx)).0 as i64;
                    off.is_none_or(|o| (qa.off as i64) < o + 8 && o < qa.off as i64 + n)
                };
                if matches!(classify(ctx, r.get_type(ctx)), TyK::Ptr) || overlaps() {
                    loads.push(r);
                } else if int_may_repoint(ctx, r) {
                    // A load of the pointer bytes as an integer fed to
                    // inttoptr would re-materialize the pointer unseen.
                    return None;
                }
            }
            Kind::Store | Kind::Set { .. } => {}
            Kind::Copy { dst: true, .. } => {}
            Kind::Copy { dst: false, .. } => {
                // The bytes were memcpy'd into another slot — the stored
                // pointer may come back at the destination's loads.
                let d = qa.op.deref(ctx).get_operand(ctx, 0);
                let at = off.map(|o| o - qa.off as i64);
                loads.extend(slot_loads_at(ctx, st, d, at, depth + 1, memo)?);
            }
            _ => return None,
        }
    }
    Some(loads)
}

/// Collect every access to `a` (through constant-offset GEPs), or None if it escapes.
fn accesses(
    ctx: &Context,
    st: &State,
    a: Value,
    size: u64,
    depth: u32,
) -> Option<(Vec<Access>, Vec<Ptr<Operation>>)> {
    // `split` mutates use-lists between `run`'s per-alloca calls — the
    // memo's scope is one top-level walk.
    accesses_m(
        ctx,
        st,
        a,
        size,
        depth,
        &mut AccMemo {
            budget: MAX_ACC_WALK,
            ..Default::default()
        },
    )
}

fn accesses_m(
    ctx: &Context,
    st: &State,
    a: Value,
    size: u64,
    depth: u32,
    memo: &mut AccMemo,
) -> Option<(Vec<Access>, Vec<Ptr<Operation>>)> {
    if let Some(r) = memo.acc.get(&(a, depth)) {
        return r.clone();
    }
    let r = accesses_inner(ctx, st, a, size, depth, memo);
    memo.acc.insert((a, depth), r.clone());
    r
}

type AccScratch = (FxHashSet<(Value, i64, bool)>, Vec<pliron::value::Use<Value>>);

thread_local! {
    /// `accesses_walk`'s `visited` set and use buffer, kept between walks
    /// (walks nest through `slot_loads`, so a stack of them): most walks
    /// are a few entries, and a fresh set paid its allocation and growth
    /// every time.
    static ACC_SCRATCH: core::cell::RefCell<Vec<AccScratch>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

fn accesses_inner(
    ctx: &Context,
    st: &State,
    a: Value,
    size: u64,
    depth: u32,
    memo: &mut AccMemo,
) -> Option<(Vec<Access>, Vec<Ptr<Operation>>)> {
    if depth > MAX_FLOW_DEPTH {
        return None;
    }
    let (mut visited, mut ubuf) =
        ACC_SCRATCH.with(|p| p.borrow_mut().pop()).unwrap_or_default();
    visited.clear();
    let r = accesses_walk(ctx, st, a, size, depth, memo, &mut visited, &mut ubuf);
    // A set grown by one huge walk is dropped rather than cleared again
    // for every small one.
    if visited.capacity() <= 1024 {
        ACC_SCRATCH.with(|p| p.borrow_mut().push((visited, ubuf)));
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn accesses_walk(
    ctx: &Context,
    st: &State,
    a: Value,
    size: u64,
    depth: u32,
    memo: &mut AccMemo,
    visited: &mut FxHashSet<(Value, i64, bool)>,
    ubuf: &mut Vec<pliron::value::Use<Value>>,
) -> Option<(Vec<Access>, Vec<Ptr<Operation>>)> {
    let mut out = Vec::new();
    let mut geps = Vec::new();
    let mut work = vec![(a, 0i64, false)];
    while let Some((p, base, flow)) = work.pop() {
        if !visited.insert((p, base, flow)) {
            continue;
        }
        memo.budget = memo.budget.saturating_sub(1);
        if memo.budget == 0 || visited.len() > MAX_ACC_WALK {
            return None;
        }
        p.uses_into(ctx, ubuf);
        for u in ubuf.iter().copied() {
            let op = u.user_op();
            let idx = u.find_index(ctx);
            if st.volatile.contains(op) {
                return None;
            }
            let in_range = |off: i64, n: u64| {
                off >= 0 && (off as u64).checked_add(n).is_some_and(|e| e <= size)
            };
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                if idx != 0 {
                    return None;
                }
                let o = base.checked_add(gep_offset_m(ctx, st, op, memo)?)?;
                if !flow {
                    geps.push(op);
                }
                work.push((op.deref(ctx).get_result(ctx, 0), o, flow));
            } else if Operation::is_op::<LoadOp>(op, ctx) {
                let ty = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
                if !in_range(base, size_align(ctx, ty).0) {
                    return None;
                }
                out.push(Access {
                    op,
                    off: base as u64,
                    kind: Kind::Load,
                    flow,
                });
            } else if Operation::is_op::<StoreOp>(op, ctx) {
                let ty = op.deref(ctx).get_operand(ctx, 0).get_type(ctx);
                if idx == 1 {
                    if !in_range(base, size_align(ctx, ty).0) {
                        return None;
                    }
                    out.push(Access {
                        op,
                        off: base as u64,
                        kind: Kind::Store,
                        flow,
                    });
                    continue;
                }
                if idx != 0 {
                    return None;
                }
                // `store *q <- p`: the pointer itself goes through memory.
                // Sound to chase only if `q`'s bytes stay inside this walk;
                // the loaded-back value keeps this pointer's offset.
                let loads = slot_loads(ctx, st, op.deref(ctx).get_operand(ctx, 1), depth, memo)?;
                if !flow {
                    out.push(Access {
                        op,
                        off: base as u64,
                        kind: Kind::Flow { idx },
                        flow: false,
                    });
                }
                for l in loads {
                    work.push((l, base, true));
                }
            } else if Operation::is_op::<PtrToIntOp>(op, ctx) || Operation::is_op::<ICmpOp>(op, ctx)
            {
                // The pointer is only observed as a number or compared —
                // sound as long as the int never becomes a pointer again.
                // The operand still needs a live address, so a direct use
                // retargets into `pin_a` like a flow store.
                if !flow {
                    out.push(Access {
                        op,
                        off: base as u64,
                        kind: Kind::Flow { idx },
                        flow: false,
                    });
                }
                if Operation::is_op::<PtrToIntOp>(op, ctx)
                    && int_may_repoint(ctx, op.deref(ctx).get_result(ctx, 0))
                {
                    return None;
                }
            } else if let Some(name) = intrinsic(st, op) {
                // Liveness markers touch no bytes — neither an access nor an escape.
                if matches!(name, "llvm.lifetime.start" | "llvm.lifetime.end") {
                    continue;
                }
                let opnds: Vec<Value> = op.deref(ctx).operands(ctx).collect();
                let kind = match name {
                    "llvm.memcpy" | "llvm.memmove" if idx < 2 => {
                        let n = const_int(ctx, st, opnds[2])?;
                        Kind::Copy {
                            dst: idx == 0,
                            n: u64::try_from(n).ok()?,
                        }
                    }
                    "llvm.memset" if idx == 0 => {
                        let n = const_int(ctx, st, opnds[2])?;
                        Kind::Set {
                            n: u64::try_from(n).ok()?,
                            byte: const_int(ctx, st, opnds[1]).map(|b| b as u8),
                            bval: opnds[1],
                        }
                    }
                    _ => return None,
                };
                let n = match kind {
                    Kind::Copy { n, .. } | Kind::Set { n, .. } => n,
                    _ => unreachable!(),
                };
                if !in_range(base, n) {
                    return None;
                }
                out.push(Access {
                    op,
                    off: base as u64,
                    kind,
                    flow,
                });
            } else if !flow
                && sroa_pine()
                && consuming_drop(ctx, op)
                && pin_extent(ctx, st, op, idx).is_some_and(|(n, _)| in_range(base, n))
            {
                // `PLIRON_SROA_PINE` (opt-in): a consuming drop's operand
                // pins only the callee's arg extent (`&mut T` -> |T|), not
                // the whole alloca. `Escape` below would copy every slice
                // into a fresh temp per call site — `drop_glue<RawVec>`
                // on one field of a 72-byte `ElementDescriptor` temp
                // stored all nine slices for a 24-byte pointee. The
                // pinned span joins `pin_a` with writeback-only sync
                // (a consuming drop needs no reload) and the rest of the
                // alloca still promotes.
                let (n, _) = pin_extent(ctx, st, op, idx).unwrap();
                out.push(Access {
                    op,
                    off: base as u64,
                    kind: Kind::Pin { idx, n },
                    flow,
                });
            } else if !flow
                && (diverging_arg(ctx, op, p) || copyable_arg(ctx, st, op, p, idx))
                && in_range(base, 0)
            {
                // Not for a `flow` operand (one reached through a loaded-back
                // pointer): the rewrite below skips flow accesses, so no
                // fresh copy would ever be made — the callee would get the
                // `pin_a` address, and an Escape pins no bytes, so `pin_a`
                // would hold only the slices other flow accesses happened
                // to touch. A by-value `Adt22` (176 B) moved through
                // `*(&mut _5)` got a 32-byte `pin_a`; the callee wrote the
                // rest into the caller's frame (fuzz seed 16787). A flow
                // operand pins its extent below instead, or blocks the split.
                out.push(Access {
                    op,
                    off: base as u64,
                    kind: Kind::Escape { idx },
                    flow,
                });
            } else if let Some((n, _)) = pin_extent(ctx, st, op, idx)
                && in_range(base, n)
            {
                out.push(Access {
                    op,
                    off: base as u64,
                    kind: Kind::Pin { idx, n },
                    flow,
                });
            } else if let Some(x) = pin_full(ctx, st, op, idx, base, size, flow) {
                out.push(x);
            } else {
                return None;
            }
        }
    }
    // A copy with both ends in this alloca would need overlap handling.
    // Two pinned or escaping args on one call are fine — each access
    // retargets its own operand.
    let mut seen = FxHashSet::default();
    if out
        .iter()
        .any(|a| matches!(a.kind, Kind::Copy { .. }) && !seen.insert(a.op))
    {
        return None;
    }
    Some((out, geps))
}

fn leaf_compatible(ctx: &Context, a: TypeHandle, b: TypeHandle) -> bool {
    if a == b {
        return true;
    }
    let (la, lb) = (leaves(ctx, a), leaves(ctx, b));
    if la.len() != lb.len() || size_align(ctx, a).0 != size_align(ctx, b).0 {
        return false;
    }
    la.iter()
        .zip(&lb)
        .all(|((oa, ta), (ob, tb))| oa == ob && ta.bits() == tb.bits())
}

fn access_ty(ctx: &Context, a: &Access) -> Option<TypeHandle> {
    match a.kind {
        Kind::Load => Some(a.op.deref(ctx).get_result(ctx, 0).get_type(ctx)),
        Kind::Store => Some(a.op.deref(ctx).get_operand(ctx, 0).get_type(ctx)),
        _ => None,
    }
}

/// Byte width of a plain integer type.
fn int_bytes(ctx: &Context, t: TypeHandle) -> Option<u64> {
    match classify(ctx, t) {
        TyK::Int(b) if b % 8 == 0 && b <= 128 => Some(b as u64 / 8),
        _ => None,
    }
}

/// Partition the alloca into slices; None if typed accesses overlap
/// inconsistently or a copy/set cuts through a typed slice. An integer access
/// inside a wider integer slice (an enum tag byte of a register-returned
/// `Result`, say) is allowed and rewritten as shift/mask of the slice.
/// Whether an overlapping `inner` integer access fits inside the `outer`
/// integer slice for `PLIRON_SROA_SUBINT`. With `subint_npot`, non-power-of-2
/// byte-multiple containers (`i24`, `i40`, `i48`, `i56`) may hold sub-word
/// accesses strictly inside their semantic `int_bytes` width (bytes
/// `[0..sb)`), rejecting any byte in the rounded-up storage padding.
fn subint_fits(
    ctx: &Context,
    outer_ty: TypeHandle,
    outer_off: u64,
    outer_size: u64,
    inner_ty: TypeHandle,
    inner_off: u64,
    inner_size: u64,
    subint_npot: bool,
) -> bool {
    outer_off <= inner_off
        && int_bytes(ctx, inner_ty) == Some(inner_size)
        && int_bytes(ctx, outer_ty).is_some_and(|sb| {
            (sb == outer_size || (subint_npot && sb < outer_size))
                && inner_off + inner_size <= outer_off + sb
        })
}

fn slices(
    ctx: &mut Context,
    acc: &[Access],
    st_size: Option<(&State, u64)>,
) -> Result<Vec<Slice>, &'static str> {
    let subint = *K_SUBINT;
    let subint_npot = subint && *K_SUBINT_NPOT;
    let wide = crate::pass_enabled("PLIRON_SROA_GAPWIDE");
    let mut order: Vec<(&Access, TypeHandle, u64)> = acc
        .iter()
        .filter_map(|a| access_ty(ctx, a).map(|t| (a, t, size_align(ctx, t).0)))
        .collect();
    if subint {
        order.sort_by_key(|x| std::cmp::Reverse(x.2));
    }
    let mut typed: Vec<Slice> = Vec::new();
    for (a, ty, _) in order {
        let size = size_align(ctx, ty).0;
        if size == 0 {
            return Err("zero-size access");
        }
        match typed
            .iter()
            .find(|s| s.off < a.off + size && a.off < s.off + s.size)
        {
            Some(s) if s.off == a.off && s.size == size && leaf_compatible(ctx, s.ty, ty) => {}
            Some(s)
                if subint
                    && subint_fits(ctx, s.ty, s.off, s.size, ty, a.off, size, subint_npot) => {}
            Some(_) => return Err("typed accesses overlap"),
            None => typed.push(Slice {
                off: a.off,
                size,
                ty,
                pinned: false,
            }),
        }
    }
    let mut cuts: Vec<u64> = Vec::new();
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut has_copy = false;
    for a in acc {
        match a.kind {
            Kind::Copy { n, .. } | Kind::Set { n, .. } => {
                if matches!(a.kind, Kind::Copy { .. }) {
                    has_copy = true;
                }
                if n == 0 {
                    continue;
                }
                let (s, e) = (a.off, a.off + n);
                if typed
                    .iter()
                    .any(|t| (t.off < s && s < t.off + t.size) || (t.off < e && e < t.off + t.size))
                {
                    return Err("copy/set cuts a typed slice");
                }
                cuts.extend([s, e]);
                ranges.push((s, e));
            }
            Kind::Pin { n, .. } if n > 0 => {
                // Pinned bytes need slice coverage but don't cut existing
                // slices: whatever the range overlaps stays memory anyway.
                cuts.extend([a.off, a.off + n]);
                ranges.push((a.off, a.off + n));
            }
            _ => {}
        }
    }
    cuts.extend(typed.iter().flat_map(|t| [t.off, t.off + t.size]));
    cuts.sort_unstable();
    cuts.dedup();
    let covered = |x: u64| typed.iter().any(|t| t.off <= x && x < t.off + t.size);
    let mut gaps = Vec::new();
    for w in cuts.windows(2) {
        let (s, e) = (w[0], w[1]);
        if covered(s) || !ranges.iter().any(|&(rs, re)| rs <= s && e <= re) {
            continue;
        }
        let mut o = s;
        while o < e {
            let mut k = 8;
            while (!wide && o % k != 0) || o + k > e {
                k /= 2;
            }
            gaps.push((o, k));
            o += k;
        }
    }
    for &(off, k) in &gaps {
        let ty = IntegerType::get(ctx, (k * 8) as u32, Signedness::Signless).into();
        typed.push(Slice {
            off,
            size: k,
            ty,
            pinned: false,
        });
    }
    let pins: Vec<(u64, u64)> = acc
        .iter()
        .filter_map(|a| {
            let n = match a.kind {
                Kind::Pin { n, .. } => n,
                Kind::Copy { n, .. } | Kind::Set { n, .. } if a.flow => n,
                Kind::Load | Kind::Store if a.flow => size_align(ctx, access_ty(ctx, a)?).0,
                _ => return None,
            };
            (n > 0).then_some((a.off, a.off + n))
        })
        .collect();
    for s in &mut typed {
        s.pinned = pins
            .iter()
            .any(|&(lo, hi)| lo < s.off + s.size && s.off < hi);
    }
    if has_copy
        && !gaps.is_empty()
        && *K_NO_PINCOPY_GAP
        && {
            let sret_nosync = crate::env_is("PLIRON_SROA_SRETNOSYNC", "1");
            let gap_pin = |lo: u64, hi: u64| gaps.iter().any(|&(off, k)| lo < off + k && off < hi);
            acc.iter().any(|a| {
                let n = match a.kind {
                    Kind::Pin { n, idx } if n > 0 => {
                        if sret_nosync
                            && let Some((st, alloca_size)) = st_size
                            && a.off == 0
                            && n >= alloca_size
                            && sret_arg(ctx, st, a.op, idx)
                        {
                            return false;
                        }
                        n
                    }
                    Kind::Copy { n, .. } | Kind::Set { n, .. } if a.flow => n,
                    Kind::Load | Kind::Store if a.flow => {
                        access_ty(ctx, a).map(|t| size_align(ctx, t).0).unwrap_or(0)
                    }
                    _ => return false,
                };
                n > 0 && gap_pin(a.off, a.off + n)
            })
        }
    {
        return Err("pinned copy gap");
    }
    typed.sort_by_key(|s| s.off);
    if typed.is_empty() {
        return Err("no typed slices");
    }
    // `PLIRON_SROA_MAXSLICES=N` (default 16): refuse to scalarize an alloca
    // with more typed slices than N — a by-value aggregate split into dozens
    // of scalars is then moved slice by slice (and spilled/moved slice by
    // slice at every block edge) instead of staying one memcpy. 16 preserves
    // 16-word crypto/hash states while cutting x86-64 syn -6.6% and
    // regex-syntax -3.5% with zero hot-kernel codegen change.
    static K_MAXSLICES: pliron_cfg::EnvMemo<usize> = pliron_cfg::EnvMemo::new(|| {
        crate::env_get("PLIRON_SROA_MAXSLICES")
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_SLICES)
    });
    let max_slices = *K_MAXSLICES;
    if typed.len() > max_slices {
        return Err("too many slices");
    }
    Ok(typed)
}

fn mk_const_raw(ctx: &mut Context, st: &mut State, ty: TypeHandle, cv: ConstVal) -> Value {
    let op = UndefOp::new(ctx, ty).get_operation();
    let v = op.deref(ctx).get_result(ctx, 0);
    st.consts.insert(v, cv);
    v
}

/// Make the undef shell carrying `cv`, or reuse an identical live shell
/// under `PLIRON_CONSTINTER=1`. Constants are immutable and have no
/// location-sensitive semantics; the shell exists only to give the
/// side-table constant an SSA `Value`, so sharing it is representation
/// reuse, not a rewrite of any use.
pub fn mk_const(ctx: &mut Context, st: &mut State, ty: TypeHandle, cv: ConstVal) -> Value {
    static CONSTINTER: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_CONSTINTER", "1"));
    if !*CONSTINTER {
        return mk_const_raw(ctx, st, ty, cv);
    }
    use core::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    ty.hash(&mut h);
    cv.hash(&mut h);
    let key = h.finish();
    if let Some(cands) = st.const_intern.get(&key) {
        for &v in cands {
            if v.is_live(ctx) && v.get_type(ctx) == ty && st.consts.get(v) == Some(&cv) {
                return v;
            }
        }
    }
    let v = mk_const_raw(ctx, st, ty, cv);
    st.const_intern.entry(key).or_default().push(v);
    v
}

pub fn ptr_plus(
    ctx: &mut Context,
    st: &mut State,
    p: Value,
    off: u64,
    before: Ptr<Operation>,
) -> Value {
    if off == 0 {
        return p;
    }
    let i64t = IntegerType::get(ctx, 64, Signedness::Signless).into();
    let i8t = IntegerType::get(ctx, 8, Signedness::Signless).into();
    let c = mk_const(ctx, st, i64t, ConstVal::Bits(off as u128));
    let g = GetElementPtrOp::new(ctx, p, vec![GepIndex::Value(c)], i8t).get_operation();
    g.insert_before(ctx, before);
    g.deref(ctx).get_result(ctx, 0)
}

/// `pin_a` → SSA reload for one call's return edge: every op is anchored
/// before `at` (the op after the call on the normal edge, or the
/// trampoline's `br` on an unwind edge).
#[allow(clippy::too_many_arguments)]
fn reload_sync(
    ctx: &mut Context,
    st: &mut State,
    pa: Value,
    pin_lo: u64,
    sl: &[Slice],
    new: &[Value],
    ss: &[usize],
    at: Ptr<Operation>,
) {
    for &i in ss {
        let p = ptr_plus(ctx, st, pa, sl[i].off - pin_lo, at);
        let l = LoadOp::new(ctx, p, sl[i].ty).get_operation();
        l.insert_before(ctx, at);
        let lv = l.deref(ctx).get_result(ctx, 0);
        StoreOp::new(ctx, lv, new[i])
            .get_operation()
            .insert_before(ctx, at);
    }
}

fn erase_dead(ctx: &mut Context, mut ops: Vec<Ptr<Operation>>) {
    loop {
        let before = ops.len();
        ops.retain(|&op| {
            if op.deref(ctx).results(ctx).any(|r| r.is_used(ctx)) {
                return true;
            }
            Operation::erase(op, ctx);
            false
        });
        if ops.len() == before {
            break;
        }
    }
}

/// Is `a` already a promotable single slice (only whole-size direct loads/stores)?
fn trivially_promotable(
    ctx: &Context,
    acc: &[Access],
    geps: &[Ptr<Operation>],
    size: u64,
) -> Option<TypeHandle> {
    if !geps.is_empty() {
        return None;
    }
    let mut ty: Option<TypeHandle> = None;
    for x in acc {
        let t = access_ty(ctx, x)?;
        if x.off != 0 || size_align(ctx, t).0 != size {
            return None;
        }
        match ty {
            Some(t0) if !leaf_compatible(ctx, t0, t) => return None,
            None => ty = Some(t),
            _ => {}
        }
    }
    ty
}

/// Split one alloca into slices; `made` collects the ops it creates —
/// all `insert_before(alloca)`, so pushing them in creation order keeps
/// a caller-maintained alloca list in exact body-scan order.
// r[impl iropt.sroa]
/// `split` declining `a`: record the gate for the PLIRON_STATS `why`/
/// `whyfn` lines (no cost when tracing is off).
fn refuse(st: &mut State, a: Value, r: &'static str) -> bool {
    if pliron_cfg::tracing_on() {
        st.sroa_why.insert(a, r);
    }
    false
}

/// `split`'s dominator tree and loop depths for one function: built at
/// the first split that needs them, then kept for the rest of the
/// function's splits, trampoline splices or not (the depths only weigh a
/// heuristic). `seed` is a tree the caller built that no splice has
/// touched since: taken instead of building, when the split asking has
/// not spliced either. `fresh`: no splice since `ld`'s tree was made, so
/// the caller may take it back (`run_fn` clears it after a split that
/// sets `cfg_dirty`).
#[derive(Default)]
pub(crate) struct SplitDom {
    #[allow(clippy::type_complexity)]
    ld: Option<(crate::domcheck::Dom, FxHashMap<Ptr<BasicBlock>, u32>)>,
    seed: Option<crate::domcheck::Dom>,
    fresh: bool,
}

impl SplitDom {
    fn ensure(&mut self, ctx: &Context, st: &State, fop: Ptr<Operation>, dirty_now: bool) {
        if self.ld.is_some() {
            return;
        }
        let d = match self.seed.take() {
            Some(d) if !dirty_now => Some(d),
            _ => crate::domcheck::Dom::new(ctx, st, fop),
        };
        self.ld = d.map(|d| {
            let ld = d.loop_depths(ctx, st);
            (d, ld)
        });
        self.fresh = true;
    }

    #[allow(clippy::type_complexity)]
    fn as_ref(&self) -> Option<&(crate::domcheck::Dom, FxHashMap<Ptr<BasicBlock>, u32>)> {
        self.ld.as_ref()
    }
}

/// The `PLIRON_SROA_*` knobs `split` reads, once per process: `split` runs
/// per alloca, and these were a dozen string-keyed lookups each.
struct SplitKnobs {
    sret_nosync: bool,
    pinwhole_off: bool,
    /// `PLIRON_SROA_FRAGWORD` when it is a power of two.
    fragword: Option<u64>,
    movewhole_off: bool,
    mw_min: u64,
    mwlw: u32,
    mwcw: u32,
    fragcopy: usize,
    fragcopy_out: u64,
    pinfull: bool,
    tailsplit: bool,
    debug: Option<&'static str>,
    perslice_ipo_off: bool,
    ltundef: bool,
}

static SPLIT_KNOBS: pliron_cfg::EnvMemo<SplitKnobs> = pliron_cfg::EnvMemo::new(|| SplitKnobs {
    sret_nosync: crate::env_is("PLIRON_SROA_SRETNOSYNC", "1"),
    pinwhole_off: crate::env_is("PLIRON_SROA_PINWHOLE", "0"),
    fragword: crate::env_get("PLIRON_SROA_FRAGWORD")
        .and_then(|v| v.parse().ok())
        .filter(|w: &u64| w.is_power_of_two()),
    movewhole_off: crate::env_is("PLIRON_SROA_MOVEWHOLE", "0"),
    mw_min: crate::env_get("PLIRON_SROA_MOVEWHOLE_MIN")
        .and_then(|v| v.parse().ok())
        .unwrap_or(6),
    mwlw: crate::env_get("PLIRON_SROA_MWLW")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024)
        .max(1),
    mwcw: crate::env_get("PLIRON_SROA_MWCW")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1),
    fragcopy: crate::env_get("PLIRON_SROA_FRAGCOPY").and_then(|v| v.parse().ok()).unwrap_or(8),
    fragcopy_out: crate::env_get("PLIRON_SROA_FRAGCOPY_OUT").and_then(|v| v.parse().ok()).unwrap_or(0),
    pinfull: crate::env_is("PLIRON_SROA_PINFULL", "1"),
    tailsplit: crate::env_is("PLIRON_SROA_TAILSPLIT", "1"),
    debug: crate::env_get("PLIRON_SROA_DEBUG"),
    perslice_ipo_off: crate::env_is("PLIRON_SROA_PERSLICE_IPO", "0"),
    ltundef: crate::env_is("PLIRON_LTUNDEF", "1"),
});

fn split(
    ctx: &mut Context,
    st: &mut State,
    alloca: Ptr<Operation>,
    made: &mut Vec<Ptr<Operation>>,
    cfg_dirty: &mut bool,
    loopdepths: &mut SplitDom,
) -> bool {
    let a = alloca.deref(ctx).get_result(ctx, 0);
    let Some(&(size, align)) = st.allocas.get(a) else {
        return refuse(st, a, "not in st.allocas");
    };
    // `homes`: a local memcpyopt passes to a call by value in place of an
    // argument copy (`PLIRON_BYVALHOME`). Split, every other access would
    // scalarize and the call would get a fresh copy of the scalars again
    // (`Kind::Escape`/`Pin` below) — nine loop-carried SSA values for
    // regex-syntax's `concat = self.push_group(concat)?`.
    if st.escape_copies.contains(a) || st.homes.contains(a) {
        return refuse(
            st,
            a,
            if st.homes.contains(a) {
                "byval home"
            } else {
                "escape copy"
            },
        );
    }
    // Deferred on a bodiless-callee pin: only `retry_deferred` (post
    // xfacts-adopt) clears the mark — head rounds skip the re-analysis.
    if st.sroa_defer.contains(a) && !st.sroa_facts {
        return refuse(st, a, "deferred pin (tailsplit pending)");
    }
    if st.promoted.contains(a) {
        validate(ctx, st, a);
        if st.promoted.contains(a) {
            return refuse(st, a, "promoted");
        }
    }
    if size == 0 || size > MAX_SIZE {
        return refuse(st, a, "size 0/>512");
    }
    let Some((acc, geps)) = accesses(ctx, st, a, size, 0) else {
        return refuse(st, a, "accesses: out of range / self-copy");
    };
    if acc.is_empty() {
        return refuse(st, a, "no accesses");
    }
    let escapes = acc.iter().any(|x| matches!(x.kind, Kind::Escape { .. }));
    if !escapes && let Some(t) = trivially_promotable(ctx, &acc, &geps, size) {
        st.promoted.insert(a, t);
        return true;
    }
    let sl = match slices(ctx, &acc, Some((st, size))) {
        Ok(sl) => sl,
        Err(e) => return refuse(st, a, e),
    };

    // A runtime-byte memset scalarizes to an integer splat, which the
    // rewrite arm only knows how to build for int slices of <=16 bytes —
    // if a covered slice is anything else, refuse the whole scalarization
    // (the alloca keeps its real memset).
    for x in &acc {
        if let Kind::Set { n, byte: None, .. } = x.kind {
            for s in sl
                .iter()
                .filter(|s| x.off <= s.off && s.off + s.size <= x.off + n)
            {
                if !matches!(classify(ctx, s.ty), TyK::Int(_)) || s.size > 16 {
                    return refuse(st, a, "memset: runtime byte over non-int/>16B slice");
                }
            }
        }
    }

    // A pinned slice can still promote when every access covering it is a
    // `Pin` on a nonretaining call operand: the callee sees real memory in
    // `pin_a`, and the SSA view is synced with a writeback before the call
    // plus a reload on each return edge. Opaque uses — loads/stores through
    // a pointer read back out of memory (`flow`), a `store *q <- p` parking
    // a pointer where any later call could pick it up, or a retaining pin —
    // keep their slices memory-only.
    let mut pin_rngs: FxHashMap<Ptr<Operation>, Vec<(u64, u64)>> = FxHashMap::default();
    // `PLIRON_SROA_SRETNOSYNC=1`: calls whose every pin on this alloca is
    // their `sret` argument covering the whole alloca (the call fills the
    // alloca as its return place). See the sync loop below.
    let kn = &*SPLIT_KNOBS;
    let sret_nosync = kn.sret_nosync;
    let mut sret_only: FxHashMap<Ptr<Operation>, bool> = FxHashMap::default();
    let mut covered = vec![false; sl.len()];
    let mut bad = vec![false; sl.len()];
    // A `Pin` a retry could still sync: its operand is a bodiless-callee
    // arg, so `nonretaining` failed only for want of a cross-CGU fact.
    let mut deferrable_pin = false;
    for x in &acc {
        let n = match x.kind {
            Kind::Pin { n, .. } | Kind::Copy { n, .. } | Kind::Set { n, .. } => n,
            Kind::Load | Kind::Store if x.flow => {
                access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(0)
            }
            _ => continue,
        };
        if n == 0 {
            continue;
        }
        let ok = match x.kind {
            Kind::Pin { idx, .. } => {
                let nr = nonretaining(ctx, st, x.op, idx);
                deferrable_pin |= !nr && bodiless_pin(ctx, st, x.op);
                nr
            }
            // A flow access is an opaque touch — no call boundary to sync at.
            _ => !x.flow,
        };
        for (i, s) in sl.iter().enumerate() {
            if x.off < s.off + s.size && s.off < x.off + n {
                if ok {
                    covered[i] = true;
                } else {
                    bad[i] = true;
                }
            }
        }
        if let Kind::Pin { idx, .. } = x.kind
            && ok
        {
            pin_rngs.entry(x.op).or_default().push((x.off, x.off + n));
            if sret_nosync {
                let whole = x.off == 0 && n >= size && sret_arg(ctx, st, x.op, idx);
                *sret_only.entry(x.op).or_insert(true) &= whole;
            }
        }
    }
    // `store *q <- p` (a non-flow Flow access) parks a pointer into this
    // alloca in memory a callee could pick back up — nothing is syncable.
    if acc
        .iter()
        .any(|x| matches!(x.kind, Kind::Flow { .. }) && Operation::is_op::<StoreOp>(x.op, ctx))
    {
        bad.iter_mut().for_each(|b| *b = true);
    }
    let mut syncable: Vec<bool> = (0..sl.len())
        .map(|i| sl[i].pinned && covered[i] && !bad[i])
        .collect();
    // `PLIRON_SROA_CALLREAD`: a pinned slice with zero direct reads in the
    // function (only stores/copies-in/memsets plus nonretaining calls) gains
    // nothing from `syncable` promotion: promoting deletes once-per-entry
    // initialization stores and replaces them with writebacks before every
    // call, post-call reloads, and long-lived SSA values carried across
    // loops (e.g. a Rust `FnMut` closure environment of `&mut` captures in
    // `pulldown_cmark::FirstPass::parse_line`).
    if sroa_callread() && syncable.iter().any(|&x| x) {
        let mut has_read = vec![false; sl.len()];
        for x in &acc {
            let (xoff, xn) = match x.kind {
                Kind::Load => (
                    x.off,
                    access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(size),
                ),
                Kind::Copy { dst: false, n } => (x.off, n),
                Kind::Escape { .. } => (0, size),
                // A sub-slice store rewrites as a read-modify-write.
                Kind::Store => {
                    let n = access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(size);
                    for (i, s) in sl.iter().enumerate() {
                        if x.off < s.off + s.size
                            && s.off < x.off + n
                            && (x.off != s.off || n != s.size)
                        {
                            has_read[i] = true;
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            for (i, s) in sl.iter().enumerate() {
                if xoff < s.off + s.size && s.off < xoff + xn {
                    has_read[i] = true;
                }
            }
        }
        for i in 0..sl.len() {
            if !has_read[i] {
                syncable[i] = false;
            }
        }
    }
    // `PLIRON_SROA_PINWHOLE` (default on since 2026-11-13; `=0` off): an aggregate a call fills in and
    // the function then moves whole stays whole. Every slice is pinned
    // under a syncable call operand (an `sret` temporary), some `memcpy`
    // covers the whole alloca, and direct loads/stores touch at most a
    // third of the slices (a tag test). Split, each call pays a writeback
    // of every slice before it and a reload of every slice after it, the
    // whole-copy becomes one load and one store per slice, and the
    // slices ride registers across whatever sits between: pulldown-cmark's
    // `let event = item_to_event(..); if let Event::Start(..) = event
    // {..}; Some(event)` carried nine values (most in callee-saved
    // registers, across `Vec::push`'s grow path) for a 48-byte enum that
    // LLVM copies with three vector moves — 94 instructions against 57,
    // 13% of that program's instruction gap (parse.rs:3051-3052).
    //
    // The same when no slice can leave memory at all (every slice pinned
    // and none syncable: the callee is not known to be nonretaining —
    // the real `item_to_event` lives in another CGU): the split then
    // promotes nothing and only chops the whole-copy into one load/store
    // pair per slice, byte-offset slices included (a 64-byte `Event`
    // copied as eleven pieces at offsets 0, 1, 9, 17, ..).
    let all_pinned = sl.iter().all(|x| x.pinned);
    let none_sync = !syncable.iter().any(|&x| x);
    if !kn.pinwhole_off
        && sl.len() >= 3
        && all_pinned
        && (none_sync || syncable.iter().all(|&x| x))
    {
        let whole_copy = acc
            .iter()
            .any(|x| matches!(x.kind, Kind::Copy { n, .. } if x.off == 0 && n == size));
        let mut touched = vec![false; sl.len()];
        for x in &acc {
            if !matches!(x.kind, Kind::Load | Kind::Store) || x.flow {
                continue;
            }
            let n = access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(size);
            for (i, sx) in sl.iter().enumerate() {
                if x.off < sx.off + sx.size && sx.off < x.off + n {
                    touched[i] = true;
                }
            }
        }
        let nt = touched.iter().filter(|&&t| t).count();
        if whole_copy && (none_sync || nt * 3 <= sl.len()) {
            return refuse(
                st,
                a,
                if none_sync {
                    "pinwhole (unsyncable pins)"
                } else {
                    "pinwhole (sret temp moved whole)"
                },
            );
        }
    }
    // `PLIRON_SROA_MOVEWHOLE=0` off: a large aggregate moved whole and
    // only lightly field-accessed stays whole even when its slices are
    // aligned words. `PINWHOLE` covers the pinned/sret shape and
    // `FRAGCOPY` the byte-fragmented one; neither covers regex-syntax's
    // 224-byte `GroupState` (`{i64, [27 x i64]}`), whose first word is
    // tested a few times while the whole object is memcpy'd in and out.
    // Split, those words become SSA values at every block edge — dozens
    // of block parameters, zero moves and scalar copies — where the
    // memory copy is a few vector moves. wasm32 measured no size win and
    // a small regression: without architectural register allocation the
    // scalar slices already become locals, so restricting this to targets
    // with regalloc is a measurement gate, not an ISA-specific transform.
    // The direct-access cap keeps aggregates the function actually
    // computes on (arrays, hot fields) scalarized; the touched-slice cap
    // keeps the pass-through shape (most of the object merely copied)
    // memory-resident.
    let word: u64 = kn.fragword.unwrap_or(st.target.word_bytes());
    if st.target.has_regalloc() && !kn.movewhole_off {
        let whole_copy = acc
            .iter()
            .any(|x| matches!(x.kind, Kind::Copy { n, .. } if x.off == 0 && n == size));
        let mut touched = vec![false; sl.len()];
        let mut direct = 0usize;
        for x in &acc {
            if !matches!(x.kind, Kind::Load | Kind::Store) || x.flow {
                continue;
            }
            direct += 1;
            let n = access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(size);
            for (i, sx) in sl.iter().enumerate() {
                if x.off < sx.off + sx.size && sx.off < x.off + n {
                    touched[i] = true;
                }
            }
        }
        let nt = touched.iter().filter(|&&t| t).count();
        let pieces: Vec<(u64, u64)> = sl.iter().map(|x| (x.off, x.size)).collect();
        let mw_min: u64 = kn.mw_min;
        if whole_copy && size >= mw_min.saturating_mul(word) && move_whole_stays_whole(size, &pieces, direct, nt, word) {
            // `PLIRON_SROA_MWLW=<base>` (default 1024, `=1` the
            // unweighted rule): an access at loop-nesting depth `d`
            // counts `base^d` against the direct-access cap — a field
            // read inside the parse loop pays the memory round trip
            // every iteration, where the same read on a construction or
            // error path runs once. regex-syntax's parser stress (12k
            // parses) executed +0.6-0.7% more instructions with the
            // unweighted rule for -31.6k syn bytes; the populations
            // separate cleanly by loop depth (target/movewhole2-report):
            // 91% of syn's firing allocas have no in-loop access at all,
            // while regex-syntax's hot ones cluster in the parse loop —
            // and even a single depth-1 access there is per-character
            // hot, so the default base makes any in-loop direct access
            // disqualify (the cap is at most 2*64 pieces). Measured:
            // syn keeps -30.1k of the bytes; the parser-stress cost
            // drops to +0.2% — the residual is interprocedural heat
            // (loop-free callees invoked per character show only
            // depth-0 accesses), which an intra-procedural rule can't
            // see. Depths are natural-loop nesting from
            // `domcheck::Dom::loop_depths`, memoized once per function
            // in `loopdepths`; a block the analysis can't place counts
            // as depth 0. Profitability only: both outcomes are correct.
            let base: u32 = kn.mwlw;
            // `PLIRON_SROA_MWCW` (default 0 = off): copy-side amplification
            // of the cap, the other half of the per-entry ratio. The strict
            // loop-depth rule above weights only the accesses, which is
            // conservative in one direction: it disqualifies whenever an
            // access is in a loop even when the whole-copies feeding the
            // aggregate sit in the SAME loops — but scalarizing then pays
            // the per-piece copy expansion every iteration too, so the
            // per-entry copies x pieces vs accesses ratio is unchanged
            // and staying whole is correct. syn's ENTIRE strict-rule split
            // population (17/17 shapes) is such same-depth cases. `=1`
            // scales the cap by base^max-copy-depth (relative-depth
            // semantics: split only when the accesses sit deeper than the
            // copies); `=2` sums the per-copy weights (the copies x pieces
            // doctrine literally, including copy multiplicity — which
            // overcounts when several copies are return-path fan-out
            // rather than dynamic multiplicity). Frequency cancels in the
            // ratio, so IPO heat adds nothing here: it shifts both sides
            // by the same per-function constant.
            let cwmode: u32 = kn.mwcw;
            let mut wdirect = direct;
            let mut cw = 1usize;
            let mut hist: Vec<u32> = Vec::new();
            let mut cdepths: Vec<u32> = Vec::new();
            let mut fheat = 0;
            if base > 1 || cwmode > 0 || pliron_cfg::tracing_on() {
                let fop = alloca_fn(ctx, alloca);
                loopdepths.ensure(ctx, st, fop, *cfg_dirty);
                // `PLIRON_IPOHEAT=1` (opt-in): entry heat propagated over
                // the CGU-local direct call graph adds to the access's own
                // loop depth. A loop-free parser helper invoked once per
                // character then carries loop-crossing frequency evidence.
                // Because IPO heat is an upper bound over a partial call
                // graph, the consumer discounts the first crossing and uses
                // only stronger evidence. Missing heat is cold/unknown;
                // `PLIRON_SROA_MWLW=1` remains
                // the exact unweighted control because this block is skipped.
                fheat = st.fnheat.get(&fop).copied().unwrap_or(0);
                let ld = &loopdepths.as_ref().unwrap().1;
                let depth_of = |x: &Access| {
                    x.op
                        .deref(ctx)
                        .get_parent_block()
                        .and_then(|b| ld.get(&b).copied())
                        .unwrap_or(0)
                };
                for x in &acc {
                    if !matches!(x.kind, Kind::Load | Kind::Store) || x.flow {
                        continue;
                    }
                    hist.push(crate::ipoheat::effective_depth(depth_of(x), fheat));
                }
                wdirect = mw_wdirect(base as usize, &hist);
                for x in &acc {
                    if matches!(x.kind, Kind::Copy { .. }) {
                        cdepths.push(crate::ipoheat::effective_depth(depth_of(x), fheat));
                    }
                }
                cw = mw_copyweight(base as usize, &cdepths, cwmode);
            }
            // The cap is saturating throughout: a hot copy multiplies it
            // by base^8-scale factors, and the product must not wrap into
            // a small cap that splits everything (the mirror image of the
            // seed-3441 sum overflow).
            let cap = (2 * pieces.len()).saturating_mul(cw);
            if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::sroa", tracing::Level::INFO) {
                let fop = alloca_fn(ctx, alloca);
                let name = st.funcs.iter().find(|(_, f)| f.op == fop).map(|(n, _)| n.as_str()).unwrap_or("?");
                let keep = wdirect <= cap;
                tracing::info!(target: "pliron::sroa",
                    "movewhole {name} {size} B, {} pieces, {direct} direct ({wdirect} weighted), {nt} touched, heat {fheat}, accdepths {hist:?}, copydepths {cdepths:?}, cw {cw}, cap {cap} -> {}",
                    pieces.len(), if keep { "whole" } else { "split" });
            }
            if wdirect <= cap {
                return refuse(st, a, "movewhole");
            }
        }
    }
    // `PLIRON_SROA_FRAGCOPY=<k>` (default 8, `=0` off): an aggregate that
    // is copied whole, that direct accesses cut into more pieces than it
    // has words (at least two of them off word boundaries), and that sees
    // at most `k` direct loads and stores per piece stays whole. Split,
    // every whole-copy is one load and one store per piece and the
    // pieces ride registers in between: pulldown-cmark's `CowStr` (24
    // bytes; the inline variant is written as a tag byte and 4-, 2- and
    // 1-byte chunks) became six pieces at offsets 0, 1, 5, 7, 8 and 16 in
    // `FirstPass::parse_block`. Arrays the function computes on have many
    // accesses per piece and still split: with no bound, blake3's block
    // words stayed in memory (49.1M -> 73.4M executed instructions).
    let per: usize = kn.fragcopy;
    if per > 0 {
        let whole_copy = acc
            .iter()
            .any(|x| matches!(x.kind, Kind::Copy { n, .. } if x.off == 0 && n == size));
        let direct = acc.iter().filter(|x| matches!(x.kind, Kind::Load | Kind::Store)).count();
        let pieces: Vec<(u64, u64)> = sl.iter().map(|x| (x.off, x.size)).collect();
        // The word the rule counts in: the target's (`Target::word_bytes`),
        // so 4 on wasm32, where an i32 or f32 is a whole register value
        // and a `[u32; 16]` or a small f32 matrix read as sixteen sub-word
        // pieces under an 8-byte word. `PLIRON_SROA_FRAGWORD=<bytes>`
        // overrides it (`=8` restores the old wasm rule). 2026-11-16,
        // wasm: rapier2d's FEM assembly keeps its f32 blocks in locals
        // (dsa game_asteroids 1.44x -> 1.23x LLVM), strwork +5.6% ->
        // +3.9%, the other kernels and dsa rows unchanged, module -1.7%.
        // Native is 8 either way.
        let word: u64 = kn.fragword.unwrap_or(st.target.word_bytes());
        // `PLIRON_SROA_FRAGCOPY_OUT=1`: an aggregate that only direct
        // stores write and that one copy moves out is built in place:
        // split, its pieces are SSA values at the copy, which becomes the
        // stores themselves into the destination, and no slot is left.
        // Whole, the stores go to a stack slot the copy then reads back.
        // regex-syntax's `Box::new(PropertiesI { .. })` (80 bytes, copied
        // into the new box) and `Parser::new` kept such slots (STK). The
        // value is the smallest aggregate (bytes) the rule takes: small
        // structs of byte fields (regex's `EmptyFlags`) are cheaper as one
        // wide copy than as a store per field (`=1`: regex +0.36%). Every
        // piece but less than a word of padding must be written by a
        // direct store: a piece nothing writes
        // (an enum variant's padding and unused fields) still costs the
        // split copy a store, where the whole copy moved it for free
        // (regex's `CompileClass::c_utf8_seq`, 32 bytes, 7 pieces, 4
        // accesses: +96k executed instructions).
        let out_min: u64 = kn.fragcopy_out;
        let pinfull = kn.pinfull;
        // `Some(written)` per piece when only direct accesses and one
        // copy out touch the aggregate. `PLIRON_SROA_PINFULL` also
        // admits a pin whose call operand is syncable (a `drop_glue`
        // bail-path call is the shape) and more than one copy out —
        // each is independently rewritten into stores on its own
        // destination.
        let built_in_place = || -> Option<Vec<bool>> {
            let mut outs = 0;
            let mut written = vec![false; sl.len()];
            for x in &acc {
                match x.kind {
                    Kind::Load => {}
                    Kind::Store => {
                        if x.flow {
                            return None;
                        }
                        let n = access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(size);
                        for (i, sx) in sl.iter().enumerate() {
                            if x.off < sx.off + sx.size && sx.off < x.off + n {
                                written[i] = true;
                            }
                        }
                    }
                    Kind::Copy { dst: false, .. } => outs += 1,
                    // A copy in writes its covered pieces — the pass-
                    // through shape (copy in, fields read, copy out).
                    Kind::Copy { dst: true, n, .. } if pinfull => {
                        for (i, sx) in sl.iter().enumerate() {
                            if x.off < sx.off + sx.size && sx.off < x.off + n {
                                written[i] = true;
                            }
                        }
                    }
                    Kind::Pin { .. }
                        if pinfull && pin_rngs.contains_key(&x.op) => {}
                    _ => return None,
                }
            }
            (if pinfull { outs >= 1 } else { outs == 1 }).then_some(written)
        };
        if whole_copy && frag_copy_stays_whole(size, &pieces, direct, per, word) {
            let w = if (out_min > 0 && size >= out_min)
                || (pinfull
                    && acc.iter().any(|x| matches!(x.kind, Kind::Pin { .. }))) {
                built_in_place()
            } else {
                None
            };
            // Padding is the exception: unwritten pieces of less than a
            // word in all (`PropertiesI`'s last byte).
            let take = w.as_ref().is_some_and(|w| {
                w.iter().zip(&pieces).filter(|(x, _)| !**x).map(|(_, p)| p.1).sum::<u64>() < word
            });
            if pliron_cfg::tracing_on() && w.is_some() && tracing::enabled!(target: "pliron::sroa", tracing::Level::DEBUG) {
                let fop = alloca_fn(ctx, alloca);
                let name = st.funcs.iter().find(|(_, f)| f.op == fop).map(|(n, _)| n.as_str()).unwrap_or("?");
                let unwritten: Vec<(u64, u64)> = w
                    .iter()
                    .flatten()
                    .zip(&pieces)
                    .filter(|(x, _)| !**x)
                    .map(|(_, &p)| p)
                    .collect();
                tracing::debug!(target: "pliron::sroa", "sroa: fragcopy-out {} {size} B, {} pieces, {direct} direct, unwritten {unwritten:?} in {name}",
                    if take { "split" } else { "kept" }, pieces.len());
            }
            if !take {
                return refuse(
                    st,
                    a,
                    if w.is_some() {
                        "fragcopy (unwritten pieces)"
                    } else {
                        "fragcopy"
                    },
                );
            }
        }
    }
    // `PLIRON_SROA_TAILSPLIT=1`: a pinned-but-unsyncable slice whose pin
    // is a bodiless-callee operand may turn syncable once `iropt_tail`
    // adopts cross-CGU nocapture/nowrite facts. Deferring keeps the
    // alloca whole for `retry_deferred`; if the facts never arrive the
    // retry takes the same `pin_a` split below, so deferral costs only
    // the in-between passes' view of the slot — which the pin path
    // leaves in memory anyway.
    if deferrable_pin
        && !st.sroa_facts
        && kn.tailsplit
        && sl.iter().enumerate().any(|(i, s)| s.pinned && !syncable[i])
    {
        st.sroa_defer.insert(a);
        return refuse(st, a, "deferred pin (bodiless callee)");
    }
    // `PLIRON_SROA_DEBUG=<fn substr>`: the access list and slices of each
    // split attempted in matching functions (eprintln, for bisect repros).
    if let Some(want) = kn.debug
        && crate::bisect_name(st, alloca_fn(ctx, alloca)).contains(want)
    {
        let kinds: Vec<String> = acc
            .iter()
            .map(|x| {
                let k = match x.kind {
                    Kind::Load => "load".to_string(),
                    Kind::Store => "store".to_string(),
                    Kind::Pin { idx, n } => format!("pin(arg{idx},n={n})"),
                    Kind::Copy { n, .. } => format!("copy(n={n})"),
                    Kind::Set { n, .. } => format!("set(n={n})"),
                    _ => "other".to_string(),
                };
                let w = access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(0);
                format!("{}@{}w{}{}", k, x.off, w, if x.flow { "F" } else { "" })
            })
            .collect();
        let sls: Vec<String> = sl
            .iter()
            .enumerate()
            .map(|(i, s)| format!("[{}+{} pin={} sync={}]", s.off, s.size, s.pinned, syncable[i]))
            .collect();
        eprintln!("SROADBG size={size} acc={} slices={}", kinds.join(" "), sls.join(" "));
    }

    // `PLIRON_SROA_PERSLICE=1` (opt-in): per-slice passthrough discrimination.
    // The whole-alloca rules above decide whether the aggregate splits at all;
    // this decides *which slices* of it promote. A slice whose values never
    // feed computation — every read is a copy-out or a direct load whose
    // result is only ever stored back into memory — gains nothing from SSA:
    // promoted, its value rides block params across every merge between the
    // write and the reconstitution store (regex-syntax pop_group's GroupState
    // threaded 27 of 28 fields through one merge purely to store them back;
    // the mov-xzr/spill storm of target/zeromat-report.md), while memory is
    // the natural merge point and the reconstitution stays copypair-
    // vectorizable memory-to-memory traffic. A slice is passthrough when:
    //   - it is neither pinned nor bad (pinned/flow slices keep the existing
    //     pin_a rules — v1 does not touch the sync machinery);
    //   - every direct load overlapping it exactly covers it and its result's
    //     uses are all store-value operands (any arithmetic, compare, cast,
    //     call or address use is computation);
    //   - every direct store overlapping it exactly covers it (a subint store
    //     is a read-modify-write — the read half is computation);
    //   - its accesses span more than one block (same-block write->read
    //     forwards cleanly in SSA — memory would be pure loss);
    //   - no access overlapping it sits inside a natural loop (raw
    //     intraprocedural depth, NOT ipoheat-effective: the hot merge-crossing
    //     construction functions like pop_group are loop-free callees, and a
    //     hot copy-out would pay a memory round trip per iteration against a
    //     loop-invariant SSA value).
    // Copies, memsets and escape copies are memory-bound in both worlds and
    // don't discriminate either way. Passthrough slices share one span alloca
    // (contiguity keeps the reconstitution copies vectorizable; the object is
    // escape_copies-protected so a later round can't re-split it).
    let mut keepmem = vec![false; sl.len()];
    if sroa_perslice() && st.target.has_regalloc() {
        for (i, s) in sl.iter().enumerate() {
            keepmem[i] = !s.pinned && !bad[i];
        }
        let mut firstb: Vec<Option<Ptr<BasicBlock>>> = vec![None; sl.len()];
        let mut multi = vec![false; sl.len()];
        let mut writes: Vec<Vec<Ptr<Operation>>> = vec![Vec::new(); sl.len()];
        let mut reads: Vec<Vec<Ptr<Operation>>> = vec![Vec::new(); sl.len()];
        for x in &acc {
            if x.flow || matches!(x.kind, Kind::Flow { .. } | Kind::Pin { .. }) {
                continue;
            }
            let (xoff, xn) = match x.kind {
                Kind::Load | Kind::Store => (
                    x.off,
                    access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(0),
                ),
                Kind::Copy { n, .. } | Kind::Set { n, .. } => (x.off, n),
                // An escape copy reads the whole object into a fresh temp.
                Kind::Escape { .. } => (0, size),
                // Skipped by the guard above; zero width never overlaps.
                Kind::Pin { .. } | Kind::Flow { .. } => (x.off, 0),
            };
            let b = x.op.deref(ctx).get_parent_block();
            for (i, s) in sl.iter().enumerate() {
                if !keepmem[i] || !(xoff < s.off + s.size && s.off < xoff + xn) {
                    continue;
                }
                match (firstb[i], b) {
                    (None, b) => firstb[i] = b,
                    (Some(b0), b) if Some(b0) != b => multi[i] = true,
                    _ => {}
                }
                match x.kind {
                    Kind::Store | Kind::Set { .. } => writes[i].push(x.op),
                    Kind::Copy { dst: true, .. } => writes[i].push(x.op),
                    Kind::Load => reads[i].push(x.op),
                    Kind::Copy { dst: false, .. } | Kind::Escape { .. } => reads[i].push(x.op),
                    _ => {}
                }
                match x.kind {
                    Kind::Load => {
                        if x.off != s.off || xn != s.size {
                            keepmem[i] = false;
                            continue;
                        }
                        let r = x.op.deref(ctx).get_result(ctx, 0);
                        let passthrough = r
                            .uses_iter(ctx)
                            .all(|u| Operation::is_op::<StoreOp>(u.user_op(), ctx) && u.find_index(ctx) == 0);
                        if !passthrough {
                            keepmem[i] = false;
                        }
                    }
                    Kind::Store => {
                        if x.off != s.off || xn != s.size {
                            keepmem[i] = false;
                        }
                    }
                    _ => {}
                }
            }
        }
        for i in 0..sl.len() {
            if !multi[i] {
                keepmem[i] = false;
            }
        }
        // Hot guard: any access inside a natural loop disqualifies. Computed
        // only when a candidate survives — one memoized domtree per function.
        if keepmem.iter().any(|&k| k) {
            let fop = alloca_fn(ctx, alloca);
            loopdepths.ensure(ctx, st, fop, *cfg_dirty);
            let ld = &loopdepths.as_ref().unwrap().1;
            for x in &acc {
                if x.flow || matches!(x.kind, Kind::Flow { .. } | Kind::Pin { .. }) {
                    continue;
                }
                let d = x
                    .op
                    .deref(ctx)
                    .get_parent_block()
                    .and_then(|b| ld.get(&b).copied())
                    .unwrap_or(0);
                // `PLIRON_SROA_PERSLICE_IPO` (default on): fold IPO entry
                // heat into the depth — a loop-free constructor invoked
                // once per parse character is hot even though every block
                // is depth 0 intraprocedurally. `=0` is the raw-depth
                // experiment.
                let hot = if !kn.perslice_ipo_off {
                    let fheat = st.fnheat.get(&fop).copied().unwrap_or(0);
                    crate::ipoheat::effective_depth(d, fheat) > 0
                } else {
                    d > 0
                };
                if !hot {
                    continue;
                }
                let (xoff, xn) = match x.kind {
                    Kind::Load | Kind::Store => (
                        x.off,
                        access_ty(ctx, x).map(|t| size_align(ctx, t).0).unwrap_or(0),
                    ),
                    Kind::Copy { n, .. } | Kind::Set { n, .. } => (x.off, n),
                    Kind::Escape { .. } => (0, size),
                    Kind::Pin { .. } | Kind::Flow { .. } => (x.off, 0),
                };
                for (i, s) in sl.iter().enumerate() {
                    if xoff < s.off + s.size && s.off < xoff + xn {
                        keepmem[i] = false;
                    }
                }
            }
        }
        // Never written at all: every read is undefined bytes. In SSA an
        // undef costs nothing (it materializes at the use, and with no
        // definition anywhere there is nothing to thread through a merge);
        // memory-resident it is a real load of uninitialised stack plus the
        // store — strictly worse in every shape.
        for i in 0..sl.len() {
            if writes[i].is_empty() && !reads[i].is_empty() {
                keepmem[i] = false;
            }
        }
        // No-threading test: a slice with exactly one write whose op
        // dominates every read has a single SSA definition reaching all
        // uses — no merge ever threads it, SSA forwarding is free and
        // memory residence is pure cost (the constructor shape: one memset
        // or one copy-in, straight-line reads below it). Everything else —
        // writes on several paths, a conditional write the reads escape, a
        // read of never-written state merging write with undef — is the
        // population whose SSA values ride block params.
        if keepmem.iter().any(|&k| k) {
            let fop = alloca_fn(ctx, alloca);
            loopdepths.ensure(ctx, st, fop, *cfg_dirty);
            if let Some((dom, _)) = loopdepths.as_ref() {
                let op_dom = |a: Ptr<Operation>, b: Ptr<Operation>| {
                    if a == b {
                        return false;
                    }
                    let (Some(ab), Some(bb)) = (
                        a.deref(ctx).get_parent_block(),
                        b.deref(ctx).get_parent_block(),
                    ) else {
                        return false;
                    };
                    if ab == bb {
                        let mut cur = a.get_next(ctx);
                        while let Some(op) = cur {
                            if op == b {
                                return true;
                            }
                            cur = op.get_next(ctx);
                        }
                        return false;
                    }
                    dom.dominates(ab, bb)
                };
                for (i, ws) in writes.iter().enumerate() {
                    if !keepmem[i] || ws.len() != 1 {
                        continue;
                    }
                    let w = ws[0];
                    if reads[i].iter().all(|&r| op_dom(w, r)) {
                        keepmem[i] = false;
                    }
                }
            }
        }
        // Every slice passthrough: the split would expand each copy into
        // per-slice load/store pairs for zero promoted slices — pure static
        // loss against the original memcpy. The aggregate stays whole.
        if keepmem.iter().all(|&k| k) {
            return refuse(st, a, "perslice (all passthrough)");
        }
        if pliron_cfg::tracing_on()
            && keepmem.iter().any(|&k| k)
            && tracing::enabled!(target: "pliron::sroa", tracing::Level::INFO)
        {
            let fop = alloca_fn(ctx, alloca);
            let name = st
                .funcs
                .iter()
                .find(|(_, f)| f.op == fop)
                .map(|(n, _)| n.as_str())
                .unwrap_or("?");
            let km: Vec<u64> = sl
                .iter()
                .enumerate()
                .filter(|(i, _)| keepmem[*i])
                .map(|(_, s)| s.off)
                .collect();
            tracing::info!(target: "pliron::sroa",
                "perslice {name} {size} B, {} slices, {} memory-resident at {km:?}",
                sl.len(),
                km.len());
        }
    }

    let count = alloca.deref(ctx).get_operand(ctx, 0);
    let i8t: TypeHandle = IntegerType::get(ctx, 8, Signedness::Signless).into();
    // `PLIRON_LTUNDEF=1`: the parent's `llvm.lifetime` markers also bound
    // its promoted slices (`State::lt_slices`); lowering turns them into
    // "contents undefined" defs of the slices' variables. Without them a slice's
    // value reaches around a loop to the next iteration: a `Result<(),
    // E>` local whose `Ok` writes only the niche word carries E's other
    // fields as loop-carried block params from one iteration's `Err` to
    // the next, which spill in call-heavy loops (NestLimiter::check:
    // 45 such params, 624 B of spill slots).
    let lt_root = if !kn.ltundef {
        None
    } else if a.uses_iter(ctx).any(|u| {
        matches!(
            intrinsic(st, u.user_op()),
            Some("llvm.lifetime.start" | "llvm.lifetime.end")
        )
    }) {
        Some(a)
    } else {
        st.lt_root.get(a).copied()
    };
    let ltundef = lt_root.is_some();
    let mut lt_new = Vec::new();
    // All pinned slices share one stack object: a callee handed a pointer
    // into the pin range may legally roam the whole extent, and per-slice
    // allocas aren't guaranteed to sit contiguously. The object covers
    // every pinned slice (a typed slice can extend past its pin range),
    // not just the ranges themselves.
    let (mut pin_lo, mut pin_hi, mut pin_al) = (u64::MAX, 0u64, 1u64);
    for x in &acc {
        match x.kind {
            Kind::Pin { idx, .. } => {
                if let Some((_, al)) = pin_extent(ctx, st, x.op, idx) {
                    pin_al = pin_al.max(al);
                }
            }
            // The flow-stored pointer keeps `a + x.off`'s alignment only if
            // `x.off - pin_lo` preserves its low bits — fold its alignment
            // into the pin_lo rounding below.
            Kind::Flow { .. } => {
                let low = 1u64 << x.off.trailing_zeros().min(6);
                pin_al = pin_al.max(low.min(align));
            }
            _ => {}
        }
    }
    for s in &sl {
        if s.pinned {
            pin_lo = pin_lo.min(s.off);
            pin_hi = pin_hi.max(s.off + s.size);
        }
    }
    // A valid `&T` arg means `x.off` was a multiple of `T`'s align in the
    // original alloca. Rounding `pin_lo` down to the widest pointee align
    // keeps `x.off - pin_lo` a multiple of it too, so the retargeted
    // pointer into `pin_a` stays correctly aligned for the callee.
    pin_lo &= !(pin_al - 1);
    // A `store *q <- ptr` (Flow) retargets the stored value to `pin_a`, so
    // the pointer's target offset must land inside the pinned span.
    if acc
        .iter()
        .any(|x| matches!(x.kind, Kind::Flow { .. }) && !(x.off >= pin_lo && x.off < pin_hi))
    {
        return refuse(st, a, "flow outside pin span");
    }
    let pin_a = if pin_lo < pin_hi {
        let arr = ArrayType::get(ctx, i8t, pin_hi - pin_lo).into();
        let op = AllocaOp::new(ctx, arr, count, 0).get_operation();
        op.insert_before(ctx, alloca);
        made.push(op);
        let v = op.deref(ctx).get_result(ctx, 0);
        st.allocas.insert(v, (pin_hi - pin_lo, align.max(1)));
        // Its bytes back a live call operand — re-splitting would just
        // re-pin the same range.
        st.escape_copies.insert(v);
        inherit_markers(ctx, st, a, v);
        Some(v)
    } else {
        None
    };
    // The passthrough span: one memory object covering every keepmem slice,
    // so adjacent reconstitution traffic stays contiguous (copypair can
    // widen it). `pt_lo` rounds down to the alloca's own alignment, keeping
    // each slice's relative offset — and so its effective alignment — what
    // it was in the original object.
    let (mut pt_lo, mut pt_hi) = (u64::MAX, 0u64);
    for (i, s) in sl.iter().enumerate() {
        if keepmem[i] {
            pt_lo = pt_lo.min(s.off);
            pt_hi = pt_hi.max(s.off + s.size);
        }
    }
    if pt_lo < pt_hi && align.is_power_of_two() {
        pt_lo &= !(align - 1);
    }
    let pt_a = if pt_lo < pt_hi {
        let arr = ArrayType::get(ctx, i8t, pt_hi - pt_lo).into();
        let op = AllocaOp::new(ctx, arr, count, 0).get_operation();
        op.insert_before(ctx, alloca);
        made.push(op);
        let v = op.deref(ctx).get_result(ctx, 0);
        st.allocas.insert(v, (pt_hi - pt_lo, align.max(1)));
        // Memory-resident by design: a later round re-splitting it would
        // undo the discrimination (a small enough span is trivially
        // promotable).
        st.escape_copies.insert(v);
        inherit_markers(ctx, st, a, v);
        Some(v)
    } else {
        None
    };
    let new: Vec<Value> = sl
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if s.pinned && !syncable[i] {
                return ptr_plus(ctx, st, pin_a.unwrap(), s.off - pin_lo, alloca);
            }
            if keepmem[i] {
                return ptr_plus(ctx, st, pt_a.unwrap(), s.off - pt_lo, alloca);
            }
            let arr = ArrayType::get(ctx, i8t, s.size).into();
            let op = AllocaOp::new(ctx, arr, count, 0).get_operation();
            op.insert_before(ctx, alloca);
            made.push(op);
            let v = op.deref(ctx).get_result(ctx, 0);
            let al = if s.off == 0 {
                align
            } else {
                align.min(1 << s.off.trailing_zeros())
            };
            st.allocas.insert(v, (s.size, al.max(1)));
            st.promoted.insert(v, s.ty);
            if ltundef {
                lt_new.push(v);
            }
            v
        })
        .collect();
    if let Some(r) = lt_root
        && !lt_new.is_empty()
    {
        for &v in &lt_new {
            st.lt_root.insert(v, r);
        }
        let mut all = st.lt_slices.remove(r).unwrap_or_default();
        all.extend(lt_new);
        st.lt_slices.insert(r, all);
    }
    let find = |off: u64| {
        sl.iter()
            .position(|s| s.off <= off && off < s.off + s.size)
            .unwrap()
    };
    for x in &acc {
        if x.flow {
            // Reached through a loaded-back pointer: keep the operand (it
            // resolves to a `pin_a` address once the temp slot promotes)
            // and only pin the touched slice.
            continue;
        }
        match x.kind {
            Kind::Load | Kind::Store => {
                let (i, ty) = (find(x.off), access_ty(ctx, x).unwrap());
                let (s, n) = (&sl[i], size_align(ctx, ty).0);
                if s.off == x.off && s.size == n {
                    let k = if x.kind == Kind::Load { 0 } else { 1 };
                    Operation::replace_operand(x.op, ctx, k, new[i]);
                    continue;
                }
                let sh = (x.off - s.off) * 8;
                let shc = mk_const(ctx, st, s.ty, ConstVal::Bits(sh as u128));
                let ins = |ctx: &mut Context, o: Ptr<Operation>| {
                    o.insert_before(ctx, x.op);
                    o.deref(ctx).get_result(ctx, 0)
                };
                let w = LoadOp::new(ctx, new[i], s.ty).get_operation();
                let w = ins(ctx, w);
                if x.kind == Kind::Load {
                    let v = LShrOp::new(ctx, w, shc).get_operation();
                    let v = ins(ctx, v);
                    let v = TruncOp::new(ctx, v, ty).get_operation();
                    let v = ins(ctx, v);
                    let r = x.op.deref(ctx).get_result(ctx, 0);
                    r.replace_all_uses_with(ctx, &v);
                } else {
                    let flags = IntegerOverflowFlagsAttr {
                        nsw: false,
                        nuw: false,
                    };
                    let val = x.op.deref(ctx).get_operand(ctx, 0);
                    let z = ZExtOp::new_with_nneg(ctx, val, s.ty, false).get_operation();
                    let z = ins(ctx, z);
                    let z = ShlOp::new_with_overflow_flag(ctx, z, shc, flags).get_operation();
                    let z = ins(ctx, z);
                    let s_bits = (int_bytes(ctx, s.ty).unwrap_or(s.size) * 8) as u32;
                    let keep = mask(
                        !(mask(u128::MAX, (n * 8) as u32) << sh),
                        s_bits,
                    );
                    let kc = mk_const(ctx, st, s.ty, ConstVal::Bits(keep));
                    let m = AndOp::new(ctx, w, kc).get_operation();
                    let m = ins(ctx, m);
                    let o = OrOp::new(ctx, m, z).get_operation();
                    let o = ins(ctx, o);
                    StoreOp::new(ctx, o, new[i])
                        .get_operation()
                        .insert_before(ctx, x.op);
                }
                Operation::erase(x.op, ctx);
            }
            Kind::Copy { dst, n } => {
                let other = x.op.deref(ctx).get_operand(ctx, if dst { 1 } else { 0 });
                let mut stores = Vec::new();
                for (i, s) in sl
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| x.off <= s.off && s.off + s.size <= x.off + n)
                {
                    let p = ptr_plus(ctx, st, other, s.off - x.off, x.op);
                    let (from, to) = if dst { (p, new[i]) } else { (new[i], p) };
                    let l = LoadOp::new(ctx, from, s.ty).get_operation();
                    l.insert_before(ctx, x.op);
                    stores.push((l.deref(ctx).get_result(ctx, 0), to));
                }
                for (v, to) in stores {
                    StoreOp::new(ctx, v, to)
                        .get_operation()
                        .insert_before(ctx, x.op);
                }
                st.intrinsics.remove(x.op);
                Operation::erase(x.op, ctx);
            }
            Kind::Set { n, byte, bval } => {
                for (i, s) in sl
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| x.off <= s.off && s.off + s.size <= x.off + n)
                {
                    if byte == Some(0) {
                        let c = mk_const(ctx, st, s.ty, ConstVal::Zero);
                        StoreOp::new(ctx, c, new[i])
                            .get_operation()
                            .insert_before(ctx, x.op);
                        continue;
                    }
                    let Some(byte) = byte else {
                        // Runtime byte: splat it — `zext(bval) * 0x0101..`
                        // fills the whole slice (LLVM does the same fold
                        // for `u64::from_ne_bytes([b; 8])`-style code, e.g.
                        // hashbrown's tag broadcast). Coverage is confined
                        // to int slices by the preflight in `split`.
                        let (bsize, _) = size_align(ctx, bval.get_type(ctx));
                        let v = if bsize < s.size {
                            let o = ZExtOp::new_with_nneg(ctx, bval, s.ty, false).get_operation();
                            o.insert_before(ctx, x.op);
                            o.deref(ctx).get_result(ctx, 0)
                        } else {
                            bval
                        };
                        let rep = (0..s.size).fold(0u128, |acc, k| acc | (1u128 << (8 * k)));
                        let c = mk_const(
                            ctx,
                            st,
                            s.ty,
                            ConstVal::Bits(mask(rep, (s.size * 8) as u32)),
                        );
                        let m = MulOp::new_with_overflow_flag(
                            ctx,
                            v,
                            c,
                            IntegerOverflowFlagsAttr {
                                nsw: false,
                                nuw: false,
                            },
                        )
                        .get_operation();
                        m.insert_before(ctx, x.op);
                        let m = m.deref(ctx).get_result(ctx, 0);
                        StoreOp::new(ctx, m, new[i])
                            .get_operation()
                            .insert_before(ctx, x.op);
                        continue;
                    };
                    if s.size <= 16 {
                        let rep =
                            (0..s.size).fold(0u128, |acc, k| acc | ((byte as u128) << (8 * k)));
                        let c = mk_const(
                            ctx,
                            st,
                            s.ty,
                            ConstVal::Bits(mask(rep, (s.size * 8) as u32)),
                        );
                        StoreOp::new(ctx, c, new[i])
                            .get_operation()
                            .insert_before(ctx, x.op);
                        continue;
                    }
                    // The repeated byte doesn't fit one u128 const:
                    // decompose into power-of-2-aligned integer stores.
                    let mut o = 0;
                    while o < s.size {
                        let mut k = 16;
                        while o % k != 0 || o + k > s.size {
                            k /= 2;
                        }
                        let ty = IntegerType::get(ctx, (k * 8) as u32, Signedness::Signless).into();
                        let rep = (0..k).fold(0u128, |acc, j| acc | ((byte as u128) << (8 * j)));
                        let c = mk_const(ctx, st, ty, ConstVal::Bits(rep));
                        let p = ptr_plus(ctx, st, new[i], o, x.op);
                        StoreOp::new(ctx, c, p)
                            .get_operation()
                            .insert_before(ctx, x.op);
                        o += k;
                    }
                }
                st.intrinsics.remove(x.op);
                Operation::erase(x.op, ctx);
            }
            Kind::Escape { idx } => {
                let arr = ArrayType::get(ctx, i8t, size).into();
                let tmp_op = AllocaOp::new(ctx, arr, count, 0).get_operation();
                tmp_op.insert_before(ctx, alloca);
                made.push(tmp_op);
                let tmp = tmp_op.deref(ctx).get_result(ctx, 0);
                st.allocas.insert(tmp, (size, align));
                st.escape_copies.insert(tmp);
                inherit_markers(ctx, st, a, tmp);
                for (i, s) in sl.iter().enumerate() {
                    let l = LoadOp::new(ctx, new[i], s.ty).get_operation();
                    l.insert_before(ctx, x.op);
                    let v = l.deref(ctx).get_result(ctx, 0);
                    let to = ptr_plus(ctx, st, tmp, s.off, x.op);
                    StoreOp::new(ctx, v, to)
                        .get_operation()
                        .insert_before(ctx, x.op);
                }
                let p = ptr_plus(ctx, st, tmp, x.off, x.op);
                Operation::replace_operand(x.op, ctx, idx, p);
            }
            Kind::Pin { idx, .. } => {
                // The callee always sees a `pin_a` address: pinned slices
                // live there, and syncable slices mirror into it around
                // each call.
                let p = ptr_plus(ctx, st, pin_a.unwrap(), x.off - pin_lo, x.op);
                Operation::replace_operand(x.op, ctx, idx, p);
            }
            Kind::Flow { idx } => {
                // The operand was `a + x.off`; its target byte moved
                // to `pin_a`, so the pointer value becomes a pin_a
                // address (`x.off - pin_lo` is nonneg — checked above).
                let p = ptr_plus(ctx, st, pin_a.unwrap(), x.off - pin_lo, x.op);
                Operation::replace_operand(x.op, ctx, idx, p);
            }
        }
    }
    // Sync the dual view: before each nonretaining pin call, write the
    // syncable slices' SSA values into `pin_a`; on its normal-return edge
    // (and, for an invoke, on a fresh unwind trampoline) reload them so
    // the callee's writes land back in SSA.
    //
    // Every syncable slice is synced for every call, not just the slices
    // overlapping that call's pinned arg extents: `pin_a` is a single
    // contiguous object, so a callee can legally roam all of it — a
    // slice pinned only by a different call's arg would otherwise expose
    // uninitialized mirror bytes to a roaming read and silently drop a
    // roaming write.
    if let Some(pa) = pin_a {
        let ss: Vec<usize> = (0..sl.len()).filter(|&i| syncable[i]).collect();
        for cop in pin_rngs.keys() {
            if ss.is_empty() {
                break;
            }
            // The call's `sret` argument is the whole alloca: it is the
            // call's return place, whose bytes are uninitialized when the
            // call starts (MIR assigns a call's destination wholesale), so
            // nothing the callee may read is in them, and every byte the
            // caller reads back afterwards (the reloads below) is one the
            // callee wrote. The writeback is dead stores. Not for invokes:
            // their unwind edge reloads too, and a cleanup could read the
            // destination's old value there. The mimas interpreter wrote
            // 136 bytes of `Flow` before every `step_one` call.
            let skip_wb = sret_only.get(cop).copied().unwrap_or(false) && !st.invokes.contains(*cop);
            if skip_wb && pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::sroa", "sroa: sret writeback skipped ({} slices)", ss.len());
            }
            for &i in ss.iter().filter(|_| !skip_wb) {
                let l = LoadOp::new(ctx, new[i], sl[i].ty).get_operation();
                l.insert_before(ctx, *cop);
                let lv = l.deref(ctx).get_result(ctx, 0);
                let p = ptr_plus(ctx, st, pa, sl[i].off - pin_lo, *cop);
                StoreOp::new(ctx, lv, p)
                    .get_operation()
                    .insert_before(ctx, *cop);
            }
            // A consuming drop needs no reload: the object is dead on both
            // the normal and the unwind edge, so the SSA slices' stale
            // values have no readers (and an invoke keeps its `call; br`
            // shape without a pad trampoline).
            if consuming_drop(ctx, *cop) {
                continue;
            }
            let next = cop.get_next(ctx);
            if let Some(next) = next {
                reload_sync(ctx, st, pa, pin_lo, &sl, &new, &ss, next);
            }
            let padc = st.invokes.get(*cop).copied();
            if let Some((pad, catch)) = padc {
                let region = cop
                    .deref(ctx)
                    .get_parent_block()
                    .unwrap()
                    .deref(ctx)
                    .get_parent_region()
                    .unwrap();
                let t = BasicBlock::new(ctx, None, vec![]);
                t.insert_at_back(region, ctx);
                let br = BrOp::new(ctx, pad, vec![]).get_operation();
                br.insert_at_back(t, ctx);
                reload_sync(ctx, st, pa, pin_lo, &sl, &new, &ss, br);
                st.invokes.insert(ctx, *cop, (t, catch));
                // The normal-path reloads went right after the invoke.
                crate::inline::end_block_at_invoke(ctx, st, *cop);
                *cfg_dirty = true;
            }
        }
    }
    erase_dead(ctx, geps.into_iter().rev().collect());
    if !a.is_used(ctx) {
        st.allocas.remove(a);
        Operation::erase(alloca, ctx);
    } else {
        // Split ran, but a use of `a` itself survives (e.g. a `flow`
        // access whose operand stays the loaded-back pointer): the alloca
        // remains a stack slot and the next round retries it.
        refuse(st, a, "partially split (alloca still used)");
    }
    true
}

/// Drop promotion for any alloca that ended up with a use lowering can't
/// turn into a variable access (it then stays a stack slot).
fn validate(ctx: &Context, st: &mut State, a: Value) {
    let Some(&ty) = st.promoted.get(a) else {
        return;
    };
    let ok = a.uses_iter(ctx).all(|u| {
        let op = u.user_op();
        let idx = u.find_index(ctx);
        if Operation::is_op::<LoadOp>(op, ctx) {
            leaf_compatible(ctx, ty, op.deref(ctx).get_result(ctx, 0).get_type(ctx))
        } else if Operation::is_op::<StoreOp>(op, ctx) {
            idx == 1 && leaf_compatible(ctx, ty, op.deref(ctx).get_operand(ctx, 0).get_type(ctx))
        } else {
            matches!(
                intrinsic(st, op),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            )
        }
    });
    if !ok {
        st.promoted.remove(a);
    }
}

/// Allocas anywhere in `f` (inlined callees' allocas live outside the entry block).
pub fn allocas(ctx: &Context, f: Ptr<Operation>) -> Vec<Ptr<Operation>> {
    // One output vector, no per-block one: this scans every op of the
    // function and runs twice per `run_fn`.
    let r = f.deref(ctx).get_region(ctx, 0);
    let mut out = Vec::new();
    for b in r.deref(ctx).iter(ctx) {
        for op in b.deref(ctx).iter(ctx) {
            if Operation::is_op::<AllocaOp>(op, ctx) {
                out.push(op);
            }
        }
    }
    out
}

// r[impl iropt.bisect]
/// SROA on one function (the module pass's per-function body; also the
/// inliner's callee simplification, `PLIRON_INLINE_SIMP`).
pub fn run_fn(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) {
    // `PLIRON_SROA_DCEPAD`: erase blocks unreachable over real + invoke
    // edges first. `nounwind` and invoke inlining orphan pad regions whose
    // `br` operands still route alloca addresses through block args —
    // blocking promotion (`phisimp` can't fold them: the unique value is
    // only known-non-dominating dead code). bench/sieve's `Vec` alloca
    // escaped this way, reloading ptr+len every inner-loop iteration.
    if crate::env_is("PLIRON_SROA_DCEPAD", "1") {
        crate::helpers::erase_unreachable_fn(ctx, st, f);
    }
    // No alloca anywhere: `forward_single_store`, the split rounds
    // and the trailing cleanup all have nothing to do.
    let mut wl = allocas(ctx, f);
    if wl.is_empty() {
        return;
    }
    // The `Dom` survives both `forward_single_store` calls — neither
    // it nor `split` moves edges; only a spliced invoke-pad
    // trampoline (flagged by `cfg_dirty`) forces a rebuild.
    let mut dom: Option<crate::domcheck::Dom> = None;
    let mut dom_stale = false;
    // Again after `phisimp`: loads that went through trivial block args
    // now name the slot directly.
    if crate::pass_enabled("PLIRON_SROA_FWD") {
        forward_single_store_d(ctx, st, f, &mut dom, Some(wl.clone()));
    }
    // Retry worklist instead of rescanning the body each round:
    // `split` erases its alloca only when the rewrite left it
    // unused — anything still in `st.allocas` (failed splits and
    // partial splits alike) is what the next round's rescan would
    // have retried, plus the ops `split` created, which sat just
    // before their parent in the scan. Order is preserved exactly.
    let bname = crate::bisect_name(st, f);
    // Loop-nesting depths for movewhole's frequency weighting: computed
    // at most once per function, on the first firing candidate. Not
    // invalidated by `cfg_dirty` splices — it feeds a profitability
    // heuristic only.
    let mut loopdepths = SplitDom::default();
    // The first `forward_single_store`'s tree is exact until a split
    // splices: `split` may take it rather than build its own.
    if !dom_stale {
        loopdepths.seed = dom.take();
    }
    for _round in 0..3 {
        let mut changed = false;
        let mut retry = Vec::new();
        let mut made = Vec::new();
        for op in wl.drain(..) {
            let a = op.deref(ctx).get_result(ctx, 0);
            let mut cfg_dirty = false;
            // One PLIRON_OPT_BISECT unit per split attempt.
            changed |= crate::bisect_in("sroa", &bname)
                && split(ctx, st, op, &mut made, &mut cfg_dirty, &mut loopdepths);
            dom_stale |= cfg_dirty;
            if cfg_dirty {
                loopdepths.seed = None;
                loopdepths.fresh = false;
            }
            retry.extend(made.drain(..));
            if st.allocas.contains(a) {
                retry.push(op);
            }
        }
        if !changed {
            break;
        }
        wl = retry;
    }
    // And after splitting: a slice left holding one stored value. It
    // erases loads, stores and geps but no alloca, so the list it scans
    // is also the cleanup's.
    let fin = allocas(ctx, f);
    if crate::pass_enabled("PLIRON_SROA_FWD") {
        if dom_stale {
            dom = None;
        }
        // A tree no splice has touched since it was built is the one
        // `forward_single_store` would build: the unused seed, or
        // `split`'s.
        if dom.is_none() {
            dom = loopdepths.seed.take();
        }
        if dom.is_none() && loopdepths.fresh {
            dom = loopdepths.ld.take().map(|(d, _)| d);
        }
        forward_single_store_d(ctx, st, f, &mut dom, Some(fin.clone()));
    }
    for op in fin {
        let a = op.deref(ctx).get_result(ctx, 0);
        if !a.is_used(ctx) {
            st.allocas.remove(a);
            st.promoted.remove(a);
            Operation::erase(op, ctx);
            continue;
        }
        validate(ctx, st, a);
    }
}

/// `PLIRON_SROA_TAILSPLIT=1` tail step: retry splits deferred on
/// bodiless-callee pins. Runs after `xfacts` adopt + `nocap3`, so a pin
/// that only lacked a cross-CGU fact may now read `nocapture`/`nowrite`
/// on the callee; `st.sroa_facts` makes a still-unproven retry take the
/// ordinary `pin_a` split rather than re-defer. Returns the number of
/// allocas this call promoted past deferral.
pub fn retry_deferred(ctx: &mut Context, st: &mut State) -> usize {
    if st.sroa_defer.is_empty() {
        return 0;
    }
    st.sroa_facts = true;
    let mut n = 0;
    for f in st
        .funcs
        .values()
        .map(|f| f.op)
        .filter(|&f| crate::opt_body(ctx, st, f))
        .collect::<Vec<_>>()
    {
        let bname = crate::bisect_name(st, f);
        let mut loopdepths = SplitDom::default();
        for op in allocas(ctx, f) {
            let a = op.deref(ctx).get_result(ctx, 0);
            if !st.sroa_defer.contains(a) || !st.allocas.contains(a) {
                continue;
            }
            let mut made = Vec::new();
            let mut cfg_dirty = false;
            // NB `a`/`op` may dangle after `split` (it erases an alloca
            // whose uses all retargeted) — don't touch them here.
            let ok = crate::bisect_in("sroa", &bname)
                && split(ctx, st, op, &mut made, &mut cfg_dirty, &mut loopdepths);
            n += usize::from(ok);
            for op in made {
                // Slice allocas the rewrite never wired up are dead.
                let v = op.deref(ctx).get_result(ctx, 0);
                if !v.is_used(ctx) {
                    st.allocas.remove(v);
                    st.promoted.remove(v);
                    Operation::erase(op, ctx);
                }
            }
        }
    }
    n
}

pub fn run(ctx: &mut Context, st: &mut State) {
    run_impl(ctx, st, None);
}

/// `sroa::run` restricted to a set of function names — the devirt window's
/// `sroa2` cleanup uses this so re-analysis reaches only the bodies that
/// round actually touched. A whole-module re-run re-litigates allocas the
/// head `sroa` already refused: an in-between simplification that erases
/// the blocking access (an out-of-range copy, a dead pin) flips the
/// verdict, and a split won that way can be worse than the slot it chops —
/// tokenize's `SplitInternal` state went memory-resident field-by-field
/// in CGUs whose devirt sites lived in sibling functions (run itself had
/// none): +12% on the kernel, bimodal across CGU partitionings.
pub fn run_in(ctx: &mut Context, st: &mut State, fns: &FxHashSet<String>) {
    run_impl(ctx, st, Some(fns));
}

/// Post-SROA SSA simplification (`PLIRON_SROA_POSTSIMP=1`): collapse block
/// arguments, constant casts/pointer-int tags, arithmetic, and constant
/// branches exposed by `sroa` + `irunroll` before `constload` / `fmtfast` /
/// `devirt` / `guardelim`.
pub fn post_simplify_fn(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) {
    if !crate::opt_body(ctx, st, f) {
        return;
    }
    if crate::pass_enabled("PLIRON_PHISIMP") {
        crate::phisimp::run_fn(ctx, st, f);
    }
    let mut erased_blocks = false;
    for _ in 0..2 {
        let mut changed = 0;
        changed += crate::cleanup::fold_const_ops(ctx, st, f);
        if crate::pass_enabled("PLIRON_INSTCOMBINE") {
            changed += crate::instcombine::run_one(ctx, st, f);
        }
        changed += crate::cleanup::fold_const_ops(ctx, st, f);
        let brs = crate::cleanup::fold_branches(ctx, st, f);
        changed += brs;
        if brs > 0 {
            erased_blocks = true;
            if crate::pass_enabled("PLIRON_PHISIMP") {
                changed += crate::phisimp::run_fn(ctx, st, f);
            }
        }
        if changed == 0 {
            break;
        }
    }
    if erased_blocks {
        for op in allocas(ctx, f) {
            let a = op.deref(ctx).get_result(ctx, 0);
            if !a.is_used(ctx) {
                st.allocas.remove(a);
                st.promoted.remove(a);
                Operation::erase(op, ctx);
            }
        }
    }
}

fn run_impl(ctx: &mut Context, st: &mut State, filt: Option<&FxHashSet<String>>) {
    let funcs: Vec<Ptr<Operation>> = st
        .funcs
        .iter()
        .filter(|(n, f)| filt.is_none_or(|s| s.contains(n.as_str())) && crate::opt_body(ctx, st, f.op))
        .map(|(_, f)| f.op)
        .collect();
    for &f in &funcs {
        run_fn(ctx, st, f);
    }
    if filt.is_none() && crate::env_is("PLIRON_IRUNROLL", "1") {
        crate::irunroll::run(ctx, st);
    }
    let postsimp_all = crate::env_is("PLIRON_SROA_POSTSIMP", "1");
    let postsimp_noloop = crate::env_is("PLIRON_SROA_POSTSIMP", "2");
    if filt.is_none() && (postsimp_all || postsimp_noloop) {
        for &f in &funcs {
            if postsimp_noloop && crate::cleanup::has_loop(ctx, f) {
                continue;
            }
            post_simplify_fn(ctx, st, f);
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        let total = st
            .funcs
            .values()
            .filter(|f| has_body(ctx, f.op))
            .map(|f| allocas(ctx, f.op).len())
            .sum::<usize>();
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "sroa {}: {} of {total} allocas promoted",
                st.cgu,
                st.promoted.len()
            )
        };
        {
            let (mut n, mut k, mut kk) = (0, 0, 0);
            for f in st.funcs.values().filter(|f| has_body(ctx, f.op)) {
                for b in f.op.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx) {
                    for op in b.deref(ctx).iter(ctx) {
                        if Operation::is_op::<pliron_llvm::ops::CondBrOp>(op, ctx) {
                            n += 1;
                            let c = op.deref(ctx).get_operand(ctx, 0);
                            if st.consts.contains(c) {
                                k += 1;
                            } else if let Some(d) = c.defining_op() {
                                if d.deref(ctx).operands(ctx).all(|o| st.consts.contains(o)) {
                                    kk += 1;
                                }
                            }
                        }
                    }
                }
            }
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::stats", "  cond_br {n}: {k} const cond, {kk} cond of all-const operands")
            };
        }
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
        {
            let mut h: std::collections::BTreeMap<String, usize> = Default::default();
            let kind = |v: Value| -> String {
                let Some(d) = v.defining_op() else {
                    return "arg".into();
                };
                if Operation::is_op::<AllocaOp>(d, ctx) {
                    let uses: Vec<String> = v
                        .uses_iter(ctx)
                        .map(|u| {
                            let o = u.user_op();
                            st.intrinsics
                                .get(o)
                                .cloned()
                                .unwrap_or_else(|| Operation::get_opid(o, ctx).to_string())
                                + &format!("#{}", u.find_index(ctx))
                        })
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    format!("alloca[{}]", uses.join(","))
                } else {
                    Operation::get_opid(d, ctx).to_string()
                }
            };
            for f in st.funcs.values().filter(|f| has_body(ctx, f.op)) {
                for b in f.op.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx) {
                    for op in b.deref(ctx).iter(ctx) {
                        if intrinsic(st, op) == Some("llvm.memcpy") {
                            let o: Vec<Value> = op.deref(ctx).operands(ctx).collect();
                            let c = if const_int(ctx, st, o[2]).is_some() {
                                "const"
                            } else {
                                "dyn"
                            };
                            *h.entry(format!("{c} {} <- {}", kind(o[0]), kind(o[1])))
                                .or_default() += 1;
                        }
                    }
                }
            }
            let mut v: Vec<_> = h.into_iter().collect();
            v.sort_by_key(|x| std::cmp::Reverse(x.1));
            for (n, c) in v.iter().take(25) {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::stats", "  memcpy {c:5} {n}")
                };
            }
        }
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
        {
            let mut h: std::collections::BTreeMap<String, usize> = Default::default();
            let fs: Vec<_> = st
                .funcs
                .values()
                .map(|f| f.op)
                .filter(|&f| has_body(ctx, f))
                .collect();
            for f in fs {
                for op in allocas(ctx, f) {
                    let a = op.deref(ctx).get_result(ctx, 0);
                    if !st.promoted.contains(a) {
                        *h.entry(why2(ctx, st, a)).or_default() += 1;
                    }
                }
            }
            // Per-function breakdown for a name filter: `PLIRON_SROA_WHYFN`.
            if let Some(filt) = crate::env_get("PLIRON_SROA_WHYFN") {
                for (name, f) in &st.funcs {
                    if !name.contains(&filt) || !has_body(ctx, f.op) {
                        continue;
                    }
                    for op in allocas(ctx, f.op) {
                        let a = op.deref(ctx).get_result(ctx, 0);
                        if !st.promoted.contains(a) {
                            let sz = st.allocas.get(a).map(|x| x.0).unwrap_or(0);
                            if pliron_cfg::tracing_on() {
                                tracing::info!(target: "pliron::stats", "  whyfn {sz:5}B v{} {} {name}", a.uid(), why2(ctx, st, a))
                            };
                        }
                    }
                }
            }
            let mut v: Vec<_> = h.into_iter().collect();
            v.sort_by_key(|x| std::cmp::Reverse(x.1));
            for (n, c) in v.iter().take(20) {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::stats", "  why {c:6} {n}")
                };
            }
        }
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
        {
            let mut h: std::collections::BTreeMap<String, usize> = Default::default();
            for f in st.funcs.values().filter(|f| has_body(ctx, f.op)) {
                for b in f.op.deref(ctx).get_region(ctx, 0).deref(ctx).iter(ctx) {
                    for op in b.deref(ctx).iter(ctx) {
                        let n = Operation::get_opid(op, ctx).to_string();
                        let n = st.intrinsics.get(op).map_or(n, |i| i.clone());
                        *h.entry(n).or_default() += 1;
                    }
                }
            }
            let mut v: Vec<_> = h.into_iter().collect();
            v.sort_by_key(|x| std::cmp::Reverse(x.1));
            for (n, c) in v.iter().take(30) {
                if pliron_cfg::tracing_on() {
                    tracing::info!(target: "pliron::stats", "  {c:7} {n}")
                };
            }
        }
    }
}

/// First use that blocks promotion of alloca `a` (PLIRON_STATS_WHY).
fn why(ctx: &Context, st: &State, a: Value) -> String {
    let mut memo = AccMemo::default();
    let mut work = vec![a];
    // The store->slot_loads->work re-entry path can cycle through shared
    // GEP/load chains; without a visited set the worklist grew without
    // bound and OOMed the backend under PLIRON_STATS_WHY.
    let mut seen: rustc_hash::FxHashSet<Value> = Default::default();
    let mut uses = Vec::new();
    let mut ubuf = Vec::new();
    while let Some(p) = work.pop() {
        if !seen.insert(p) {
            continue;
        }
        p.uses_into(ctx, &mut ubuf);
        for u in ubuf.iter().copied() {
            let op = u.user_op();
            let idx = u.find_index(ctx);
            if Operation::is_op::<GetElementPtrOp>(op, ctx) && idx == 0 {
                if gep_offset_m(ctx, st, op, &mut memo).is_none() {
                    return "dynamic gep".into();
                }
                work.push(op.deref(ctx).get_result(ctx, 0));
            } else if Operation::is_op::<LoadOp>(op, ctx) {
                uses.push("load");
            } else if Operation::is_op::<StoreOp>(op, ctx) && idx == 1 {
                uses.push("store");
            } else if Operation::is_op::<StoreOp>(op, ctx) && idx == 0 {
                match slot_loads(ctx, st, op.deref(ctx).get_operand(ctx, 1), 0, &mut memo) {
                    Some(ls) => work.extend(ls),
                    None => return "store-ptr escapes".into(),
                }
            } else if Operation::is_op::<PtrToIntOp>(op, ctx) {
                if int_may_repoint(ctx, op.deref(ctx).get_result(ctx, 0)) {
                    return "ptrtoint roundtrip".into();
                }
                uses.push("ptrtoint");
            } else if Operation::is_op::<ICmpOp>(op, ctx) {
                uses.push("icmp");
            } else if matches!(
                intrinsic(st, op),
                Some("llvm.lifetime.start" | "llvm.lifetime.end")
            ) {
                // Markers are skipped by `accesses` — not the blocker.
            } else if matches!(
                intrinsic(st, op),
                Some("llvm.memcpy" | "llvm.memmove" | "llvm.memset")
            ) && (idx == 0 || (idx == 1 && intrinsic(st, op) != Some("llvm.memset")))
                && const_int(ctx, st, op.deref(ctx).get_operand(ctx, 2)).is_some()
            {
                uses.push("mem");
            } else if diverging_arg(ctx, op, p) || copyable_arg(ctx, st, op, p, idx) {
                uses.push("escape");
            } else if pin_extent(ctx, st, op, idx).is_some() {
                uses.push("pin");
            } else {
                let n = st
                    .intrinsics
                    .get(op)
                    .cloned()
                    .unwrap_or_else(|| Operation::get_opid(op, ctx).to_string());
                let callee = Operation::get_op::<CallOp>(op, ctx)
                    .and_then(|c| match c.callee(ctx) {
                        CallOpCallable::Direct(id) => Some(format!("({id})")),
                        CallOpCallable::Indirect(_) => Some("(indirect)".into()),
                    })
                    .unwrap_or_default();
                return format!("{n} #{idx}{callee}");
            }
        }
    }
    format!("layout ({} accesses)", uses.len().min(10))
}

/// `why`, refined with the accesses/slices verdict (PLIRON_STATS_WHY).
/// The gate `split` last declined at (recorded under `tracing_on`)
/// names the real refusal when there was one; the recomputed
/// `accesses`/`slices` answer is the fallback.
fn why2(ctx: &mut Context, st: &State, a: Value) -> String {
    if let Some(&r) = st.sroa_why.get(a) {
        return r.into();
    }
    let w = why(ctx, st, a);
    if !w.starts_with("layout") {
        return w;
    }
    let Some(&(size, _)) = st.allocas.get(a) else {
        return "not in st.allocas".into();
    };
    if size == 0 || size > MAX_SIZE {
        return format!("size {}", if size == 0 { "0" } else { "> MAX_SIZE" });
    }
    let Some((acc, _)) = accesses(ctx, st, a, size, 0) else {
        return "accesses: out of range / self-copy".into();
    };
    if acc.is_empty() {
        return "no accesses".into();
    }
    match slices(ctx, &acc, Some((st, size))) {
        Err(e) => e.into(),
        Ok(_) => "splittable (round limit?)".into(),
    }
}

/// `forward_single_store` on every body; run before `phisimp` so block args
/// that only ever carry the forwarded value collapse before `split`.
pub fn forward(ctx: &mut Context, st: &State) {
    forward_impl(ctx, st, None);
}

/// `sroa::forward` restricted to a name set — the devirt window's
/// `sroa-fwd2` cleanup uses it so only bodies the round touched are
/// re-scanned.
pub fn forward_in(ctx: &mut Context, st: &State, fns: &FxHashSet<String>) {
    forward_impl(ctx, st, Some(fns));
}

fn forward_impl(ctx: &mut Context, st: &State, filt: Option<&FxHashSet<String>>) {
    let funcs: Vec<Ptr<Operation>> = st
        .funcs
        .iter()
        .filter(|(n, f)| filt.is_none_or(|s| s.contains(n.as_str())) && crate::opt_body(ctx, st, f.op))
        .map(|(_, f)| f.op)
        .collect();
    let n: usize = funcs
        .into_iter()
        .map(|f| forward_single_store(ctx, st, f))
        .sum();
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "sroa-fwd {}: {n} single-store allocas forwarded", st.cgu)
        };
    }
}

/// mem2reg's single-store case: an alloca whose only uses are one store and
/// same-typed loads that the store dominates (directly or through zero-offset
/// GEPs) is replaced by the stored value. This frees allocas whose address
/// was parked in such a slot (e.g. a closure's captured `&&K`), so `split`
/// can promote them too.
pub(crate) fn forward_single_store(ctx: &mut Context, st: &State, f: Ptr<Operation>) -> usize {
    let mut dom = None;
    forward_single_store_d(ctx, st, f, &mut dom, None)
}

/// `forward_single_store` over a caller-held `Dom` — `sroa::run` calls
/// this before and after its split rounds, and the dominator tree only
/// needs rebuilding when a split spliced in a trampoline block.
// r[impl iropt.sroa.fwd]
fn forward_single_store_d(
    ctx: &mut Context,
    st: &State,
    f: Ptr<Operation>,
    dom_slot: &mut Option<crate::domcheck::Dom>,
    // `allocas(ctx, f)` when the caller already has it.
    allocs: Option<Vec<Ptr<Operation>>>,
) -> usize {
    let allocs = allocs.unwrap_or_else(|| allocas(ctx, f));
    // No alloca → no single-store pattern anywhere; skip the domtree.
    if allocs.is_empty() {
        return 0;
    }
    // The dominator tree is built at the first single-store candidate:
    // most calls find none, and the tree was most of this pass's time.
    // `Dom::new` failing gives up on the function, as before.
    // `pos` is asked per (store, same-block load) pair — a fresh
    // `ops().position()` scan each time is O(loads × block ops). Block
    // order is stable within this pass, so index each block once.
    let mut posm: FxHashMap<Ptr<BasicBlock>, FxHashMap<Ptr<Operation>, usize>> =
        FxHashMap::default();
    let mut pos = |ctx: &Context, o: Ptr<Operation>| {
        let b = o.deref(ctx).get_parent_block().unwrap();
        posm.entry(b)
            .or_insert_with(|| {
                crate::inline::ops_iter(ctx, b)
                    .enumerate()
                    .map(|(i, x)| (x, i))
                    .collect()
            })
            .get(&o)
            .copied()
    };
    // `PLIRON_LTUNDEF=1`: lifetime markers touch no bytes, so they don't
    // block forwarding. Sound: a load past a `lifetime.start` reads
    // undefined bytes, which the single stored value refines.
    let skip_markers = crate::env_is("PLIRON_LTUNDEF", "1");
    let mut n = 0;
    let mut ubuf = Vec::new();
    for op in allocs {
        let (mut store, mut loads, mut geps, mut ok) = (None, Vec::new(), Vec::new(), true);
        let mut work = vec![op.deref(ctx).get_result(ctx, 0)];
        // The walk stops at the first use that disqualifies the alloca:
        // nothing it gathered is read once `ok` is false.
        'walk: while let Some(p) = work.pop() {
            p.uses_into(ctx, &mut ubuf);
            for u in ubuf.iter().copied() {
                if !ok {
                    break 'walk;
                }
                let o = u.user_op();
                ok &= !st.volatile.contains(o)
                    && if Operation::is_op::<StoreOp>(o, ctx) && u.find_index(ctx) == 1 {
                        store.replace(o).is_none()
                    } else if Operation::is_op::<LoadOp>(o, ctx) {
                        loads.push(o);
                        true
                    } else if Operation::is_op::<GetElementPtrOp>(o, ctx)
                        && u.find_index(ctx) == 0
                        && (gep_offset(ctx, st, o) == Some(0)
                            || !o.deref(ctx).get_result(ctx, 0).is_used(ctx))
                    {
                        geps.push(o);
                        work.push(o.deref(ctx).get_result(ctx, 0));
                        true
                    } else {
                        skip_markers
                            && matches!(
                                intrinsic(st, o),
                                Some("llvm.lifetime.start" | "llvm.lifetime.end")
                            )
                    };
            }
        }
        let Some(s) = store.filter(|_| ok && !loads.is_empty()) else {
            continue;
        };
        let dom = match dom_slot {
            Some(d) => &*d,
            None => match crate::domcheck::Dom::new(ctx, st, f) {
                Some(d) => &*dom_slot.insert(d),
                None => return n,
            },
        };
        let v = s.deref(ctx).get_operand(ctx, 0);
        let vt = v.get_type(ctx);
        let sb = s.deref(ctx).get_parent_block().unwrap();
        let fwd = dom.contains(sb)
            && loads.iter().all(|&l| {
                let lb = l.deref(ctx).get_parent_block().unwrap();
                // Unreachable loads never run (lowering traps those blocks).
                l.deref(ctx).get_result(ctx, 0).get_type(ctx) == vt
                    && (!dom.contains(lb)
                        || if lb == sb {
                            pos(ctx, s) < pos(ctx, l)
                        } else {
                            dom.dominates(sb, lb)
                        })
            });
        if !fwd || !crate::bisect_in("sroa-fwd", "") {
            continue;
        }
        for l in loads {
            let r = l.deref(ctx).get_result(ctx, 0);
            r.replace_all_uses_with(ctx, &v);
            Operation::erase(l, ctx);
        }
        Operation::erase(s, ctx);
        erase_dead(ctx, geps);
        n += 1;
    }
    n
}

/// `PLIRON_SROA_MWLW` frequency weighting: an access at loop-nesting
/// depth `d` counts `base^d` (depth capped at 8 against overflow). The
/// direct-access cap is at most 2*64 pieces, so the default base 1024
/// makes one in-loop access outvote any cold-access population.
fn mw_wdirect(base: usize, depths: &[u32]) -> usize {
    // Saturating throughout: several deep-nest accesses each counting
    // `base^8` would overflow a plain sum in a debug build (fuzz seed
    // 3441) — the count is a cap comparison, never arithmetic.
    depths
        .iter()
        .map(|&d| base.saturating_pow(d.min(8)))
        .fold(0usize, usize::saturating_add)
}

/// `PLIRON_SROA_MWCW` copy-side cap amplification, the denominator of the
/// per-entry ratio: scalarizing turns every whole-copy execution into one
/// load+store per piece, so copies nested in loops inflate what splitting
/// costs per entry exactly as in-loop accesses inflate what staying whole
/// costs. `mode` 0 is off (weight 1, the strict access-only rule); 1 is
/// the hottest single copy (`base^max` — relative-depth semantics, immune
/// to return-path fan-out); 2 sums the per-copy weights (the copies x
/// pieces doctrine literally, multiplicity included). Saturating
/// throughout — the weight is a cap multiplier, never arithmetic.
fn mw_copyweight(base: usize, depths: &[u32], mode: u32) -> usize {
    let w = |d: &u32| base.saturating_pow((*d).min(8));
    match mode {
        0 => 1,
        1 => depths.iter().map(w).max().unwrap_or(1).max(1),
        _ => depths
            .iter()
            .map(w)
            .fold(0usize, usize::saturating_add)
            .max(1),
    }
}

/// `PLIRON_SROA_MOVEWHOLE`: a large whole-copied aggregate stays whole
/// when direct loads/stores touch at most a third of its pieces and are
/// light overall (at most two per piece). A pure copy temporary has no
/// direct accesses and is better scalarized: SSA forwarding can erase the
/// temporary copy entirely. `size`/`word` are bytes.
fn move_whole_stays_whole(
    size: u64,
    pieces: &[(u64, u64)],
    direct: usize,
    touched: usize,
    word: u64,
) -> bool {
    size >= 6 * word
        && pieces.len() >= 6
        && direct != 0
        && touched * 3 <= pieces.len()
        && direct <= 2 * pieces.len()
}

/// `PLIRON_SROA_FRAGCOPY`: a whole-copied aggregate of `size` bytes cut
/// into `pieces` (`(offset, size)`) with `direct` loads and stores stays
/// whole: more pieces than words, at least two of them not a whole word
/// on a word boundary, and at most `per` direct accesses a piece.
fn frag_copy_stays_whole(size: u64, pieces: &[(u64, u64)], direct: usize, per: usize, word: u64) -> bool {
    pieces.len() as u64 > size.div_ceil(word)
        && pieces.iter().filter(|&&(off, sz)| off % word != 0 || sz % word != 0).count() >= 2
        && direct <= per * pieces.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inline::{blocks, ops};

    /// pulldown-cmark's `CowStr` stays whole; a struct of whole words, a
    /// byte tag ahead of two words, and an array the function computes
    /// on (many accesses a piece) split.
    #[test]
    fn frag_copy_rule() {
        let cowstr = [(0, 1), (1, 4), (5, 2), (7, 1), (8, 8), (16, 8)];
        assert!(frag_copy_stays_whole(24, &cowstr, 7, 8, 8));
        assert!(!frag_copy_stays_whole(24, &[(0, 8), (8, 8), (16, 8)], 6, 8, 8));
        assert!(!frag_copy_stays_whole(24, &[(0, 1), (8, 8), (16, 8)], 6, 8, 8));
        let words: Vec<(u64, u64)> = (0..16).map(|i| (4 * i, 4)).collect();
        assert!(frag_copy_stays_whole(64, &words, 32, 8, 8));
        assert!(!frag_copy_stays_whole(64, &words, 16 * 8 + 1, 8, 8));
        // Counted in 4-byte words (wasm32) the same array is whole words.
        assert!(!frag_copy_stays_whole(64, &words, 32, 8, 4));
    }

    /// regex-syntax's aligned 224-byte `GroupState` is the positive
    /// movewhole shape; small aggregates, many touched fields, hot direct
    /// access and pure copy temporaries stay scalarized.
    #[test]
    fn move_whole_rule() {
        let group: Vec<(u64, u64)> = (0..28).map(|i| (8 * i, 8)).collect();
        assert!(move_whole_stays_whole(224, &group, 8, 1, 8));
        assert!(move_whole_stays_whole(48, &group[..6], 4, 1, 8));
        assert!(!move_whole_stays_whole(40, &group[..5], 4, 1, 8));
        assert!(!move_whole_stays_whole(224, &group, 8, 10, 8));
        assert!(!move_whole_stays_whole(224, &group, 57, 1, 8));
        assert!(!move_whole_stays_whole(224, &group, 0, 0, 8));
        // The same size threshold is in target words: 24 bytes on a
        // 4-byte-word target is as large as 48 bytes on a 8-byte one.
        let words4: Vec<(u64, u64)> = (0..6).map(|i| (4 * i, 4)).collect();
        assert!(move_whole_stays_whole(24, &words4, 3, 1, 4));
    }

    /// `PLIRON_SROA_MWLW` weights: depth-0 accesses count one each at any
    /// base; the default base makes one in-loop access outweigh the whole
    /// direct-access cap (at most 2*64 = 128), deeper nests saturate
    /// instead of overflowing.
    #[test]
    fn move_whole_weighting() {
        assert_eq!(mw_wdirect(1024, &[0, 0, 0]), 3);
        assert_eq!(mw_wdirect(1, &[0, 2, 3]), 3);
        assert!(mw_wdirect(1024, &[0, 1]) > 2 * 64);
        assert!(mw_wdirect(1024, &[2]) > 2 * 64);
        // Deep nests saturate rather than wrap: still disqualifying.
        assert!(mw_wdirect(1024, &[30]) > 2 * 64);
        // Several saturating terms must not overflow the sum itself
        // (fuzz seed 3441 panicked in a debug build without it).
        assert!(mw_wdirect(1024, &[8, 8, 8]) > 2 * 64);
        // A small base weights without disqualifying outright.
        assert_eq!(mw_wdirect(4, &[0, 1, 2]), 1 + 4 + 16);
    }

    /// `PLIRON_SROA_MWCW` copy weights: mode 0 is the strict access-only
    /// rule (weight 1 whatever the copies do); mode 1 amplifies by the
    /// hottest copy only, so copies at the accesses' own depth excuse them
    /// and return-path fan-out counts once; mode 2 sums, so copy
    /// multiplicity scales the cap. Saturation cannot wrap.
    #[test]
    fn move_whole_copyweight() {
        // Off: no amplification ever.
        assert_eq!(mw_copyweight(1024, &[0, 3, 8], 0), 1);
        assert_eq!(mw_copyweight(1024, &[], 0), 1);
        // Max mode: the hottest single copy sets the weight.
        assert_eq!(mw_copyweight(1024, &[0, 0], 1), 1);
        assert_eq!(mw_copyweight(1024, &[0, 1], 1), 1024);
        assert_eq!(mw_copyweight(1024, &[1, 1, 1], 1), 1024);
        assert_eq!(mw_copyweight(1024, &[], 1), 1);
        // Sum mode: multiplicity counts.
        assert_eq!(mw_copyweight(1024, &[0, 0, 0], 2), 3);
        assert_eq!(mw_copyweight(1024, &[0, 1], 2), 1025);
        assert_eq!(mw_copyweight(4, &[0, 1, 2], 2), 1 + 4 + 16);
        // Deep nests saturate rather than wrap; the sum of saturating
        // terms saturates too (seed-3441 lesson).
        assert!(mw_copyweight(1024, &[8, 8, 8], 2) > 2 * 64);
        assert_eq!(mw_copyweight(usize::MAX, &[8], 1), usize::MAX);
    }

    /// `PLIRON_IPOHEAT`: entry heat adds to the access's local loop depth
    /// before the same weighting. Heat at or below 2 is neutral/warm
    /// entry-frequency evidence; IPO heat must exceed the first loop crossing
    /// before it is as disqualifying as exact intra-procedural loop depth.
    /// Missing heat (0) is the old intra-procedural weighting, and saturation
    /// cannot wrap the arithmetic.
    #[test]
    fn move_whole_heat_weighting() {
        use crate::ipoheat::effective_depth;
        assert_eq!(effective_depth(2, 0), 2);
        assert_eq!(mw_wdirect(1024, &[effective_depth(0, 0)]), 1);
        assert_eq!(mw_wdirect(1024, &[effective_depth(0, 1)]), 1);
        assert_eq!(mw_wdirect(1024, &[effective_depth(0, 2)]), 1);
        assert!(mw_wdirect(1024, &[effective_depth(0, 3)]) > 2 * 64);
        assert!(mw_wdirect(1024, &[effective_depth(u32::MAX - 1, 4)]) > 2 * 64);
    }

    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::parsable::parse_from_str;
    use pliron_llvm::ops::FuncOp;
    use pliron_llvm::types::{PointerType, VoidType};

    /// polars' `numeric_transpose`: `&mut values_buf as usize` is stored
    /// into a slot a call reads, and the callee writes through the number.
    /// The `ptrtoint` has no `inttoptr` user here, so the alloca was split:
    /// the `ptrtoint` moved to a fresh copy that nothing wrote before the
    /// call, and the callee read a `Vec` header of zeros (pliron-only
    /// SIGSEGV in polars-core's `test_transpose`, 2026-12-22; the drop
    /// glue call is what gave the split a pin span to move the `ptrtoint`
    /// into). The buffer must keep its stores ahead of the call.
    #[test]
    fn ptrtoint_through_memory_keeps_the_alloca() {
        let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @consume: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @x4core3ptr9drop_glue: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @t: llvm.func <builtin.integer i64 (builtin.integer i64, builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64, y: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    buf = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    cap = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *buf <- x;
    hi = llvm.gep <builtin.integer i8> (buf, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *hi <- y;
    n = llvm.ptrtoint buf to builtin.integer i64;
    llvm.store *cap <- n;
    c = llvm.call @consume (cap) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    hi2 = llvm.gep <builtin.integer i8> (buf, eight)[OperandIdx(1)] : llvm.ptr (0);
    r = llvm.load hi2 : builtin.integer i64;
    d = llvm.call @x4core3ptr9drop_glue (buf) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    llvm.return r
  }
}
"#;
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let f = blocks(ctx, mop)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .last()
            .unwrap();
        let mut st = State::default();
        let eops = ops(ctx, blocks(ctx, f)[0]);
        st.consts.insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
        st.consts.insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
        st.allocas.insert(eops[2].deref(ctx).get_result(ctx, 0), (16, 8));
        st.allocas.insert(eops[3].deref(ctx).get_result(ctx, 0), (8, 8));
        let (mut made, mut dirty, mut ld) = (Vec::new(), false, SplitDom::default());
        split(ctx, &mut st, eops[2], &mut made, &mut dirty, &mut ld);

        // Whatever `ptrtoint` names now, both of its words are stored
        // before the call that can read them.
        let body = ops(ctx, blocks(ctx, f)[0]);
        let pti = body
            .iter()
            .copied()
            .find(|&o| Operation::is_op::<PtrToIntOp>(o, ctx))
            .expect("ptrtoint");
        let p = pti.deref(ctx).get_operand(ctx, 0);
        let call = body
            .iter()
            .position(|&o| Operation::is_op::<CallOp>(o, ctx))
            .expect("call");
        let mut offs = FxHashSet::default();
        for &o in &body[..call] {
            if !Operation::is_op::<StoreOp>(o, ctx) {
                continue;
            }
            let addr = o.deref(ctx).get_operand(ctx, 1);
            if addr == p {
                offs.insert(0);
            } else if let Some(g) = addr.defining_op()
                && Operation::is_op::<GetElementPtrOp>(g, ctx)
                && g.deref(ctx).get_operand(ctx, 0) == p
            {
                offs.insert(8);
            }
        }
        assert_eq!(offs.len(), 2, "the buffer the call can reach was not written");
        assert!(int_may_repoint(ctx, pti.deref(ctx).get_result(ctx, 0)));
    }

    /// Parse `input`, register the `llvm.lifetime.start` ops in
    /// `st.intrinsics` (builder-side state the parser doesn't populate),
    /// and return (ctx-owned state, alloca value, marker op).
    fn lt_fixture(input: &str, st: &mut State, ctx: &mut Context) -> (Value, Ptr<Operation>) {
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let f = blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let (mut a, mut m) = (None, None);
        for b in blocks(ctx, f) {
            for o in ops(ctx, b) {
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    a = Some(o.deref(ctx).get_result(ctx, 0));
                }
                if Operation::is_op::<CallIntrinsicOp>(o, ctx) {
                    st.intrinsics.insert(o, "llvm.lifetime.start".to_string());
                    m = Some(o);
                }
            }
        }
        (a.unwrap(), m.unwrap())
    }

    const PRE: &str = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
            two = llvm.constant <builtin.integer <2: i64>> : builtin.integer i64;
            p = llvm.alloca [builtin.integer i16 x one] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i16>> : builtin.integer i16;
    "#;
    const POST: &str = "    }\n    }\n";

    /// `store -> lifetime.start -> load`: the load reads bytes defined
    /// before the marker — a zero restart at the marker would corrupt it
    /// (fuzz seed 13475's fn8 shape).
    #[test]
    fn marker_after_write_before_read() {
        let input = format!(
            "{PRE}        llvm.store *p <- v;\n            lt = llvm.call_intrinsic @\"llvm.lifetime.start\" (two, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n            r = llvm.load p : builtin.integer i16;\n            llvm.return\n{POST}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (a, m) = lt_fixture(&input, st, ctx);
        assert!(!lt_marker_bounded(ctx, st, &mut None, a, m));
    }

    /// The normal case: the marker opens the window and a dominating
    /// write inside it covers the read — the restart is invisible.
    #[test]
    fn marker_then_write_then_read() {
        let input = format!(
            "{PRE}        lt = llvm.call_intrinsic @\"llvm.lifetime.start\" (two, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n            llvm.store *p <- v;\n            r = llvm.load p : builtin.integer i16;\n            llvm.return\n{POST}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (a, m) = lt_fixture(&input, st, ctx);
        assert!(lt_marker_bounded(ctx, st, &mut None, a, m));
    }

    /// Every read precedes the marker: the restart can't reach them.
    #[test]
    fn reads_before_marker() {
        let input = format!(
            "{PRE}        llvm.store *p <- v;\n            r = llvm.load p : builtin.integer i16;\n            lt = llvm.call_intrinsic @\"llvm.lifetime.start\" (two, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n            llvm.return\n{POST}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (a, m) = lt_fixture(&input, st, ctx);
        assert!(lt_marker_bounded(ctx, st, &mut None, a, m));
    }

    /// A covering write must cover the read's whole byte range: writing
    /// [0,2) does not cover a read of [2,4).
    #[test]
    fn partial_cover_refused() {
        let input = format!(
            "{PRE}        two_off = llvm.gep <builtin.integer i8> (p, two)[OperandIdx(1)] : llvm.ptr (0);\n            lt = llvm.call_intrinsic @\"llvm.lifetime.start\" (two, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n            llvm.store *p <- v;\n            r = llvm.load two_off : builtin.integer i16;\n            llvm.return\n{POST}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (a, m) = lt_fixture(&input, st, ctx);
        assert!(!lt_marker_bounded(ctx, st, &mut None, a, m));
    }

    /// Cross-block: a write dominating the marker does not cover a read
    /// the marker dominates.
    #[test]
    fn write_dom_marker_dom_read() {
        let input = format!(
            "{PRE}        llvm.store *p <- v;\n            llvm.br ^mid()\n          ^mid():\n            lt = llvm.call_intrinsic @\"llvm.lifetime.start\" (two, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n            llvm.br ^tail()\n          ^tail():\n            r = llvm.load p : builtin.integer i16;\n            llvm.return\n{POST}"
        );
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let (a, m) = lt_fixture(&input, st, ctx);
        assert!(!lt_marker_bounded(ctx, st, &mut None, a, m));
    }

    /// `PLIRON_SROA_PERSLICE`: in a split aggregate, a field whose reads
    /// only ever feed stores back to memory (plus the bytes only a
    /// memset/copy ever touch) stays memory-resident in the shared span
    /// object, while a computed sibling field promotes. Without the
    /// discrimination every slice promotes.
    #[test]
    fn perslice_passthrough_stays_memory() {
        // Zero-init memset in entry, field stores in entry/bb1, whole-copy
        // out in bb2; field0's load feeds a compare (computation), field1's
        // load feeds only a store to memory (passthrough).
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            c32 = llvm.constant <builtin.integer <32: i64>> : builtin.integer i64;
            zero = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
            p = llvm.alloca [builtin.integer i8 x c32] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x c32] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            ms = llvm.call_intrinsic @"llvm.memset" (p, zero, c32) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
            llvm.store *p <- v;
            llvm.br ^bb1()
          ^bb1():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            p8 = llvm.gep <builtin.integer i8> (p, eight)[OperandIdx(1)] : llvm.ptr (0);
            llvm.store *p8 <- v;
            llvm.br ^bb2()
          ^bb2():
            mc = llvm.call_intrinsic @"llvm.memcpy" (dst, p, c32) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
            r0 = llvm.load p : builtin.integer i64;
            cmp0 = llvm.icmp r0 <EQ> v : builtin.integer i8;
            p8b = llvm.gep <builtin.integer i8> (p, eight)[OperandIdx(1)] : llvm.ptr (0);
            r1 = llvm.load p8b : builtin.integer i64;
            llvm.store *dst <- r1;
            llvm.return
          }
        }
        "#;
        let build = |st: &mut State, ctx: &mut Context| {
            let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
            let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
            let f = blocks(ctx, mop.get_operation())
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
                .unwrap();
            let mut allocs = Vec::new();
            for b in blocks(ctx, f) {
                for o in ops(ctx, b) {
                    if Operation::is_op::<AllocaOp>(o, ctx) {
                        st.allocas.insert(o.deref(ctx).get_result(ctx, 0), (32, 8));
                        allocs.push(o);
                    }
                    if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                        st.consts.insert(o.deref(ctx).get_operand(ctx, 1), ConstVal::Bits(8));
                    }
                    if Operation::is_op::<CallIntrinsicOp>(o, ctx) {
                        let name = if o.deref(ctx).get_operand(ctx, 1).get_type(ctx)
                            == IntegerType::get(ctx, 8, Signedness::Signless).into()
                        {
                            st.consts.insert(o.deref(ctx).get_operand(ctx, 1), ConstVal::Bits(0));
                            "llvm.memset"
                        } else {
                            "llvm.memcpy"
                        };
                        st.intrinsics.insert(o, name.to_string());
                        st.consts.insert(o.deref(ctx).get_operand(ctx, 2), ConstVal::Bits(32));
                    }
                }
            }
            allocs[0]
        };
        // Control (knob off): every slice promotes — 4 slice allocas.
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let pa = build(st, ctx);
        let (mut made, mut dirty, mut ld) = (Vec::new(), false, SplitDom::default());
        TEST_PERSLICE.with(|c| c.set(Some(false)));
        assert!(split(ctx, st, pa, &mut made, &mut dirty, &mut ld));
        TEST_PERSLICE.with(|c| c.set(None));
        assert_eq!(st.promoted.len(), 4, "control: all four slices promote");
        // On: only the computed field0 slice promotes; the rest share the
        // span object (one escape_copies-protected memory alloca).
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let pa = build(st, ctx);
        let (mut made, mut dirty, mut ld) = (Vec::new(), false, SplitDom::default());
        TEST_PERSLICE.with(|c| c.set(Some(true)));
        assert!(split(ctx, st, pa, &mut made, &mut dirty, &mut ld));
        TEST_PERSLICE.with(|c| c.set(None));
        assert_eq!(
            st.promoted.len(),
            3,
            "the computed field and the write-once gap bytes promote; the \
             passthrough field1 alone stays memory"
        );
        assert!(
            !st.escape_copies.is_empty(),
            "passthrough slices share a protected memory span"
        );
    }

    /// Same shape but the passthrough field's load feeds a compare:
    /// computation, so every slice promotes even with the knob on.
    #[test]
    fn perslice_computed_use_promotes() {
        let input = r#"
        builtin.module @m {
        ^block_0_0():
          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {
          ^entry():
            c32 = llvm.constant <builtin.integer <32: i64>> : builtin.integer i64;
            zero = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
            p = llvm.alloca [builtin.integer i8 x c32] : llvm.ptr (0);
            dst = llvm.alloca [builtin.integer i8 x c32] : llvm.ptr (0);
            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
            ms = llvm.call_intrinsic @"llvm.memset" (p, zero, c32) : llvm.func <llvm.void (llvm.ptr (0), builtin.integer i8, builtin.integer i64) variadic = false>;
            llvm.store *p <- v;
            llvm.br ^bb1()
          ^bb1():
            eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
            p8 = llvm.gep <builtin.integer i8> (p, eight)[OperandIdx(1)] : llvm.ptr (0);
            llvm.store *p8 <- v;
            llvm.br ^bb2()
          ^bb2():
            mc = llvm.call_intrinsic @"llvm.memcpy" (dst, p, c32) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
            r0 = llvm.load p : builtin.integer i64;
            cmp0 = llvm.icmp r0 <EQ> v : builtin.integer i8;
            p8b = llvm.gep <builtin.integer i8> (p, eight)[OperandIdx(1)] : llvm.ptr (0);
            r1 = llvm.load p8b : builtin.integer i64;
            cmp = llvm.icmp r1 <EQ> v : builtin.integer i8;
            llvm.return
          }
        }
        "#;
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let f = blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let mut allocs = Vec::new();
        for b in blocks(ctx, f) {
            for o in ops(ctx, b) {
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    st.allocas.insert(o.deref(ctx).get_result(ctx, 0), (32, 8));
                    allocs.push(o);
                }
                if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                    st.consts.insert(o.deref(ctx).get_operand(ctx, 1), ConstVal::Bits(8));
                }
                if Operation::is_op::<CallIntrinsicOp>(o, ctx) {
                    let name = if o.deref(ctx).get_operand(ctx, 1).get_type(ctx)
                        == IntegerType::get(ctx, 8, Signedness::Signless).into()
                    {
                        st.consts.insert(o.deref(ctx).get_operand(ctx, 1), ConstVal::Bits(0));
                        "llvm.memset"
                    } else {
                        "llvm.memcpy"
                    };
                    st.intrinsics.insert(o, name.to_string());
                    st.consts.insert(o.deref(ctx).get_operand(ctx, 2), ConstVal::Bits(32));
                }
            }
        }
        let (mut made, mut dirty, mut ld) = (Vec::new(), false, SplitDom::default());
        TEST_PERSLICE.with(|c| c.set(Some(true)));
        assert!(split(ctx, st, allocs[0], &mut made, &mut dirty, &mut ld));
        TEST_PERSLICE.with(|c| c.set(None));
        assert_eq!(
            st.promoted.len(),
            4,
            "the computed fields promote, and the write-once gap bytes have \
             no merge to thread through either"
        );
    }

    /// `PLIRON_SROA_PINE`: a `drop_glue` operand pins only the callee's
    /// arg extent — `drop_glue(&mut a)` on a 72-byte alloca with a
    /// 24-byte pointee is a `Pin{24}` access, not a whole-alloca `Escape`
    /// copy (one fresh temp fill per call site).
    #[test]
    fn drop_arg_pins_extent() {
        let input = "        builtin.module @m {\n        ^block_0_0():\n          llvm.func @t: llvm.func <llvm.void () variadic = false> [] {\n          ^entry():\n            one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;\n            p = llvm.alloca [builtin.integer i8 x one] : llvm.ptr (0);\n            v = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;\n            llvm.store *p <- v;\n            c = llvm.call @s1__RINvNtCscyJ6arFbMDT_4core3ptr9drop_glueE (p) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;\n            llvm.return\n          }\n        }\n";
        let ctx = &mut Context::new();
        let st = &mut State::default();
        let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, input)
            .expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let f = blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let mut a = None;
        let mut call = None;
        for b in blocks(ctx, f) {
            for o in ops(ctx, b) {
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    a = Some(o.deref(ctx).get_result(ctx, 0));
                }
                if Operation::get_op::<CallOp>(o, ctx).is_some() {
                    call = Some(o);
                }
            }
        }
        let (a, call) = (a.unwrap(), call.unwrap());
        st.allocas.insert(a, (72, 8));
        let fty = FuncType::get(
            ctx,
            VoidType::get(ctx).into(),
            vec![PointerType::get(ctx, 0).into()],
            false,
        );
        st.calls.insert(
            call,
            crate::state::CallInfo {
                fn_ty: fty.into(),
                exts: crate::state::Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: Some(vec![true].into_boxed_slice()),
                sret_nocap: false,
                arg_extent: Some(vec![(24, 8)].into_boxed_slice()),
                arg_noalias: None,
                arg_byval_ro: None,
                arg_ro: None,
                bb: false,
                callee: Some(
                    "s1__RINvNtCscyJ6arFbMDT_4core3ptr9drop_glueE".to_string(),
                ),
                noret: false,
            },
        );
        // Off (the default): the nocap-proven drop arg takes the Escape
        // arm — a fresh copy of the whole 72-byte alloca per call site.
        TEST_PINE.with(|c| c.set(Some(false)));
        let (acc, _) = accesses(ctx, st, a, 72, 0).unwrap();
        assert!(acc.iter().any(|x| matches!(x.kind, Kind::Escape { idx: 0 })));
        // On: the same operand pins only the 24-byte arg extent.
        TEST_PINE.with(|c| c.set(Some(true)));
        let (acc, _) = accesses(ctx, st, a, 72, 0).unwrap();
        assert!(
            acc.iter()
                .any(|x| matches!(x.kind, Kind::Pin { idx: 0, n: 24 }))
        );
        assert!(!acc.iter().any(|x| matches!(x.kind, Kind::Escape { .. })));
        TEST_PINE.with(|c| c.set(None));
    }

    #[test]
    fn subint_npot_i48_bounds() {
        let mut ctx = Context::default();
        let i48: TypeHandle = IntegerType::get(&mut ctx, 48, Signedness::Signless).into();
        let i64t: TypeHandle = IntegerType::get(&mut ctx, 64, Signedness::Signless).into();
        let i8t: TypeHandle = IntegerType::get(&mut ctx, 8, Signedness::Signless).into();
        assert_eq!(size_align(&ctx, i48).0, 8);
        assert_eq!(int_bytes(&ctx, i48), Some(6));
        // Off by default: i48 (sb=6 != size=8) rejects byte stores.
        assert!(!subint_fits(&ctx, i48, 0, 8, i8t, 0, 1, false));
        // Enabled: bytes 0..6 fit inside i48's semantic width; padding bytes 6..8 are rejected.
        for off in 0..6 {
            assert!(subint_fits(&ctx, i48, 0, 8, i8t, off, 1, true));
        }
        assert!(!subint_fits(&ctx, i48, 0, 8, i8t, 6, 1, true));
        assert!(!subint_fits(&ctx, i48, 0, 8, i8t, 7, 1, true));
        // Power-of-two i64 behavior is unchanged regardless of subint_npot.
        assert!(subint_fits(&ctx, i64t, 0, 8, i8t, 7, 1, false));
        assert!(subint_fits(&ctx, i64t, 0, 8, i8t, 7, 1, true));
    }

    /// `PLIRON_SROA_CALLREAD`: a pinned slice with zero direct reads stays
    /// memory-resident in `pin_a` instead of promoting with per-call
    /// writebacks and reloads; a sibling pinned slice that IS directly read
    /// still promotes.
    #[test]
    fn sroa_callread_skips_store_only_pin() {
        let run_case = |callread: bool, with_load: bool| -> (usize, usize) {
            let load_ir = if with_load {
                "    r = llvm.load p : builtin.integer i64;\n    llvm.return r\n"
            } else {
                "    llvm.return c0\n"
            };
            // Call inside a loop so `p` is live across iterations (`Kind::Pin`,
            // not a last-use `Kind::Escape` copy).
            let input = format!(
                "builtin.module @m {{\n^block_0_0():\n  llvm.func @t: llvm.func <builtin.integer i64 (builtin.integer i1) variadic = false> [] {{\n  ^entry(cond : builtin.integer i1):\n    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;\n    p = llvm.alloca [builtin.integer i8 x one] : llvm.ptr (0);\n    off8 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;\n    p8 = llvm.gep <builtin.integer i8> (p, off8)[OperandIdx(1)] : llvm.ptr (0);\n    c0 = llvm.constant <builtin.integer <11: i64>> : builtin.integer i64;\n    c1 = llvm.constant <builtin.integer <22: i64>> : builtin.integer i64;\n    llvm.store *p <- c0;\n    llvm.store *p8 <- c1;\n    llvm.br ^loop()\n  ^loop():\n    c = llvm.call @ext (p) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;\n    llvm.cond_br if cond ^loop() else ^exit()\n  ^exit():\n{load_ir}  }}\n}}\n"
            );
            let ctx = &mut Context::new();
            let st = &mut State::default();
            let op = parse_from_str(spaced(Operation::top_level_parser()), ctx, &input)
                .expect("parse");
            let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
            let f = blocks(ctx, mop.get_operation())
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
                .unwrap();
            let mut alloca_op = None;
            let mut call_ops = Vec::new();
            for b in blocks(ctx, f) {
                for o in ops(ctx, b) {
                    if Operation::is_op::<AllocaOp>(o, ctx) {
                        st.allocas.insert(o.deref(ctx).get_result(ctx, 0), (16, 8));
                        alloca_op = Some(o);
                    }
                    if Operation::is_op::<GetElementPtrOp>(o, ctx) {
                        st.consts.insert(o.deref(ctx).get_operand(ctx, 1), ConstVal::Bits(8));
                    }
                    if Operation::get_op::<CallOp>(o, ctx).is_some() {
                        call_ops.push(o);
                    }
                }
            }
            let fty = FuncType::get(
                ctx,
                VoidType::get(ctx).into(),
                vec![PointerType::get(ctx, 0).into()],
                false,
            );
            st.ident_to_sym.insert("ext".to_string(), "ext".to_string());
            st.nocapture.insert("ext".to_string(), [0].into_iter().collect());
            for call_op in call_ops {
                st.calls.insert(
                    call_op,
                    crate::state::CallInfo {
                        fn_ty: fty.into(),
                        exts: crate::state::Exts::default(),
                        foreign: false,
                        cc: None,
                        tail: false,
                        nocap: None,
                        sret_nocap: false,
                        arg_extent: Some(vec![(16, 8)].into_boxed_slice()),
                        arg_noalias: None,
                        arg_byval_ro: None,
                        arg_ro: None,
                        bb: false,
                        callee: Some("ext".to_string()),
                        noret: false,
                    },
                );
            }
            let (mut made, mut dirty, mut ld) = (Vec::new(), false, SplitDom::default());
            TEST_CALLREAD.with(|c| c.set(Some(callread)));
            assert!(split(ctx, st, alloca_op.unwrap(), &mut made, &mut dirty, &mut ld));
            TEST_CALLREAD.with(|c| c.set(None));
            let loads = blocks(ctx, f)
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .filter(|&o| Operation::is_op::<LoadOp>(o, ctx))
                .count();
            (st.promoted.len(), loads)
        };

        // Store-only pinned alloca: off promotes both slices (with 4 sync loads);
        // on promotes 0 slices and emits 0 loads.
        let (prom_off, loads_off) = run_case(false, false);
        assert_eq!(prom_off, 2, "without CALLREAD both store-only slices promote");
        assert!(loads_off >= 4, "without CALLREAD sync inserts writeback+reload loads");
        let (prom_on, loads_on) = run_case(true, false);
        assert_eq!(prom_on, 0, "with CALLREAD store-only slices stay in pin_a");
        assert_eq!(loads_on, 0, "with CALLREAD zero sync loads are emitted");

        // Mixed alloca (field 0 read, field 1 store-only): only field 0 promotes.
        let (prom_mixed, _) = run_case(true, true);
        assert_eq!(prom_mixed, 1, "only the directly-read slice promotes");
    }
}
