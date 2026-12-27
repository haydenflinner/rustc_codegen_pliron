//! Pliron-level inliner. Cranelift does no inlining, so small callees defined
//! in the same CGU are copied into their call sites before lowering. Callees are
//! processed bottom-up, so inlined bodies are inlined transitively; at invoke sites
//! the callee's calls become invokes to the same landing pad.
//! `PLIRON_INLINE=<max ops>` tunes the size limit; `0` disables it.
//!
//! `PLIRON_INLINE_MODEL` (default on; `0` = the old fixed thresholds) weighs
//! per-callsite cost vs. savings: see [`run`]. `PLIRON_INLINE_VERBOSE=1` logs
//! every callsite verdict with its score under either model.

use cranelift_module::Linkage;
use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::{BranchOpInterface, CallOpCallable, CallOpInterface};
use pliron::context::{Context, Ptr};
use pliron::irbuild::cloning::{IrMapping, clone_blocks_into_pairs};
use pliron::irbuild::inserter::OpInsertionPoint;
use pliron::irbuild::listener::DummyListener;
use pliron::irbuild::rewriter::{IRRewriter, Rewriter};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{Op, op_cast};
use pliron::operation::OpDbg;
use pliron::operation::Operation;
use pliron::r#type::{Typed, TypedHandle};
use pliron::value::Value;
use pliron_llvm::ops::{
    AddrSpaceCastOp, AllocaOp, AtomicCmpxchgOp, AtomicLoadOp, AtomicRmwOp, AtomicStoreOp,
    BitcastOp, BrOp, CallIntrinsicOp, CallOp, CondBrOp, ConstantOp, ExtractValueOp, FAddOp, FDivOp, FMulOp,
    FNegOp, FSubOp, FreezeOp, FuncOp, GetElementPtrOp, IndirectBrOp, InsertValueOp, LoadOp, PoisonOp,
    ReturnOp, StoreOp, SwitchOp, UndefOp,
    UnreachableOp,
};
use pliron_llvm::types::FuncType;
use pliron::location::Located;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::has_body;
use crate::state::{ConstVal, State, leaf_arg};
use crate::types::{leaf_range, size_align};

// r[impl iropt.inline.knobs]
const DEFAULT_LIMIT: usize = 320;
/// `PLIRON_DEADFREE`: purge `State` side tables after this many freed ops
/// (a purge is linear in the tables, so not after every free).
const FREE_PURGE: usize = 20_000;
pub const SMALL_LIMIT: usize = 40;
/// The `small` limit for wasm: still the flat no-bonus rules, but the
/// 40-op cap left iterator/UTF-8 helpers out of line in every hot loop —
/// +67% geomean on `bench/wasm` vs LLVM for ~6% less code. 512 is the
/// measured sweet spot: `hashbrown`'s `hash_one` (SipHash + probe glue)
/// sits just over `DEFAULT_LIMIT`, and inlining it drops hashmap from
/// +81% to +16% and hmget from +163% to +43% (geomean 1.08); 768 buys
/// nothing further and lets `tokenize` slip back to parity.
pub const WASM_LIMIT: usize = 512;
/// wasm loop-callsite bonus (x the flat limit): a call every iteration
/// pays the call+prologue cost every iteration, so a fatter callee is
/// worth it there — hashbrown's `hash_one` (SipHash, ~926 ops in cgu.0)
/// sits just over `WASM_LIMIT` but inlining it into `get`'s probe loop
/// is where most of the `bench/wasm` hashmap gap lives. Kept off for
/// -Os/-Oz, where growth is the point of `small`.
pub const WASM_HOT: usize = 3;

/// The inliner's size-versus-speed settings for one compilation.
#[derive(Clone, Copy, Debug)]
pub struct Mode {
    /// Size-sensitive output: the flat no-bonus rules (see [`run`]).
    pub small: bool,
    /// The flat limit in small mode.
    pub small_limit: usize,
    /// Small mode: loop callsites get `hot`x the limit; 0 disables.
    pub hot: usize,
}

impl Mode {
    /// The mode for `t`. Small on wasm32 and at `-Copt-level=s|z`. The
    /// wasm limit and loop bonus are measurement results on wasm
    /// ([`WASM_LIMIT`], [`WASM_HOT`]); -Os/-Oz keep the old 40-op limit
    /// and no bonus.
    // r[impl iropt.inline.small]
    pub fn of(t: &pliron_cfg::target::Target) -> Mode {
        let wasm = t.is_wasm();
        Mode {
            small: wasm || t.opt_size,
            small_limit: if wasm { WASM_LIMIT } else { SMALL_LIMIT },
            // wasm only: callsites in loops get WASM_HOT x the flat
            // limit (std `hash_one` into hashbrown's probe loop).
            hot: if wasm && !t.opt_size {
                crate::env_get("PLIRON_INLINE_HOT")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(WASM_HOT)
            } else {
                0
            },
        }
    }

    /// `-O0`'s `#[inline(always)]`-only round.
    pub const ALWAYS_ONLY: Mode = Mode {
        small: true,
        small_limit: SMALL_LIMIT,
        hot: 0,
    };
}
/// Whether a callee qualifies for the `PLIRON_INLINE_WASM_LEAF` waiver on
/// wasm `-O`: zero warm calls (only cold/panic callees), size within `max_n`,
/// and called from at most `max_callers` distinct functions (`0` = unbounded).
/// Note: callees may still contain loops (`dragon::div_2pow10`,
/// `Big32x40::add`, `Big32x40::mul_pow2` all have loops).
fn wasm_leaf_ok(
    enabled: bool,
    nwarm: usize,
    n: usize,
    max_n: usize,
    caller_fns: Option<usize>,
    max_callers: usize,
) -> bool {
    enabled
        && nwarm == 0
        && n <= max_n
        && (max_callers == 0 || caller_fns.is_some_and(|c| c <= max_callers))
}

/// Above this size, cold callsites under `PLIRON_INLINE_WASM_COLDKEEP`
/// (default off, `=1` on) only give allowlisted callees (hash/num/str/ast-parse)
/// the full `WASM_LIMIT`; everything else uses this flat cold cap — same
/// cliff as `PLIRON_INLINE_WASM_COLD=384`, but tokenize/parse helpers in
/// the band still inline. Denylist experiments (fmt-junk, alloc/math/sort)
/// each grew CODE ~1 KiB. (docs/history/2026-10-28-solo50.md).
pub const WASM_COLDKEEP_THRESH: usize = 384;

/// Callees tokenize/parse_only need above the cold cap. Keep patterns
/// tight: bare `3num` matched `fmt::num` (+19 KiB); `7unicode` is too wide.
pub fn wasm_cold_keep(sym: &str) -> bool {
    // Path fragments in v0 mangling — crate/module boundaries only.
    sym.contains("4core4hash")
        || sym.contains("4hash3sip")
        || sym.contains("4hash6Hasher")
        || sym.contains("4hash11BuildHasher")
        || sym.contains("std4hash")
        || sym.contains("4core3num")
        || sym.contains("6bignum")
        || sym.contains("7dec2flt")
        || sym.contains("from_ascii")
        || sym.contains("4core3str")
        || sym.contains("3str11validations")
        || sym.contains("4core4char")
        // regex-syntax tokenize: Parser::bump/char_at/peek, utf8_decode.
        || sym.contains("ast5parse")
        || sym.contains("11utf8_decode")
}

/// The `PLIRON_INLINE_WARMCALLS=3` warm-body bound for the loop bonus:
/// the base limit plus what the bonus itself adds (`limit * lb / 4`, so
/// `PLIRON_INLINE_LOOP=0` restores the plain base-limit bound).
fn warm_ops_bound(limit: usize, lb: usize) -> usize {
    limit.saturating_add(limit.saturating_mul(lb) / 4)
}

/// `PLIRON_INLINE_FREEFRAME` as a cap: unset/invalid is the tuned 1600;
/// zero is the kill switch for the tightening and restores the previous
/// 3500-op ceiling.
fn freeframe_cap(v: Option<&str>) -> usize {
    v.map_or(1600, |s| {
        if s == "0" {
            3500
        } else {
            s.parse().unwrap_or(1600)
        }
    })
}

/// Whether a dense EH/call-heavy single-caller body is too large to merge
/// into its caller merely because the out-of-line copy can die. `frame_cap`
/// is the non-loop caller+callee ceiling (`PLIRON_INLINE_FREEFRAME`); loop
/// sites keep the wider ceiling the loop-nest rule already used.
/// True when a callee in the run-start `single` snapshot still has a single
/// live call site when `require_live` is set.
fn single_is_live(in_snapshot: bool, live_callers: Option<usize>, require_live: bool) -> bool {
    in_snapshot && (!require_live || live_callers == Some(1))
}

fn free_big_frame_blocked(
    once_mode: &str,
    ci_n: usize,
    eh: bool,
    nwarm: usize,
    joined_ops: usize,
    in_loop: bool,
    frame_cap: usize,
) -> bool {
    once_mode == "1"
        && ci_n > 500
        && ((eh && nwarm >= 3) || nwarm >= 6)
        && joined_ops > if in_loop { 6000 } else { frame_cap }
}

/// Small mode's warm-call-sparse loop waiver: the calls that run each
/// iteration stay leaf-ish, the warm body itself fits the loop bonus,
/// and the callee is numeric floating-point work rather than parser or
/// iterator glue (tokenize's zero-warm-call scaffolding
/// loses 25% when the unshaped waiver pastes it).
fn warm_loop_leafish(
    nwarm: usize,
    nwarm_ops: usize,
    fp: usize,
    limit: usize,
    lb: usize,
    loop_calls: usize,
) -> bool {
    nwarm <= loop_calls && nwarm_ops <= warm_ops_bound(limit, lb) && fp >= 4
}

/// rustc's drop paths (`drop_in_place<T>` monomorphizations lower to the
/// `4core3ptr9drop_glue` v0 fragment; same test as `memcpyopt`'s).
/// `is_drop_glue` for other passes' diagnostics.
pub fn is_drop_glue_sym(sym: &str) -> bool {
    is_drop_glue(sym)
}

fn is_drop_glue(sym: &str) -> bool {
    sym.contains("4core3ptr9drop_glue") || sym.contains("13drop_in_place")
}

/// Rust v0-mangled `FnOnce::call_once` shim or its vtable thunk (cold
/// trampolines that should not absorb large address-taken closures).
fn is_call_once_shim(sym: &str) -> bool {
    (sym.starts_with("_RNvY") || sym.starts_with("_RNSNvY")) && sym.contains("9call_once")
}

/// `PLIRON_INLINE_TRAMPOLINE` (default on; `=0` off): cap the callsite threshold at `limit` when
/// duplicating a large (`callee_n > limit`) address-taken (`callee_taken`)
/// callee into a `FnOnce::call_once` shim or thin wrapper (`caller_size <= 16`
/// ops, e.g. `move |s, a| !f(s, a)`). Because `callee_taken`, the callee stays
/// out-of-line regardless, so inlining only duplicates it.
fn trampoline_cap(
    caller_sym: &str,
    caller_size: usize,
    callee_taken: bool,
    callee_n: usize,
    limit: usize,
) -> bool {
    callee_taken && callee_n > limit && (is_call_once_shim(caller_sym) || caller_size <= 16)
}

// Cost-model weights (`PLIRON_INLINE_MODEL`): a callsite is inlined when
// `cost <= threshold`.
/// Each call inside the callee costs this much on top of its own op: inlining
/// moves the call into the caller, it doesn't remove it. LLVM charges a call
/// roughly 5-10 instructions' worth; at 3, dispatchers like a 40-variant
/// enum's drop glue (126 ops, 40 calls) passed the base limit and every
/// `Option<Box<Pat>>` overwrite in syn pulled the whole tree in. 20: bench
/// kernels' alternating A/B geomean 1.001 vs 10, a regex-syntax
/// parse+translate driver flat, syn CPU −25% on top of the loop-bonus cap.
const CALL_OP_W: usize = 20;
/// Bonus per use a constant actual can fold (a scalar arg feeding arithmetic,
/// compares, selects, casts, ...).
const FOLD_USE: usize = 25;
/// Bonus per memory op a by-ref arg reaches through GEP/bitcast chains when
/// the actual is a local slot or a constant address: the inlined loads/stores
/// become direct (SROA/`loadfwd`/`constload` material).
const MEM_USE: usize = 20;
/// Shape-aware caps for the use bonuses. The bonus models the few accesses
/// whose addressing/slot traffic inlining can actually resolve; past a small
/// per-arg count the remaining accesses are work either way, and an unbounded
/// per-site sum lets memory-carried parser combinators buy thresholds LLVM
/// never gives them (`PLIRON_INLINE_SHAPE`).
const MEM_USE_ARG_CAP: u32 = 4;
const FOLD_USE_ARG_CAP: u32 = 8;

/// One bounded use bonus (`MEM_USE` or `FOLD_USE`): at most `arg_cap`
/// credited uses per argument, and at most `site_cap` threshold units per
/// callsite. The counts are already linear in the callee's parameter list.
fn capped_use_save(
    args: impl Iterator<Item = u32>,
    weight: usize,
    arg_cap: u32,
    site_cap: usize,
) -> usize {
    args.map(|n| n.min(arg_cap) as usize)
        .fold(0usize, |a, n| a.saturating_add(n.saturating_mul(weight)))
        .min(site_cap)
}

/// Warm IR ops per warm call below which a call-carrying body looks like a
/// parser combinator rather than a memory/compute loop. Measured shapes in
/// the crate-size corpus: winnow/toml combinators sit at 70-116 ops/call,
/// while hashbrown's `rehash_in_place` is 276 and miniz's `transfer` 349.
const COMBINATOR_OPS_PER_CALL: usize = 160;
/// Under `PLIRON_INLINE_LOOPCOMB=1`, dense warm-call dispatchers with at least
/// this many warm calls are shaped down to the combinator hint band even when
/// called inside a loop (e.g. `num-bigint` `Mul::mul`: 21 warm calls / 965 ops,
/// `MulAssign`: 14 warm calls / 582 ops inside `BigUint::pow`).
const LOOP_COMBINATOR_WARM: usize = 12;

fn loop_comb_on() -> bool {
    crate::env_is("PLIRON_INLINE_LOOPCOMB", "1")
}

/// The threshold multiplier a `#[inline]` callee earns at one site under
/// `PLIRON_INLINE_SHAPE`. rustc's hint means "small or hot leaf": keep the
/// full multiplier for leaf-ish bodies, sparse-call hot loops, and loop sites.
/// Dense warm-call traffic with EH scaffolding — the parser/combinator
/// shape — or a dense wide warm-call DAG at a plain non-loop site gets
/// LLVM's much smaller hint band instead. `hint` remains the explicit
/// ceiling, so `PLIRON_INLINE_HINT=2` still means no callee gets more than 2x.
fn combinator_shape_parts_with(
    nwarm: usize,
    nwarm_ops: usize,
    eh: bool,
    in_loop: bool,
    loopcomb: bool,
) -> bool {
    // Dense warm-call traffic is the parser/combinator shape: the body mostly
    // forwards parser state between calls, so inlining one level only exposes
    // another call-carrying body. Sparse calls in a large warm body are hot
    // memory/compute work (hashbrown's rehash, miniz's `transfer`); reducing
    // their hint leaves the loop body out of line and grows leaf-heavy crates.
    let dense_calls =
        nwarm > 0 && nwarm_ops < nwarm.saturating_mul(COMBINATOR_OPS_PER_CALL);
    dense_calls
        && ((!in_loop && (eh || nwarm >= 6))
            || (in_loop && loopcomb && nwarm >= LOOP_COMBINATOR_WARM))
}

fn combinator_shape_parts(
    nwarm: usize,
    nwarm_ops: usize,
    eh: bool,
    in_loop: bool,
) -> bool {
    combinator_shape_parts_with(nwarm, nwarm_ops, eh, in_loop, loop_comb_on())
}

fn shaped_hint_parts(
    hint: usize,
    nwarm: usize,
    nwarm_ops: usize,
    eh: bool,
    in_loop: bool,
) -> usize {
    if combinator_shape_parts(nwarm, nwarm_ops, eh, in_loop) {
        hint.min(2)
    } else {
        hint
    }
}

const SHAPE_STICKY_NONLOOP: u8 = 1;
const SHAPE_STICKY_LOOP: u8 = 2;

fn shape_bits(nwarm: usize, nwarm_ops: usize, eh: bool) -> u8 {
    (u8::from(combinator_shape_parts(nwarm, nwarm_ops, eh, false)) * SHAPE_STICKY_NONLOOP)
        | (u8::from(combinator_shape_parts(nwarm, nwarm_ops, eh, true)) * SHAPE_STICKY_LOOP)
}

fn record_shape_bits(
    comb_shape: &mut FxHashMap<Ptr<Operation>, u8>,
    op: Ptr<Operation>,
    nwarm: usize,
    nwarm_ops: usize,
    eh: bool,
) {
    let bits = shape_bits(nwarm, nwarm_ops, eh);
    if bits != 0 {
        *comb_shape.entry(op).or_default() |= bits;
    }
}

fn is_comb_shaped(
    comb_shape: &FxHashMap<Ptr<Operation>, u8>,
    ci: &CInfo,
    in_loop: bool,
    sticky: bool,
) -> bool {
    if combinator_shape_parts(ci.nwarm, ci.nwarm_ops, ci.eh, in_loop) {
        return true;
    }
    if sticky {
        let bit = if in_loop {
            SHAPE_STICKY_LOOP
        } else {
            SHAPE_STICKY_NONLOOP
        };
        return comb_shape.get(&ci.op).is_some_and(|&b| b & bit != 0);
    }
    false
}

/// Quick scan of `(nwarm, nwarm_ops, eh)` for recording sticky combinator
/// shape on a caller before its first inlining mutation (Order B: bottom-up
/// visits `Token::clone` as a caller before any caller scores it as a callee).
fn body_shape_facts(ctx: &Context, st: &State, f: Ptr<Operation>) -> (usize, usize, bool) {
    let (mut nwarm, mut nwarm_ops, mut eh) = (0usize, 0usize, false);
    for b in blocks_iter(ctx, f) {
        let mut bn = 0usize;
        let mut panic_block = false;
        for op in b.deref(ctx).iter(ctx) {
            let intr = st.intrinsics.get(op);
            if intr.is_some_and(|s| s == "llvm.assume") {
                continue;
            }
            bn += 1;
            eh |= st.invokes.contains(op) || intr.is_some_and(|s| s.starts_with("pliron.eh"));
            if Operation::is_op::<CallOp>(op, ctx) {
                let noret = st.calls.get(op).is_some_and(|i| i.noret);
                let cold = direct_callee(ctx, st, op)
                    .is_some_and(|c| st.funcs.get(c).is_some_and(|f| f.cold));
                if !noret && !cold {
                    nwarm += 1;
                }
                panic_block |= noret;
            }
        }
        if !panic_block {
            nwarm_ops += bn;
        }
    }
    (nwarm, nwarm_ops, eh)
}
/// `#[cold]` callees pollute the caller's hot layout: cost doubles.
const COLD_W: usize = 2;
/// Threshold cap (x the base limit) so the bonus terms can't grow without
/// bound; a single callsite never budgets more than this.
const MAX_T: usize = 32;
/// Default per-caller budget (x the base limit) of non-free inlined ops
/// (`PLIRON_INLINE_GROWTH`; `PLIRON_INLINE_GROWTH=8000` restores the old
/// `25x` cap). At `4x` (`1280` ops at `limit=320`), hot loop leaves like
/// `hash_one` (~930 ops) still inline, while large dispatchers in
/// `regex-syntax` stop absorbing thousands of repeated cold ops (-5.2% size).
const GROWTH_MULT: usize = 4;

pub fn blocks(ctx: &Context, f: Ptr<Operation>) -> Vec<Ptr<BasicBlock>> {
    // Bodiless `llvm.func` ops (extern decls like `rust_eh_personality`)
    // legitimately have no regions — callers iterating all funcs see an
    // empty body rather than a panic.
    let Some(r) = f.deref(ctx).regions(ctx).next() else {
        return Vec::new();
    };
    r.deref(ctx).collect_vec(ctx)
}

pub fn ops(ctx: &Context, b: Ptr<BasicBlock>) -> Vec<Ptr<Operation>> {
    b.deref(ctx).collect_vec(ctx)
}

/// Lazy `ops` — no `Vec` collect for read-only scans. The iterated
/// block's op list must not be mutated while iterating.
pub fn ops_iter<'a>(
    ctx: &'a Context,
    b: Ptr<BasicBlock>,
) -> impl Iterator<Item = Ptr<Operation>> + 'a {
    b.deref(ctx).iter(ctx)
}

/// Lazy `blocks` — no `Vec` collect for read-only scans. The function's
/// region-0 block list must not be mutated while iterating.
pub fn blocks_iter<'a>(
    ctx: &'a Context,
    f: Ptr<Operation>,
) -> impl Iterator<Item = Ptr<BasicBlock>> + 'a {
    let r = f.deref(ctx).regions(ctx).next();
    r.into_iter().flat_map(move |r| r.deref(ctx).iter(ctx))
}

/// `ops` into a caller-owned buffer so per-block walks allocate once.
pub fn ops_into(ctx: &Context, b: Ptr<BasicBlock>, out: &mut Vec<Ptr<Operation>>) {
    out.clear();
    b.deref(ctx).extend_vec(ctx, out);
}

pub fn direct_callee<'a>(ctx: &Context, st: &'a State, op: Ptr<Operation>) -> Option<&'a String> {
    // `st.calls` memoizes the resolved callee at scan time — one hash
    // probe instead of the attr-dict get + ident lookup every pass was
    // repeating per call site. The callee attr is constructor-only, so
    // the memo can't go stale; ops without an entry fall back below.
    if let Some(sym) = st.calls.get(op).and_then(|ci| ci.callee.as_ref()) {
        return Some(sym);
    }
    let c = Operation::get_op::<CallOp>(op, ctx)?;
    // Borrow the callee attr directly: `callee()` clones it into an owned
    // Identifier (one String alloc) and the obvious lookup then spends a
    // second on `to_string()` — per call op, per rescan round.
    if let Some(id) = c.get_attr_llvm_call_callee(ctx) {
        return st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref()));
    }
    match c.callee(ctx) {
        CallOpCallable::Direct(_) => unreachable!("checked above"),
        // An indirect call through a provable function address (a monomorphized
        // closure shim like hashbrown's `make_hasher`) is direct for inlining:
        // `devirt` rewrites these later, but that runs after the main pass.
        CallOpCallable::Indirect(p) => match st.consts.get(p) {
            Some(ConstVal::Sym { sym, off: 0 }) => st.funcs.get_key_value(sym).map(|(k, _)| k),
            // `consts` is codegen-time; passes that rewrite the callee
            // operand leave the Sym const on an aliased-away value, so
            // fall through to the operand's definition before giving up.
            _ => indirect_callee(ctx, st, p),
        },
    }
}

/// Resolve an indirect-call operand to a known function through its
/// definition chain: `llvm.addressof` and aliases of `sym_addr` values.
fn indirect_callee<'a>(ctx: &Context, st: &'a State, mut p: Value) -> Option<&'a String> {
    for _ in 0..8 {
        if let Some(ConstVal::Sym { sym, off: 0 }) = st.consts.get(p) {
            return st.funcs.get_key_value(sym).map(|(k, _)| k);
        }
        let d = p.defining_op()?;
        if let Some(a) = Operation::get_op::<pliron_llvm::ops::AddressOfOp>(d, ctx) {
            let id = a.get_global_name(ctx);
            let sym = st.ident_to_sym.get(AsRef::<str>::as_ref(id.as_ref()));
            return sym.and_then(|s| st.funcs.get_key_value(s).map(|(k, _)| k));
        }
        // Transparent defs (casts/bitwise ops on the pointer) — keep walking.
        if Operation::is_op::<BitcastOp>(d, ctx) || Operation::is_op::<AddrSpaceCastOp>(d, ctx) {
            p = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        return None;
    }
    None
}

/// `v` is a constant function or vtable address: a `Sym` constant or an
/// `addressof`, through casts and through block parameters every
/// predecessor feeds the same value (what an inlined body's params
/// become). `PLIRON_INLINE_ONCE_DEVIRT`'s site test.
fn const_fn_arg(ctx: &Context, st: &State, mut v: Value) -> bool {
    let preds = Preds::new(ctx);
    for _ in 0..8 {
        if let Some(ConstVal::Sym { .. }) = st.consts.get(v) {
            return true;
        }
        if let Some(b) = v.defining_block() {
            match arg_src(ctx, &preds, b, v) {
                Some(w) => {
                    v = w;
                    continue;
                }
                None => return false,
            }
        }
        let Some(d) = v.defining_op() else { return false };
        if Operation::is_op::<pliron_llvm::ops::AddressOfOp>(d, ctx) {
            return true;
        }
        if Operation::is_op::<BitcastOp>(d, ctx) || Operation::is_op::<AddrSpaceCastOp>(d, ctx) {
            v = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        return false;
    }
    false
}

/// Callee-body facts the callsite score is computed from.
struct CInfo {
    op: Ptr<Operation>,
    eh: bool,
    /// Op count.
    n: usize,
    /// Call ops inside the body (`CALL_OP_W` extra cost each under the model).
    ncalls: usize,
    /// Of those, calls that can run on a warm path: not to a `#[cold]`
    /// callee and not noreturn (bounds-check and overflow panics). The
    /// loop gate (`PLIRON_INLINE_LOOPCALLS`) counts these: inlining a body
    /// whose only calls are panics moves no call traffic into the loop
    /// (brotli's `EvaluateNode`: 18 calls, 13 of them panics).
    nwarm: usize,
    /// Ops outside the blocks that end in a noreturn call (bounds-check and
    /// overflow panic blocks): the body a warm path can execute. Under
    /// `PLIRON_INLINE_WARMCALLS=2` the cost is `nwarm_ops + CALL_OP_W *
    /// nwarm`, LLVM's shape: a cold panic block is code size, not work.
    nwarm_ops: usize,
    /// Params feeding an indirect call's target (see `devirt_params`).
    dvirt: Vec<usize>,
    /// Params reaching a branch condition (see `cond_params`).
    conds: Vec<usize>,
    /// Per-param memory-op uses a direct actual makes resolvable.
    mem: Vec<u32>,
    /// Per-param other foldable uses.
    fold: Vec<u32>,
    /// Floating-point arithmetic ops in the body (the numeric-work shape
    /// `PLIRON_INLINE_LEANCOST_FP` looks for).
    fp: usize,
}

/// Legality plus the body facts the callsite score needs, from ONE walk of
/// the callee body (the legality count, the indirect-call targets, and the
/// branch-condition roots used to be three separate scans; the small
/// def-chain DFSs they feed stay per-feature). The fixed thresholds only
/// profile callees a devirt/fold multiplier could rescue (as the old `dv` map
/// did); the model profiles every plausibly inlinable body.
// r[impl iropt.inline.scope]
/// `PLIRON_INLINE_NOSCAFFOLD` (default `0`): exclude zero-cost scaffolding
/// ops from `callee_info`'s op counts (`n` and `nwarm_ops`).
/// - `1`: `llvm.br` (`BrOp`), `llvm.alloca` (`AllocaOp`), `llvm.lifetime.*`
/// - `2`: `llvm.alloca`, `llvm.lifetime.*`
/// - `3`: `llvm.lifetime.*`
/// - `4`: `llvm.br`
fn is_scaffold(ctx: &Context, op: Ptr<Operation>, intr: Option<&str>, mode: u8) -> bool {
    match mode {
        1 => {
            intr.is_some_and(|s| s.starts_with("llvm.lifetime."))
                || Operation::is_op::<BrOp>(op, ctx)
                || Operation::is_op::<AllocaOp>(op, ctx)
        }
        2 => {
            intr.is_some_and(|s| s.starts_with("llvm.lifetime."))
                || Operation::is_op::<AllocaOp>(op, ctx)
        }
        3 => intr.is_some_and(|s| s.starts_with("llvm.lifetime.")),
        4 => Operation::is_op::<BrOp>(op, ctx),
        _ => false,
    }
}

fn callee_info(
    ctx: &Context,
    st: &State,
    sym: &str,
    model: bool,
    limit: usize,
    bonus: usize,
    fold: usize,
    count_fp: bool,
    no_scaffold: u8,
    dvirt_always: bool,
    switchshape: bool,
    noopcall: bool,
) -> Option<CInfo> {
    let f = &st.funcs[sym];
    if f.no_inline || f.linkage == Linkage::Preemptible || !has_body(ctx, f.op) {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::inline", "callee {sym}: no_inline={} linkage={:?} has_body={}",
            f.no_inline, f.linkage, has_body(ctx, f.op))
        };
        return None;
    }
    if crate::qstats::on() {
        let key = crate::qstats::key(&(model, limit, bonus, fold, count_fp, no_scaffold, dvirt_always));
        crate::qstats::note(ctx, crate::qstats::INFO, f.op, key);
    }
    let (mut n, mut ncalls, mut nwarm, mut nwarm_ops, mut eh, mut fp) =
        (0usize, 0usize, 0usize, 0usize, false, 0usize);
    let mut dvirt_tgt = Vec::new();
    let mut cond_roots = Vec::new();
    let fadd_tid = <FAddOp as Op>::get_concrete_op_info().1;
    let fsub_tid = <FSubOp as Op>::get_concrete_op_info().1;
    let fmul_tid = <FMulOp as Op>::get_concrete_op_info().1;
    let fdiv_tid = <FDivOp as Op>::get_concrete_op_info().1;
    let fneg_tid = <FNegOp as Op>::get_concrete_op_info().1;
    let call_tid = <CallOp as Op>::get_concrete_op_info().1;
    let condbr_tid = <CondBrOp as Op>::get_concrete_op_info().1;
    let switch_tid = <SwitchOp as Op>::get_concrete_op_info().1;
    let mut entry_blk: Option<Ptr<BasicBlock>> = None;
    let mut has_switch = false;
    for b in blocks_iter(ctx, f.op) {
        if entry_blk.is_none() {
            entry_blk = Some(b);
        }
        let binv = st.invokes.may_be_in(ctx, b);
        let mut bn = 0usize;
        let mut panic_block = false;
        for op in b.deref(ctx).iter(ctx) {
            let intr = st.intrinsics.get(op);
            // An `assume` marker emits no code: the body costs what it
            // would without it. (Its compare is counted either way: the
            // frontend emits it with or without the marker.)
            if intr.is_some_and(|s| s == "llvm.assume")
                || (no_scaffold != 0 && is_scaffold(ctx, op, intr.map(String::as_str), no_scaffold))
            {
                continue;
            }
            n += 1;
            bn += 1;
            let tid = Operation::op_type_id(op, ctx);
            if count_fp {
                fp += usize::from(
                    tid == fadd_tid
                        || tid == fsub_tid
                        || tid == fmul_tid
                        || tid == fdiv_tid
                        || tid == fneg_tid,
                );
            }
            let cinfo = st.calls.get(op);
            let dc = cinfo
                .and_then(|ci| ci.callee.as_deref())
                .or_else(|| {
                    (tid == call_tid)
                        .then(|| direct_callee(ctx, st, op))
                        .flatten()
                        .map(String::as_str)
                });
            if intr.is_some_and(|s| s.starts_with("llvm.va_") || s.starts_with("pliron.va."))
                || dc.is_some_and(|c| c == sym)
            {
                return None;
            }
            eh |= (binv && st.invokes.contains(op)) || intr.is_some_and(|s| s.starts_with("pliron.eh"));
            if tid == call_tid {
                let c = CallOp::from_operation(op);
                if noopcall
                    && dc.is_some_and(|s| crate::inline_cost::is_noop_callee(ctx, st, s))
                {
                    n -= 1;
                    bn -= 1;
                    continue;
                }
                ncalls += 1;
                let noret = cinfo.is_some_and(|i| i.noret);
                let cold = dc.is_some_and(|c| st.funcs.get(c).is_some_and(|f| f.cold));
                if !noret && !cold {
                    nwarm += 1;
                }
                panic_block |= noret;
                // Indirect target is operand 0; `callee()` would clone the
                // attr for a direct call only to discard it here.
                if c.get_attr_llvm_call_callee(ctx).is_none() {
                    dvirt_tgt.push(op.deref(ctx).get_operand(ctx, 0));
                }
            }
            if tid == switch_tid {
                has_switch = true;
            }
            if tid == condbr_tid || (model && tid == switch_tid) {
                cond_roots.push(op.deref(ctx).get_operand(ctx, 0));
            }
        }
        if !panic_block {
            nwarm_ops += bn;
        }
    }
    // `PLIRON_INLINE_LEAN`: wrappers inlined into this body count as the
    // calls they replaced.
    if let Some(&[d, dc, dw, _, _]) = st.lean_discount.get(&f.op) {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::inline", "lean discount {sym}: raw n={n} calls={ncalls} warm={nwarm} less {d}/{dc}/{dw}");
        }
        let d = d.min(n.saturating_sub(1));
        n -= d;
        nwarm_ops = nwarm_ops.saturating_sub(d).max(1);
        ncalls = ncalls.saturating_sub(dc);
        nwarm = nwarm.saturating_sub(dw);
    }
    if eh && !crate::pass_enabled("PLIRON_INLINE_EH") {
        return None;
    }
    let mut ci = CInfo {
        op: f.op,
        eh,
        n,
        ncalls,
        nwarm,
        nwarm_ops,
        dvirt: Vec::new(),
        conds: Vec::new(),
        mem: Vec::new(),
        fold: Vec::new(),
        fp,
    };
    let want = if model {
        n <= limit.saturating_mul(MAX_T)
    } else {
        n > limit && n <= limit.saturating_mul(bonus.max(fold))
    };
    // `PLIRON_INLINE_ONCE_DEVIRT` reads `dvirt` whatever the size.
    if !want {
        if dvirt_always
            && !dvirt_tgt.is_empty()
            && let Some(entry) = entry_blk
        {
            let params: Vec<Value> = entry.deref(ctx).arguments(ctx).collect();
            ci.dvirt = devirt_params(ctx, &params, &dvirt_tgt);
        }
        return Some(ci);
    }
    let Some(entry) = entry_blk else {
        return Some(ci);
    };
    let params: Vec<Value> = entry.deref(ctx).arguments(ctx).collect();
    if model || bonus > 1 || dvirt_always {
        ci.dvirt = devirt_params(ctx, &params, &dvirt_tgt);
    }
    if model || fold > 1 {
        ci.conds = cond_params(ctx, &params, &cond_roots);
    }
    if model {
        (ci.mem, ci.fold) = param_uses_in(ctx, st, f.op, entry, has_switch, switchshape);
    }
    Some(ci)
}

#[inline]
fn twopass_score(
    lean_n: usize,
    lean_calls: usize,
    nwarm: usize,
    warmcall: bool,
    call_w: usize,
) -> usize {
    let cw = if warmcall {
        lean_calls.min(nwarm)
    } else {
        lean_calls
    };
    lean_n.saturating_add(cw.saturating_mul(call_w))
}

#[inline]
fn twopass_threshold(
    t: usize,
    save: usize,
    limit: usize,
    twopass_t: usize,
    drop_save: bool,
) -> usize {
    let base_t = if drop_save { t.saturating_sub(save) } else { t };
    base_t.saturating_mul(twopass_t) / limit.max(1)
}

// Side-table annotation bits for [`CalleeTags`]. A callee's annotations
// are discovered once (lazily, on first inline) and replayed for every
// later inline of that body — otherwise each clone pays ~15 `ColMap`
// probes per op plus two `Vec` collects per block all over again.
const OP_CALLS: u16 = 1 << 0;
const OP_INTRINSICS: u16 = 1 << 1;
const OP_RMW: u16 = 1 << 2;
const OP_EXPECT: u16 = 1 << 3;
const OP_PROF_EDGES: u16 = 1 << 4;
const OP_VOLATILE: u16 = 1 << 5;
const OP_NONNULL: u16 = 1 << 6;
const OP_INBOUNDS: u16 = 1 << 7;
const OP_FROZEN_LOADS: u16 = 1 << 9;
const OP_RETURN: u16 = 1 << 10;

const V_ALLOCAS: u8 = 1;
const V_PROMOTED: u8 = 1 << 1;
const V_CONSTS: u8 = 1 << 2;
const V_RFROZEN: u8 = 1 << 3;
const V_RNOALIAS: u8 = 1 << 4;
const V_RFROZEN_OP: u8 = 1 << 5;
/// Carries debug-info variable pieces (`Context::dbg_notes`).
const V_DBGNOTE: u8 = 1 << 6;
/// Has `State::lt_slices` (`PLIRON_LTUNDEF`): the clone's entry lists the
/// clones of its slices.
const V_LTSLICES: u8 = 1 << 7;

const B_REGION: u8 = 1;
const B_PARENT: u8 = 1 << 1;
const B_BCOUNT: u8 = 1 << 2;

/// Which `State` side tables carry an entry for each block/op/value of a
/// callee body. Built by one body walk and cached per callee op; a body
/// that is itself rewritten as a caller drops its entry (see the
/// `tagcache.remove` after each caller's fixpoint).
#[derive(Default)]
struct CalleeTags {
    /// `blocks(ctx, callee)` — cached so each inline skips the collect.
    src: Vec<Ptr<BasicBlock>>,
    /// `(src block, call op)` pairs in body order — the call ops a clone
    /// carries, mapped through `IrMapping` at clone time so the rescan
    /// worklist enqueues them without re-walking the clone blocks.
    call_ops: Vec<(Ptr<BasicBlock>, Ptr<Operation>)>,
    blocks: Vec<(Ptr<BasicBlock>, u8)>,
    ops: Vec<(Ptr<Operation>, u16)>,
    /// Body-order position (blocks in `src` order, then ops in block
    /// order) of each `call_ops` / `ops` entry: its index in the pairs a
    /// whole-body clone returns, so the clone records no op map.
    call_pos: Vec<u32>,
    ops_pos: Vec<u32>,
    vals: Vec<(Value, u8)>,
    /// Min/max/count of value uids, op ords and block ords in the region-0
    /// walk — bounds for the dense `IrMapping` (out-of-range keys spill to
    /// hashing; counts bound the dense fill ratio).
    vb: (usize, usize, usize),
    ob: (usize, usize, usize),
    bb: (usize, usize, usize),
    /// `PLIRON_INLINE_MOVE`: the body may be spliced into its last caller
    /// instead of cloned (`move_blocks_into`). Debug info is rewritten in
    /// place identically to cloning (`inline_call_impl`), so moving does not
    /// depend on `-g`.
    /// no nested regions, no funclet rethrow (the one rewrite that erases
    /// a call op `Adj::inlined` still reads).
    movable: bool,
}

/// Which value-keyed tables `callee_tags` must probe: an empty table is
/// skipped for the whole body (most are empty in most builds).
#[derive(Clone, Copy)]
struct ValTabs {
    any: bool,
    allocas: bool,
    promoted: bool,
    consts: bool,
    lt_slices: bool,
    region_frozen: bool,
    region_noalias: bool,
    region_frozen_op: bool,
}

impl ValTabs {
    fn of(st: &State, notes: bool) -> Self {
        let t = ValTabs {
            any: false,
            allocas: !st.allocas.is_empty(),
            promoted: !st.promoted.is_empty(),
            consts: !st.consts.is_empty(),
            lt_slices: !st.lt_slices.is_empty(),
            region_frozen: !st.region_frozen.is_empty(),
            region_noalias: !st.region_noalias.is_empty(),
            region_frozen_op: !st.region_frozen_op.is_empty(),
        };
        ValTabs {
            any: notes
                || t.allocas
                || t.promoted
                || t.consts
                || t.lt_slices
                || t.region_frozen
                || t.region_noalias
                || t.region_frozen_op,
            ..t
        }
    }
}

fn tag_value(tags: &mut CalleeTags, st: &State, notes: Option<&FxHashMap<Value, NoteIds>>, vt: ValTabs, v: Value) {
    // (`notes`: `Context::dbg_notes`, when there are any.)
    if !vt.any {
        return;
    }
    let mut m = 0;
    if notes.is_some_and(|n| n.contains_key(&v)) {
        m |= V_DBGNOTE;
    }
    if vt.allocas && st.allocas.contains(v) {
        m |= V_ALLOCAS;
    }
    if vt.promoted && st.promoted.contains(v) {
        m |= V_PROMOTED;
    }
    if vt.consts && st.consts.contains(v) {
        m |= V_CONSTS;
    }
    if vt.lt_slices && st.lt_slices.contains(v) {
        m |= V_LTSLICES;
    }
    if vt.region_frozen && st.region_frozen.contains(v) {
        m |= V_RFROZEN;
    }
    if vt.region_noalias && st.region_noalias.contains(v) {
        m |= V_RNOALIAS;
    }
    if vt.region_frozen_op && st.region_frozen_op.contains(v) {
        m |= V_RFROZEN_OP;
    }
    if m != 0 {
        tags.vals.push((v, m));
    }
}

type NoteIds = smallvec::SmallVec<[u32; 2]>;

fn callee_tags(ctx: &Context, st: &State, callee: Ptr<Operation>) -> CalleeTags {
    if crate::qstats::on() {
        crate::qstats::note(ctx, crate::qstats::TAGS, callee, 0);
    }
    let src = blocks(ctx, callee);
    let call_tid = <CallOp as Op>::get_concrete_op_info().1;
    let ret_tid = <ReturnOp as Op>::get_concrete_op_info().1;
    let notes_ref = ctx.dbg_notes.borrow();
    let notes = (!notes_ref.is_empty()).then_some(&*notes_ref);
    let mut tags = CalleeTags::default();
    let nblk = src.len();
    tags.blocks.reserve(nblk.min(16));
    tags.ops.reserve(nblk.saturating_mul(2).min(64));
    tags.ops_pos.reserve(nblk.saturating_mul(2).min(64));
    let mut movable = true;
    let vt = ValTabs::of(st, notes.is_some());
    if vt.any {
        tags.vals.reserve(nblk.saturating_mul(2).min(64));
    }
    let (has_calls, has_intr, has_rmw, has_expect, has_pedges, has_vol, has_nn, has_inb, has_frz) = (
        !st.calls.is_empty(),
        !st.intrinsics.is_empty(),
        !st.rmw.is_empty(),
        !st.expect.is_empty(),
        !st.prof_edges.is_empty(),
        !st.volatile.is_empty(),
        !st.nonnull.is_empty(),
        !st.inbounds.is_empty(),
        !st.frozen_loads.is_empty(),
    );
    let (has_region, has_parent, has_bcount) =
        (!st.region_blocks.is_empty(), !st.region_parent.is_empty(), !st.prof_bcount.is_empty());
    let (mut vlo, mut vhi, mut nv) = (usize::MAX, 0usize, 0usize);
    let (mut olo, mut ohi, mut no) = (usize::MAX, 0usize, 0usize);
    let (mut blo, mut bhi) = (usize::MAX, 0usize);
    for &b in &src {
        blo = blo.min(b.ord());
        bhi = bhi.max(b.ord());
        let mut bm = 0;
        if has_region && st.region_blocks.contains(b) {
            bm |= B_REGION;
        }
        if has_parent && st.region_parent.contains(b) {
            bm |= B_PARENT;
        }
        if has_bcount && st.prof_bcount.contains(b) {
            bm |= B_BCOUNT;
        }
        if bm != 0 {
            tags.blocks.push((b, bm));
        }
        for a in b.deref(ctx).arguments(ctx) {
            let u = a.uid() as usize;
            vlo = vlo.min(u);
            vhi = vhi.max(u);
            nv += 1;
            tag_value(&mut tags, st, notes, vt, a);
        }
        for op in b.deref(ctx).iter(ctx) {
            let o = op.ord();
            olo = olo.min(o);
            ohi = ohi.max(o);
            no += 1;
            let tid = Operation::op_type_id(op, ctx);
            let mut m = 0;
            if has_calls && st.calls.contains(op) {
                m |= OP_CALLS;
            }
            if m & OP_CALLS != 0 || tid == call_tid {
                tags.call_ops.push((b, op));
                tags.call_pos.push((no - 1) as u32);
            }
            if has_intr
                && let Some(n) = st.intrinsics.get(op)
            {
                m |= OP_INTRINSICS;
                if n == "pliron.eh.rethrow" {
                    movable = false;
                }
            }
            if op.deref(ctx).num_regions() != 0 {
                movable = false;
            }
            if has_rmw && st.rmw.contains(op) {
                m |= OP_RMW;
            }
            if has_expect && st.expect.contains(op) {
                m |= OP_EXPECT;
            }
            if has_pedges && st.prof_edges.contains(op) {
                m |= OP_PROF_EDGES;
            }
            if has_vol && st.volatile.contains(op) {
                m |= OP_VOLATILE;
            }
            if has_nn && st.nonnull.contains(op) {
                m |= OP_NONNULL;
            }
            if has_inb && st.inbounds.contains(op) {
                m |= OP_INBOUNDS;
            }
            if has_frz && st.frozen_loads.contains(op) {
                m |= OP_FROZEN_LOADS;
            }
            if tid == ret_tid {
                m |= OP_RETURN;
            }
            if m != 0 {
                tags.ops.push((op, m));
                tags.ops_pos.push((no - 1) as u32);
            }
            for v in op.deref(ctx).results(ctx) {
                let u = v.uid() as usize;
                vlo = vlo.min(u);
                vhi = vhi.max(u);
                nv += 1;
                tag_value(&mut tags, st, notes, vt, v);
            }
        }
    }
    // usize::MAX lo means the callee had no entity of that kind — the
    // range then wraps to nothing and every key hashes.
    tags.vb = (vlo.min(vhi), vhi, nv);
    tags.ob = (olo.min(ohi), ohi, no);
    tags.bb = (blo.min(bhi), bhi, src.len());
    tags.src = src;
    tags.movable = movable;
    tags
}

/// Combine un-owned (`base`) parameter uses with per-`SwitchOp`-arm counts,
/// taking `max` across mutually-exclusive arms of each switch and summing
/// across distinct switches.
fn switch_arm_tally(base: u32, arms: &FxHashMap<(u32, u32), u32>) -> u32 {
    if arms.is_empty() {
        return base;
    }
    let mut by_sw: FxHashMap<u32, u32> = FxHashMap::default();
    for (&(sw_id, _), &cnt) in arms {
        let e = by_sw.entry(sw_id).or_default();
        if cnt > *e {
            *e = cnt;
        }
    }
    by_sw.values().fold(base, |a, &m| a.saturating_add(m))
}

/// Map each block exclusively reachable from one target of a top-level
/// `SwitchOp` to `(sw_id, arm_idx)`. Returns `None` immediately if the body
/// has no `SwitchOp`. One iterative RPO walk (`O(B + E)`): internal diamonds
/// inside an arm inherit the arm tag, while merge blocks and loop headers
/// revert to un-owned (`None`).
fn switch_arm_owners(
    ctx: &Context,
    bs: &[Ptr<BasicBlock>],
) -> Option<FxHashMap<Ptr<BasicBlock>, (u32, u32)>> {
    let mut has_switch = false;
    for &b in bs {
        if let Some(t) = b.deref(ctx).get_terminator(ctx)
            && Operation::is_op::<SwitchOp>(t, ctx)
        {
            has_switch = true;
            break;
        }
    }
    if !has_switch || bs.is_empty() {
        return None;
    }
    let block_set: FxHashSet<Ptr<BasicBlock>> = bs.iter().copied().collect();
    let mut preds: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    let mut is_switch: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut succ_map: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    for &b in bs {
        let Some(t) = b.deref(ctx).get_terminator(ctx) else {
            continue;
        };
        if Operation::is_op::<SwitchOp>(t, ctx) {
            is_switch.insert(b);
        }
        let mut succs: Vec<Ptr<BasicBlock>> = Vec::new();
        for s in t.deref(ctx).successors(ctx) {
            if block_set.contains(&s) && !succs.contains(&s) {
                succs.push(s);
                preds.entry(s).or_default().push(b);
            }
        }
        succ_map.insert(b, succs);
    }
    // Iterative DFS post-order -> reverse post-order from `bs[0]`.
    let mut seen: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut post: Vec<Ptr<BasicBlock>> = Vec::with_capacity(bs.len());
    let mut stack: Vec<(Ptr<BasicBlock>, usize)> = vec![(bs[0], 0)];
    seen.insert(bs[0]);
    while let Some((b, idx)) = stack.last_mut() {
        let cur = *b;
        let next = succ_map.get(&cur).and_then(|v| v.get(*idx).copied());
        if let Some(s) = next {
            *idx += 1;
            if seen.insert(s) {
                stack.push((s, 0));
            }
        } else {
            stack.pop();
            post.push(cur);
        }
    }
    post.reverse();
    let mut owner: FxHashMap<Ptr<BasicBlock>, (u32, u32)> = FxHashMap::default();
    let mut seed: FxHashMap<Ptr<BasicBlock>, (u32, u32)> = FxHashMap::default();
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut next_sw = 0u32;
    for b in post {
        if let Some(&tag) = seed.get(&b) {
            owner.insert(b, tag);
        } else if let Some(ps) = preds.get(&b)
            && !ps.is_empty()
        {
            let mut common: Option<(u32, u32)> = None;
            let mut ok = true;
            for p in ps {
                if !visited.contains(p) {
                    ok = false;
                    break;
                }
                let Some(&t) = owner.get(p) else {
                    ok = false;
                    break;
                };
                if let Some(c) = common {
                    if c != t {
                        ok = false;
                        break;
                    }
                } else {
                    common = Some(t);
                }
            }
            if ok && let Some(tag) = common {
                owner.insert(b, tag);
            }
        }
        visited.insert(b);
        if !owner.contains_key(&b) && is_switch.contains(&b) {
            let sw_id = next_sw;
            next_sw += 1;
            let mut arm_idx = 0u32;
            if let Some(succs) = succ_map.get(&b) {
                for &s in succs {
                    if s != b
                        && !visited.contains(&s)
                        && preds.get(&s).is_some_and(|ps| ps.len() == 1)
                    {
                        seed.insert(s, (sw_id, arm_idx));
                        arm_idx += 1;
                    }
                }
            }
        }
    }
    (!owner.is_empty()).then_some(owner)
}

/// Per entry-param use shape: `mem` = loads/stores/mem intrinsics reached
/// through GEP/bitcast chains (a by-ref arg whose actual is a local slot or a
/// constant becomes direct access the cleanup passes can resolve); `fold` =
/// other uses a constant actual can fold. Call/branch/return uses earn
/// neither — calls are priced by `ncalls`, block args don't fold in place.
/// When `switch_max` is true (`PLIRON_INLINE_SWITCHSHAPE`), uses inside
/// mutually-exclusive `SwitchOp` arms take `max` across arms instead of `sum`.
#[cfg(test)]
fn param_uses(
    ctx: &Context,
    st: &State,
    f: Ptr<Operation>,
    switch_max: bool,
) -> (Vec<u32>, Vec<u32>) {
    let Some(entry) = blocks_iter(ctx, f).next() else {
        return (Vec::new(), Vec::new());
    };
    param_uses_in(ctx, st, f, entry, switch_max, switch_max)
}

fn param_uses_in(
    ctx: &Context,
    st: &State,
    f: Ptr<Operation>,
    entry: Ptr<BasicBlock>,
    has_switch: bool,
    switch_max: bool,
) -> (Vec<u32>, Vec<u32>) {
    let nparams = entry.deref(ctx).arguments(ctx).count();
    if nparams == 0 {
        return (Vec::new(), Vec::new());
    }
    let arm_owners = if switch_max && has_switch {
        let bs = blocks(ctx, f);
        switch_arm_owners(ctx, &bs)
    } else {
        None
    };
    let (mut mem, mut fold) = (vec![0u32; nparams], vec![0u32; nparams]);
    let gep_tid = <GetElementPtrOp as Op>::get_concrete_op_info().1;
    let bc_tid = <BitcastOp as Op>::get_concrete_op_info().1;
    let load_tid = <LoadOp as Op>::get_concrete_op_info().1;
    let aload_tid = <AtomicLoadOp as Op>::get_concrete_op_info().1;
    let store_tid = <StoreOp as Op>::get_concrete_op_info().1;
    let astore_tid = <AtomicStoreOp as Op>::get_concrete_op_info().1;
    let call_tid = <CallOp as Op>::get_concrete_op_info().1;
    let br_tid = <BrOp as Op>::get_concrete_op_info().1;
    let condbr_tid = <CondBrOp as Op>::get_concrete_op_info().1;
    let switch_tid = <SwitchOp as Op>::get_concrete_op_info().1;
    let ibr_tid = <IndirectBrOp as Op>::get_concrete_op_info().1;
    let ret_tid = <ReturnOp as Op>::get_concrete_op_info().1;
    let unreach_tid = <UnreachableOp as Op>::get_concrete_op_info().1;
    let mut work: Vec<Value> = Vec::new();
    let mut seen: FxHashSet<Value> = FxHashSet::default();
    let mut arm_mem: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    let mut arm_fold: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    for (i, p) in entry.deref(ctx).arguments(ctx).enumerate() {
        work.clear();
        work.push(p);
        seen.clear();
        let mut budget = 64;
        arm_mem.clear();
        arm_fold.clear();
        while let Some(v) = work.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            for u in v.uses_iter(ctx) {
                let o = u.user_op();
                let ui = u.find_index(ctx);
                let tid = Operation::op_type_id(o, ctx);
                if (tid == gep_tid || tid == bc_tid) && ui == 0 {
                    let r = o.deref(ctx).get_result(ctx, 0);
                    if seen.insert(r) {
                        work.push(r);
                    }
                } else if tid == load_tid
                    || tid == aload_tid
                    || ((tid == store_tid || tid == astore_tid) && ui != 0)
                    || st
                        .intrinsics.get(o)
                        .is_some_and(|s| s.starts_with("llvm.mem") && ui <= 1)
                {
                if let Some(tag) = arm_owners
                    .as_ref()
                    .and_then(|m| o.deref(ctx).get_parent_block().and_then(|b| m.get(&b)))
                {
                    *arm_mem.entry(*tag).or_default() += 1;
                } else {
                    mem[i] += 1;
                }
                } else if !(tid == call_tid
                    || tid == br_tid
                    || tid == condbr_tid
                    || tid == switch_tid
                    || tid == ibr_tid
                    || tid == ret_tid
                    || tid == unreach_tid)
                {
                    if let Some(tag) = arm_owners
                        .as_ref()
                        .and_then(|m| o.deref(ctx).get_parent_block().and_then(|b| m.get(&b)))
                    {
                        *arm_fold.entry(*tag).or_default() += 1;
                    } else {
                        fold[i] += 1;
                    }
                }
            }
        }
        mem[i] = switch_arm_tally(mem[i], &arm_mem);
        fold[i] = switch_arm_tally(fold[i], &arm_fold);
    }
    (mem, fold)
}

/// Whether `v` is a scalar constant the model credits: literal bits, zero, or
/// a symbol address (vtables and fn pointers fold indirect calls; global
/// addresses make by-ref memory direct).
fn const_arg(st: &State, v: &Value) -> bool {
    matches!(
        st.consts.get(*v),
        Some(ConstVal::Bits(_) | ConstVal::Zero | ConstVal::Sym { .. })
    )
}

fn is_alloca_arg(ctx: &Context, st: &State, mut v: Value) -> bool {
    for _ in 0..8 {
        if st.allocas.contains(v) {
            return true;
        }
        let Some(op) = v.defining_op() else {
            return false;
        };
        if Operation::is_op::<GetElementPtrOp>(op, ctx)
            || Operation::is_op::<BitcastOp>(op, ctx)
            || Operation::is_op::<FreezeOp>(op, ctx)
            || Operation::is_op::<AddrSpaceCastOp>(op, ctx)
        {
            v = op.deref(ctx).get_operand(ctx, 0);
        } else {
            return false;
        }
    }
    st.allocas.contains(v)
}

thread_local! {
    static TEST_SPECLEAF: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_SPECLEAF` on the current thread for `f` (tests).
pub fn with_specleaf_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    with_specleaf_mode_for_test(u8::from(on), f)
}

/// Override `PLIRON_INLINE_SPECLEAF` mode (`0..=3`) on the current thread for `f` (tests).
pub fn with_specleaf_mode_for_test<T>(mode: u8, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<u8>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SPECLEAF.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_SPECLEAF.with(|c| c.replace(Some(mode)));
    let _g = Reset(prev);
    f()
}

thread_local! {
    static TEST_SPECREF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_SPECREF` on the current thread for `f` (tests).
pub fn with_specref_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SPECREF.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_SPECREF.with(|c| c.replace(Some(on))));
    f()
}

thread_local! {
    static TEST_LEAN: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_LEAN` (and its x86-64 default) on the current
/// thread for `f` (tests): the default depends on the host otherwise.
pub fn with_lean_for_test<T>(k: usize, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<usize>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LEAN.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_LEAN.with(|c| c.replace(Some(k))));
    f()
}

thread_local! {
    static TEST_TWOPASS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static TEST_TWOPASS_WARMLEAF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_TWOPASS_ZW_WARMOPS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_ALWAYS_TF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_CALLER_MAX: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_TWOPASS` on the current thread for `f` (tests).
pub fn with_twopass_for_test<T>(cap: usize, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<usize>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_TWOPASS.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_TWOPASS.with(|c| c.replace(Some(cap))));
    f()
}

thread_local! {
    static TEST_LEAN_DISC: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_LEAN_DISC` on the current thread for `f` (tests).
pub fn with_lean_disc_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LEAN_DISC.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_LEAN_DISC.with(|c| c.replace(Some(on))));
    f()
}

thread_local! {
    static TEST_LEAN_FANIN: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_LEAN_FANIN` on the current thread for `f` (tests).
pub fn with_lean_fanin_for_test<T>(mode: u8, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<u8>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LEAN_FANIN.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_LEAN_FANIN.with(|c| c.replace(Some(mode))));
    f()
}

thread_local! {
    static TEST_LOOPENG_LEAF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_LOOPENG_WARMLEAF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_LOOPENG_LEAF` on the current thread for `f` (tests).
pub fn with_loopeng_leaf_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LOOPENG_LEAF.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_LOOPENG_LEAF.with(|c| c.replace(Some(on))));
    f()
}

/// Override `PLIRON_INLINE_LOOPENG_WARMLEAF` on the current thread for `f` (tests).
pub fn with_loopeng_warmleaf_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LOOPENG_WARMLEAF.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_LOOPENG_WARMLEAF.with(|c| c.replace(Some(on))));
    f()
}

thread_local! {
    static TEST_ONCE_DEVIRT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_ONCE_DEVIRT` on the current thread for `f` (tests).
pub fn with_once_devirt_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_ONCE_DEVIRT.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_ONCE_DEVIRT.with(|c| c.replace(Some(on))));
    f()
}

fn specref_on() -> bool {
    TEST_SPECREF
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_SPECREF", "1"))
}

thread_local! {
    static TEST_SPECREF_LEAN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Override `PLIRON_INLINE_SPECREF_LEAN` on the current thread for `f`
/// (tests).
pub fn with_specref_lean_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SPECREF_LEAN.with(|c| c.set(self.0));
        }
    }
    let _g = Reset(TEST_SPECREF_LEAN.with(|c| c.replace(Some(on))));
    f()
}

fn specref_lean_on() -> bool {
    TEST_SPECREF_LEAN
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_SPECREF_LEAN", "1"))
}

fn specleaf_mode() -> u8 {
    if let Some(m) = TEST_SPECLEAF.with(|c| c.get()) {
        return m;
    }
    match crate::env_get("PLIRON_INLINE_SPECLEAF") {
        Some("3") => 3,
        Some("2") => 2,
        Some("1") => 1,
        _ => 0,
    }
}

/// Successor blocks, counting invoke landing-pad edges.
fn bsuccs(ctx: &Context, st: &State, b: Ptr<BasicBlock>) -> Vec<Ptr<BasicBlock>> {
    let mut v = Vec::new();
    // Invokes are non-terminator CallOps — they need the whole block scan;
    // successor lists live only on the terminator (`iter().last()` is O(1)).
    if st.invokes.may_be_in(ctx, b) {
        for op in b.deref(ctx).iter(ctx) {
            if let Some(&(l, _)) = st.invokes.get(op) {
                v.push(l);
            }
        }
    }
    if let Some(t) = b.deref(ctx).iter(ctx).last() {
        v.extend(t.deref(ctx).successors(ctx));
    }
    v
}

/// Blocks of `f` that can reach themselves: the callsite-context "in a loop"
/// signal (an inlined body there runs once per iteration, so a little extra
/// code is worth it). One Tarjan pass — a block loops iff its SCC has more
/// than one member or it has a self-edge; the quadratic per-block DFS this
/// replaces took ~100ms per rebuild on a post-inline `main`.
fn loop_blocks(ctx: &Context, st: &State, f: Ptr<Operation>) -> FxHashSet<Ptr<BasicBlock>> {
    // One ptr→local-ordinal map, then the whole Tarjan state is dense
    // Vecs — five hash structures shrank to one.
    let mut bs = blocks(ctx, f);
    let n = bs.len();
    let mut ord: FxHashMap<Ptr<BasicBlock>, usize> =
        bs.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let mut index = vec![u32::MAX; n];
    let mut low = vec![0u32; n];
    let mut onstack = vec![false; n];
    let mut selfedge = vec![false; n];
    let mut tstack: Vec<usize> = Vec::new();
    let mut out = FxHashSet::default();
    let mut next = 0u32;
    for i in 0..n {
        let ro = i;
        if index[ro] != u32::MAX {
            continue;
        }
        let mut work: Vec<(usize, Vec<Ptr<BasicBlock>>)> = Vec::new();
        index[ro] = next;
        low[ro] = next;
        next += 1;
        tstack.push(ro);
        onstack[ro] = true;
        work.push((ro, bsuccs(ctx, st, bs[ro])));
        while let Some((v, succs)) = work.last_mut() {
            let v = *v;
            let Some(w) = succs.pop() else {
                work.pop();
                if low[v] == index[v] {
                    let mut scc = Vec::new();
                    while let Some(w) = tstack.pop() {
                        onstack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if scc.len() > 1 {
                        out.extend(scc.iter().map(|&o| bs[o]));
                    } else if selfedge[scc[0]] {
                        out.insert(bs[scc[0]]);
                    }
                }
                if let Some(&(u, _)) = work.last() {
                    low[u] = low[u].min(low[v]);
                }
                continue;
            };
            // A successor can be a block `blocks` didn't list (a
            // terminator referencing outside region 0) — the old code
            // treated it as a fresh node; grow the dense state to match.
            let wo = match ord.get(&w) {
                Some(&o) => o,
                None => {
                    let o = bs.len();
                    bs.push(w);
                    ord.insert(w, o);
                    index.push(u32::MAX);
                    low.push(0);
                    onstack.push(false);
                    selfedge.push(false);
                    o
                }
            };
            if wo == v {
                selfedge[v] = true;
            } else if index[wo] == u32::MAX {
                index[wo] = next;
                low[wo] = next;
                next += 1;
                tstack.push(wo);
                onstack[wo] = true;
                work.push((wo, bsuccs(ctx, st, w)));
            } else if onstack[wo] {
                low[v] = low[v].min(low[wo]);
            }
        }
    }
    out
}

/// `has_loop` memo on `cs`: `entry(cs.clone())` paid a String alloc on
/// every hit — most lookups hit (recursive groups rescore often).
fn callee_has_loop(
    ctx: &Context,
    st: &State,
    has_loop: &mut FxHashMap<String, bool>,
    cs: &str,
    op: Ptr<Operation>,
) -> bool {
    if let Some(&v) = has_loop.get(cs) {
        return v;
    }
    let v = !loop_blocks(ctx, st, op).is_empty();
    has_loop.insert(cs.to_string(), v);
    v
}

/// Parameter indices of `f` that (through loads / GEPs) feed an indirect call's
/// target: a constant address there (a vtable, a fn pointer) lets `devirt`
/// make the call direct once `f` is inlined, as LLVM's inline-cost bonus does.
/// `targets` is the indirect-call operand-0s `callee_info` already collected.
fn devirt_params(ctx: &Context, params: &[Value], targets: &[Value]) -> Vec<usize> {
    let mut out = Vec::new();
    for &t in targets {
        let mut p = t;
        for _ in 0..4 {
            if let Some(i) = params.iter().position(|&a| a == p) {
                if !out.contains(&i) {
                    out.push(i);
                }
                break;
            }
            match p.defining_op() {
                Some(d)
                    if Operation::is_op::<LoadOp>(d, ctx)
                        || Operation::is_op::<GetElementPtrOp>(d, ctx) =>
                {
                    p = d.deref(ctx).get_operand(ctx, 0);
                }
                _ => break,
            }
        }
    }
    out
}

/// Parameter indices of `f` that reach a conditional branch's condition
/// through a short def chain: a scalar-constant argument there folds the
/// branch in the inlined clone, so the callsite gets a size-limit bonus.
/// `roots` is the branch-condition operands `callee_info` already collected
/// (it decides whether `switch` conditions are included).
fn cond_params(ctx: &Context, params: &[Value], roots: &[Value]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut work: Vec<Value> = Vec::new();
    let mut seen: FxHashSet<Value> = FxHashSet::default();
    for &root in roots {
        work.clear();
        work.push(root);
        seen.clear();
        let mut budget = 32;
        while let Some(v) = work.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            if let Some(i) = params.iter().position(|&a| a == v) {
                if !out.contains(&i) {
                    out.push(i);
                }
                continue;
            }
            if !seen.insert(v) {
                continue;
            }
            let Some(d) = v.defining_op() else {
                continue;
            };
            for oi in 0..d.deref(ctx).get_num_operands() {
                work.push(d.deref(ctx).get_operand(ctx, oi));
            }
        }
    }
    out
}

fn call_counts(ctx: &Context, st: &State) -> FxHashMap<String, usize> {
    let mut n: FxHashMap<String, usize> = FxHashMap::default();
    for (sym, f) in &st.funcs {
        if !has_body(ctx, f.op) || st.dead_fns.contains(sym) {
            continue;
        }
        for b in blocks_iter(ctx, f.op) {
            for op in b.deref(ctx).iter(ctx) {
                if let Some(c) = direct_callee(ctx, st, op) {
                    if let Some(n) = n.get_mut(c) {
                        *n += 1;
                    } else {
                        n.insert(c.clone(), 1);
                    }
                }
            }
        }
    }
    n
}

/// Callers among *optimizable* bodies: stripped (`dead_fns`) and emit-only
/// (`dead_unopt`) bodies don't count — a dead caller's call shouldn't keep
/// its callee in the optimization pipeline (the callee still emits, so
/// the emit-only call always links).
fn live_counts(ctx: &Context, st: &State) -> FxHashMap<String, usize> {
    let mut n: FxHashMap<String, usize> = FxHashMap::default();
    for (sym, f) in &st.funcs {
        if !has_body(ctx, f.op)
            || st.dead_fns.contains(sym)
            || st.dead_unopt.contains(sym)
        {
            continue;
        }
        for b in blocks_iter(ctx, f.op) {
            for op in b.deref(ctx).iter(ctx) {
                if let Some(c) = direct_callee(ctx, st, op) {
                    if let Some(n) = n.get_mut(c) {
                        *n += 1;
                    } else {
                        n.insert(c.clone(), 1);
                    }
                }
            }
        }
    }
    n
}

/// Callee -> callsite-owner syms adjacency plus the `single`-inline inputs,
/// built once and kept exact across the runs that share it: inlining
/// `caller -> callee` removes one entry from `callers_of[callee]` and adds
/// `caller` to every callee the inlined body brought with it (`taken` is a
/// `st.consts` fact — a body can't introduce a new use of a symbol it
/// didn't already reference, so it needs no maintenance here).
pub struct Adj {
    /// One entry per direct-call site (a caller holding two sites to the
    /// same callee appears twice, like `call_counts`).
    pub callers_of: FxHashMap<String, Vec<String>>,
    /// Symbols whose address is referenced outside calls.
    taken: FxHashSet<String>,
    /// `PLIRON_INLINE_XCGU_SOLO=1` (default off): how many of
    /// `callers_of[c]`'s entries are cross-CGU copies (`xcgu_made`),
    /// which `callers` leaves out. A copy is speculative: it is inlined
    /// somewhere (its calls then count in that caller, `Adj::inlined`),
    /// dies, or goes back to its home definition (`home_copies`). Counted,
    /// it takes the single-caller inline and the `fanin` room from the
    /// CGU's own functions: regex with `PLIRON_XCGU_SIZE=100` copied
    /// `HashMap<State, u32>::insert` into the CGU of `Fsm::cached_state`;
    /// `hash_one` had two callers there, was not inlined into
    /// `HashMap::get` and `StateMap::get_ptr` called it, and
    /// `drop_glue::<State>` went from 2 callers to 19 and hit `fanin`.
    /// `callers_of` itself stays exact (`PLIRON_DEADFREE` erases a body
    /// only when it is empty).
    solo: Option<FxHashMap<String, usize>>,
    /// `callers_of[c]` as distinct callers with their site counts, kept in
    /// step with it: `caller_fns` is asked at every candidate site, and
    /// counting distinct entries of the vector there was quadratic in a
    /// callee's sites (drop glue with thousands of them).
    distinct: FxHashMap<String, FxHashMap<String, u32>>,
}

impl Adj {
    fn build(ctx: &Context, st: &State) -> Self {
        let mut callers_of: FxHashMap<String, Vec<String>> = FxHashMap::default();
        for (sym, f) in &st.funcs {
            if !has_body(ctx, f.op)
                || st.dead_fns.contains(sym)
                || st.dead_unopt.contains(sym)
            {
                continue;
            }
            for b in blocks_iter(ctx, f.op) {
                for op in b.deref(ctx).iter(ctx) {
                    if let Some(c) = direct_callee(ctx, st, op) {
                        callers_of.entry(c.clone()).or_default().push(sym.clone());
                    }
                }
            }
        }
        let solo = crate::env_is("PLIRON_INLINE_XCGU_SOLO", "1").then(|| {
            let mut m: FxHashMap<String, usize> = FxHashMap::default();
            for (c, v) in &callers_of {
                let k = v.iter().filter(|x| st.xcgu_made.contains(x.as_str())).count();
                if k > 0 {
                    m.insert(c.clone(), k);
                }
            }
            m
        });
        let mut distinct: FxHashMap<String, FxHashMap<String, u32>> = FxHashMap::default();
        for (c, v) in &callers_of {
            let m = distinct.entry(c.clone()).or_default();
            for x in v {
                *m.entry(x.clone()).or_default() += 1;
            }
        }
        Adj {
            callers_of,
            taken: crate::address_taken(ctx, st),
            solo,
            distinct,
        }
    }

    /// Callers of `c` that count for the single-caller and `fanin` rules:
    /// every call site, less those in cross-CGU copies under `solo`.
    pub fn callers(&self, c: &str) -> Option<usize> {
        let v = self.callers_of.get(c)?;
        let k = self.solo.as_ref().and_then(|m| m.get(c)).copied().unwrap_or(0);
        Some(v.len().saturating_sub(k))
    }

    /// Distinct caller functions of `c` for small mode's warm-loop waiver.
    /// Fixed-size constructor closures often have several sites in one hot
    /// caller; the caller cap bounds that local paste, while sharing across
    /// caller functions is the module-wide fan-in the waiver must price.
    pub fn caller_fns(&self, c: &str) -> Option<usize> {
        // Cross-CGU copies count even when `solo` discounts them from the
        // site count: `solo` records a number of sites, not which distinct
        // copy functions own them, and overcounting is the safe side here.
        self.callers_of.get(c)?;
        Some(self.distinct.get(c).map_or(0, |m| m.len()))
    }

    /// Remove one `caller` site from `callers_of[c]` (the first entry, as
    /// before); whether one was there.
    fn remove_site(&mut self, c: &str, caller: &str) -> bool {
        let Some(v) = self.callers_of.get_mut(c) else { return false };
        let Some(p) = v.iter().position(|x| x == caller) else { return false };
        v.swap_remove(p);
        if let Some(m) = self.distinct.get_mut(c)
            && let Some(n) = m.get_mut(caller)
        {
            *n -= 1;
            if *n == 0 {
                m.remove(caller);
            }
        }
        true
    }

    /// Add one `caller` site to `callers_of[c]`.
    fn add_site(&mut self, c: &str, caller: &str) {
        match self.callers_of.get_mut(c) {
            Some(v) => v.push(caller.to_string()),
            None => {
                self.callers_of.insert(c.to_string(), vec![caller.to_string()]);
            }
        }
        *self.distinct.entry(c.to_string()).or_default().entry(caller.to_string()).or_default() += 1;
    }

    /// Bookkeeping for `solo`: `caller`'s entry under `c` was added (`add`)
    /// or removed.
    fn solo_note(&mut self, st: &State, caller: &str, c: &str, add: bool) {
        if let Some(m) = self.solo.as_mut()
            && st.xcgu_made.contains(caller)
        {
            let e = m.entry(c.to_string()).or_default();
            *e = if add { *e + 1 } else { e.saturating_sub(1) };
        }
    }

    /// `call` (`sym -> cs`) was inlined: the site is gone, and `cs`'s own
    /// calls now live in `sym` (its out-of-line copy still exists — its
    /// calls stay). `call_ops` is `cs`'s recorded call ops
    /// (`CalleeTags::call_ops`) — one entry per op `direct_callee` can
    /// resolve, in body order, preserving per-site multiplicity.
    fn inlined(
        &mut self,
        ctx: &Context,
        st: &State,
        sym: &str,
        cs: &str,
        call_ops: &[(Ptr<BasicBlock>, Ptr<Operation>)],
    ) {
        if self.remove_site(cs, sym) {
            self.solo_note(st, sym, cs, false);
        }
        for &(_, op) in call_ops {
            let Some(m) = direct_callee(ctx, st, op) else {
                continue;
            };
            self.solo_note(st, sym, m, true);
            self.add_site(m, sym);
        }
    }
}

/// `PLIRON_INLINE_XCGU_LATE=1`: the cross-CGU copies the first round left
/// alone that something still calls, for the second round.
pub fn late_copies(ctx: &Context, st: &State, adj: &Option<Adj>) -> FxHashSet<String> {
    if !crate::env_is("PLIRON_INLINE_XCGU_LATE", "1") {
        return FxHashSet::default();
    }
    st.xcgu_made
        .iter()
        .filter(|s| {
            st.funcs.get(s.as_str()).is_some_and(|f| has_body(ctx, f.op))
                && !st.dead_fns.contains(s.as_str())
                && !st.dead_unopt.contains(s.as_str())
                && adj
                    .as_ref()
                    .is_none_or(|a| a.taken.contains(s.as_str()) || a.callers_of.get(s.as_str()).is_some_and(|v| !v.is_empty()))
        })
        .cloned()
        .collect()
}

/// `PLIRON_INLINE_CARRY`: a full `run`'s per-callee memos, handed to the
/// touched-callers `run` that follows it directly (`inline2`; no IR pass
/// may run between the two). The memos read only the callee's own body and
/// its per-op/per-value side tables (plus `cold` of the functions it
/// calls, which inlining never changes), so an entry stays exact while its
/// function's body does. Each memo keeps the in-run invalidation it already
/// has, and an entry is carried only where that rule makes it exact:
/// - `tagcache`, `refsetups`: dropped for a caller at its fixpoint end,
///   whatever happened, so whatever is left at the end of the full run was
///   computed from the final body; carried for every live function.
/// - the twopass/lean/specref memos: dropped at the fixpoint end of a
///   caller that received code (`PLIRON_INLINE_TWOPASS_INVAL`); carried
///   for every live function under it, else only for unchanged ones.
/// - `infos`: `add_info!` overwrites a caller's entry at its fixpoint end
///   (bottom-up), from the body *before* `clean_fn`; so a caller that took
///   code is carried only when the cleanup erased nothing (`stale_info`).
///   The receiving run takes the entries of the callers it processes only
///   bottom-up (where it overwrites them the same way), and `carried_info`
///   keeps `caller_shape_checked` what it would have been without them.
/// - `spec_cache`: never invalidated in a run (a later query reads what
///   the first one saw), so carried only for unchanged functions and taken
///   only for those the receiving run does not process.
/// "Live": still bodied and not freed (moved and erased callees are not).
/// Every `run` takes `st.inline_carry`, so any other run discards it.
#[derive(Default)]
pub struct InlineCarry {
    params: u64,
    infos: FxHashMap<String, Option<CInfo>>,
    tagcache: FxHashMap<Ptr<Operation>, CalleeTags>,
    refsetups: FxHashMap<(Ptr<Operation>, bool), crate::inline_cost::RefSetup>,
    spec_cache: FxHashMap<String, FxHashMap<Vec<Option<u128>>, crate::inline_cost::SpecCost>>,
    specref_cache: FxHashMap<
        String,
        FxHashMap<Vec<Option<u128>>, FxHashMap<Vec<crate::inline_cost::RefConst>, crate::inline_cost::SpecCost>>,
    >,
    specref_lean_cache:
        FxHashMap<String, FxHashMap<Vec<Option<u128>>, FxHashMap<Vec<crate::inline_cost::RefConst>, usize>>>,
    lean_memo: FxHashMap<String, crate::inline_cost::SpecCost>,
    lean_over: FxHashMap<String, (usize, usize)>,
    twopass_memo: FxHashMap<String, crate::inline_cost::SpecCost>,
    twopass_spec_cache: FxHashMap<String, FxHashMap<Vec<Option<u128>>, crate::inline_cost::SpecCost>>,
}

/// What a `run` changed, for driving the next round's caller filter.
#[derive(Default)]
pub struct Delta {
    /// Callers that received inlined code.
    pub callers: FxHashSet<String>,
    /// Callees that lost a callsite — their remaining callers may now see
    /// the single-callsite free inline.
    pub callees: FxHashSet<String>,
}

/// Marks local fns that nothing references any more (typically fully inlined)
/// so lowering skips them. Iterates because a dead fn's calls don't count.
/// `PLIRON_DEADFN=0` disables it.
// r[impl iropt.inline.dead]
pub fn dead_fns(ctx: &Context, st: &mut State) {
    let taken = crate::address_taken(ctx, st);
    loop {
        let counts = call_counts(ctx, st);
        let dead: Vec<String> = st
            .funcs
            .iter()
            .filter(|(n, f)| {
                f.linkage == Linkage::Local
                    && has_body(ctx, f.op)
                    && !st.dead_fns.contains(n.as_str())
                    && (st.xcgufn_kill || !st.xcgu_copies.contains(n.as_str()))
                    && !taken.contains(n.as_str())
                    && !counts.contains_key(n.as_str())
            })
            .map(|(n, _)| n.clone())
            .collect();
        if dead.is_empty() {
            break;
        }
        st.dead_fns.extend(dead);
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "deadfn {}: {} of {} fns not lowered",
                st.cgu,
                st.dead_fns.len(),
                st.funcs.len()
            )
        };
    }
    // Protected (`xcgu_copies`) fns that trip the same dead test get a
    // cheaper sentence than stripping: `dead_unopt` emits them through
    // only the `Gate::Always` correctness lowerings. They stay "live"
    // for `call_counts` — an invisible caller still links and runs a
    // correct (unoptimized) body, and their own callees keep counting.
    mark_dead_unopt(ctx, st);
}

/// `PLIRON_XCGU_HOME=1`: a cross-CGU copy that inlining left called (or
/// address-taken) becomes a declaration of its home definition again. Its
/// callers then reach the home body, which was optimized with its own
/// callees in reach; the copy is usually worse. blind-sig: with bigger
/// copies (`PLIRON_XCGU_SIZE=100`) `SmallVec::extend` was copied into every
/// CGU, too big to inline anywhere, and each copy called `reserve`,
/// `size_hint` and the `Cloned` fold out of line (no bodies here), where
/// the home copy has them inlined. Runs right after inlining, before any
/// pass that relies on seeing every caller of a `Local` fn (spec, sret2reg,
/// deadarg, the internal call ABI). Returns the copies converted.
// r[impl par.xcgu.home]
pub fn home_copies(ctx: &mut Context, st: &mut State) -> usize {
    if st.xcgu_home.is_empty() {
        return 0;
    }
    // A callerless copy converts too: refs `direct_callee`/`address_taken`
    // can't see (copy-to-copy calls are the known gap) bind to the
    // same-named hidden-external home def either way, so erasing is never
    // a link risk under `home_linkable` — and it stops an unreferenced
    // local body being emitted for nothing.
    //
    // Except a copy a global's init data names (a vtable slot, a fn
    // table): `constload` later folds a `load` of that global to a `Sym`
    // operand and `devirt` aims a brand-new call at it. Keeping the copy
    // local preserves that late devirt-inline opportunity; converting it
    // is still link-correct because the hidden home definition remains,
    // but the call can no longer inline locally. `PLIRON_XCGU_HOME_DATA=1`
    // (opt-in) chooses the size win: regex-syntax's repeated Debug/fmt
    // monomorphs were exactly these data-held copies (2026-12-06:
    // 362,012 -> 349,820 text bytes, duplicate fmt bodies bound to their
    // elected owners). `addressof` uses in code already resolve through
    // `indirect_callee` today, so only data-held `Sym` consts can produce
    // such late callers.
    let mut data: FxHashSet<Value> = st.globals.values().filter_map(|g| g.init).collect();
    for c in st.consts.values_unordered() {
        if let ConstVal::Agg(vs) = c {
            data.extend(vs.iter().copied());
        }
    }
    let data_taken: FxHashSet<&String> = st
        .consts
        .iter()
        .filter_map(|(v, c)| match c {
            ConstVal::Sym { sym, .. } if data.contains(&v) => Some(sym),
            _ => None,
        })
        .collect();
    let back: Vec<(String, Ptr<Operation>)> = st
        .xcgu_home
        .iter()
        .filter_map(|n| {
            let f = st.funcs.get(n.as_str())?;
            (f.linkage == Linkage::Local
                && has_body(ctx, f.op)
                && !st.dead_fns.contains(n.as_str())
                && (!data_taken.contains(n) || crate::env_is("PLIRON_XCGU_HOME_DATA", "1")))
            .then(|| (n.clone(), f.op))
        })
        .collect();
    for (n, op) in &back {
        erase_body(ctx, *op);
        if let Some(f) = st.funcs.get_mut(n.as_str()) {
            f.linkage = Linkage::Import;
        }
    }
    if !back.is_empty() {
        st.purge_dead(ctx);
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        tracing::info!(target: "pliron::stats", "xcgu-home {}: {} copies call home", st.cgu, back.len());
    }
    back.len()
}

/// `PLIRON_XCRATE_BODY=1`: every imported cross-crate body inlining left
/// (or never took) erases back to a bodiless `Import` of its upstream
/// definition — the same teardown `home_copies` gives xcgu copies, but
/// unconditional: the real symbol is always exported by the defining
/// crate (it's already the symbol our callers linked before the
/// import), so no `data_taken` exception is needed for link safety.
/// Runs after the inliner has scored every site; the cost model —
/// not the import — decides where the body lands. An imported fn can
/// never emit a symbol from this CGU.
// r[impl iropt.inline.xcrate]
pub fn xcrate_erased(ctx: &mut Context, st: &mut State) -> usize {
    if st.xcrate_body.is_empty() {
        return 0;
    }
    let mut back = 0;
    for n in st.xcrate_body.iter() {
        let Some(f) = st.funcs.get(n.as_str()) else {
            continue;
        };
        let op = f.op;
        if f.linkage == Linkage::Local && has_body(ctx, op) {
            erase_body(ctx, op);
            back += 1;
        }
        if let Some(f) = st.funcs.get_mut(n.as_str()) {
            f.linkage = Linkage::Import;
        }
    }
    if back > 0 {
        st.purge_dead(ctx);
    }
    // The import is emit-only by construction: assert nothing can emit.
    for n in st.xcrate_body.iter() {
        debug_assert!(!st.funcs.get(n.as_str()).is_some_and(|f| {
            f.linkage == Linkage::Local && has_body(ctx, f.op)
        }));
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        tracing::info!(target: "pliron::stats", "xcrate {}: {} imported bodies erased", st.cgu, back);
    }
    back
}

/// Mark `xcgu_copies` members nothing live references as `dead_unopt`:
/// `Local` + bodied + no `live_counts` caller + not `live`-address-taken,
/// iterated to a fixpoint (a marked caller's calls stop counting).
///
/// The mark only ever costs optimization, never correctness: a marked
/// fn still emits a (raw, `Gate::Always`-lowered) body, so a caller
/// `direct_callee` can't see — or one a later pass newly creates —
/// still links and runs. And the mark can't become stale: a marked fn
/// is untaken, so no `Sym` const of it exists for a later devirt/spec
/// rewrite to aim a new call at.
///
/// Call sites: `dead_fns` (final catch-all) plus, under
/// `PLIRON_EARLYDEAD`, the `iropt_head` entry and the post-devirt
/// point — every `bodied`/`opt_body` pass after that skips the marked
/// bodies entirely.
// r[impl par.xcgu.keep]
pub fn mark_dead_unopt(ctx: &Context, st: &mut State) -> usize {
    if !st.deadunopt_on || st.xcgu_copies.is_empty() {
        return 0;
    }
    let before = st.dead_unopt.len();
    loop {
        let taken = crate::address_taken_ex(ctx, st, true);
        let counts = live_counts(ctx, st);
        let dead: Vec<String> = st
            .funcs
            .iter()
            .filter(|(n, f)| {
                f.linkage == Linkage::Local
                    && has_body(ctx, f.op)
                    && st.xcgu_copies.contains(n.as_str())
                    && !st.dead_fns.contains(n.as_str())
                    && !st.dead_unopt.contains(n.as_str())
                    && !taken.contains(n.as_str())
                    && !counts.contains_key(n.as_str())
            })
            .map(|(n, _)| n.clone())
            .collect();
        if dead.is_empty() {
            break;
        }
        for n in dead {
            st.dead_unopt_ops.insert(st.funcs[&n].op);
            st.dead_unopt.insert(n);
        }
    }
    let marked = st.dead_unopt.len() - before;
    if marked > 0 && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats",
            "deadunopt {}: +{} = {} of {} fns minimal-pipelined",
            st.cgu,
            marked,
            st.dead_unopt.len(),
            st.funcs.len()
        );
    }
    marked
}

/// Unlink and free every block of `f`'s body; returns the op count freed.
/// The `llvm.func` op itself stays, bodiless (a declaration as far as
/// `has_body` goes) — callers must also mark it in `dead_fns` so lowering
/// never declares or emits it.
pub fn erase_body(ctx: &mut Context, f: Ptr<Operation>) -> usize {
    let bs = blocks(ctx, f);
    let n: usize = bs.iter().map(|&b| b.deref(ctx).iter(ctx).count()).sum();
    // Drop every use first: intra-body edges (a loop's back edge is a use
    // of its own header) must all be gone before any block can dealloc.
    for &b in &bs {
        BasicBlock::drop_all_uses(b, ctx);
    }
    for b in bs {
        BasicBlock::erase_dead(b, ctx);
    }
    n
}

/// `PLIRON_DEADFREE=1`: free, not just mark, the `Local` fns nothing
/// references — no direct caller in any remaining body (`call_counts`),
/// address not taken — xcgu copies included (`PLIRON_XCGUFN_KILL`'s
/// rule; the counting blindspot that made it unsafe was fixed in
/// `indirect_callee`, and the historical repro links byte-identical).
/// Iterated: a freed body's calls stop counting. In syn about 43% of the
/// ops a CGU holds at publish were such bodies (mostly xcgu copies
/// inlining had used up), kept until the CGU dropped; freed arena slots
/// are reused by later clones instead of growing the arena.
/// Returns (fns, ops) freed.
// r[impl par.xcgu.deadfree]
pub fn free_dead(ctx: &mut Context, st: &mut State) -> (usize, usize) {
    let (mut fns, mut ops) = (0usize, 0usize);
    loop {
        let taken = crate::address_taken(ctx, st);
        let counts = call_counts(ctx, st);
        let dead: Vec<(String, Ptr<Operation>)> = st
            .funcs
            .iter()
            .filter(|(n, f)| {
                f.linkage == Linkage::Local
                    && has_body(ctx, f.op)
                    && !taken.contains(n.as_str())
                    && !counts.contains_key(n.as_str())
            })
            .map(|(n, f)| (n.clone(), f.op))
            .collect();
        if dead.is_empty() {
            break;
        }
        for (n, op) in dead {
            ops += erase_body(ctx, op);
            fns += 1;
            st.dead_fns.insert(n);
        }
        st.purge_dead(ctx);
    }
    (fns, ops)
}

/// Functions with bodies, callees before callers (cycles broken arbitrarily).
/// `filter` restricts both the roots and which callees the DFS descends
/// into — a restricted run still orders its callees before their callers.
// r[impl iropt.inline.order]
fn post_order(
    ctx: &Context,
    st: &State,
    filter: Option<&FxHashSet<String>>,
    memo: &mut CalleeMemo,
) -> Vec<String> {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut out = Vec::new();
    let roots: Vec<&String> = match filter {
        Some(f) => f.iter().collect(),
        None => st.funcs.keys().collect(),
    };
    for root in roots {
        if !has_body(ctx, st.funcs[root].op)
            || st.dead_fns.contains(root.as_str())
            || st.dead_unopt.contains(root.as_str())
            || !seen.insert(root.clone())
        {
            continue;
        }
        let mut stack = vec![(root.clone(), memo.get(ctx, st, root), 0usize)];
        while let Some((sym, cs, i)) = stack.last_mut() {
            if let Some(c) = cs.get(*i).cloned() {
                *i += 1;
                if filter.is_none_or(|f| f.contains(&c))
                    && has_body(ctx, st.funcs[&c].op)
                    && !st.dead_fns.contains(c.as_str())
                    && seen.insert(c.clone())
                {
                    let cc = memo.get(ctx, st, &c);
                    stack.push((c, cc, 0));
                }
            } else {
                out.push(sym.clone());
                stack.pop();
            }
        }
    }
    out
}

/// `callees` per symbol, for the module scans `run` makes before it inlines
/// anything (self-recursion, SCCs, the bottom-up order): each walked every
/// body and cloned every callee name, three times per run.
#[derive(Default)]
struct CalleeMemo(FxHashMap<String, std::rc::Rc<[String]>>);

impl CalleeMemo {
    fn get(&mut self, ctx: &Context, st: &State, sym: &str) -> std::rc::Rc<[String]> {
        if let Some(v) = self.0.get(sym) {
            return v.clone();
        }
        let v: std::rc::Rc<[String]> = callees(ctx, st, sym).into();
        self.0.insert(sym.to_string(), v.clone());
        v
    }
}

fn callees(ctx: &Context, st: &State, sym: &str) -> Vec<String> {
    blocks_iter(ctx, st.funcs[sym].op)
        .flat_map(|b| b.deref(ctx).iter(ctx))
        .filter_map(|op| direct_callee(ctx, st, op).cloned())
        .filter(|c| st.funcs.contains_key(c))
        .collect()
}

/// `small`: size-sensitive output (wasm, -Copt-level=s/z) keeps the old 40-op limit and no
/// single-caller inlining; rustc.wasm tripled in code size (past V8's 1 GB module cap) without it.
///
/// The cost model (`PLIRON_INLINE_MODEL`, default on; `0` = the fixed
/// thresholds) inlines a callsite when `cost <= threshold`:
///
/// - cost = the callee's op count, plus `CALL_OP_W` per nested call (inlining
///   moves, doesn't remove, them), times `COLD_W` for `#[cold]` callees.
/// - threshold = the `PLIRON_INLINE` base, x10 for `#[inline(always)]` or a
///   local callee with a single callsite (its out-of-line copy then dies),
///   x`PLIRON_INLINE_DEVIRT` when a constant-address actual feeds an
///   indirect-call param, x`PLIRON_INLINE_FOLD` when a constant actual feeds
///   a branch condition, plus `FOLD_USE`/`MEM_USE` per use a constant or
///   local-slot actual resolves, plus `PLIRON_INLINE_LOOP`/4 of the base when
///   the callsite sits in a loop and the callee is leaf-ish (at most
///   `PLIRON_INLINE_LOOPCALLS` warm calls of its own, default 2: calls that
///   can run, not `#[cold]` or noreturn panics (`PLIRON_INLINE_WARMCALLS=0`
///   counts every call); brotli's `EvaluateNode` has 18 calls, one of them
///   warm) — all capped at `MAX_T`x the base. With `PLIRON_INLINE_SHAPE`,
///   the `#[inline]` multiplier is shape-aware: sparse-call leaves and loop
///   sites keep the full hint, while dense warm-call combinators use the
///   smaller LLVM-like band and bounded fold/memory use credit.
/// - `PLIRON_INLINE_GROWTH` (default `GROWTH_MULT`x the base) caps the
///   non-free ops one caller may absorb; `PLIRON_INLINE_CALLER_MAX` still
///   bounds total size. `small` disables every bonus and the budget.
/// `hot` (small mode only): callsites inside a loop get `hot`x the flat
/// `limit` as their threshold — see [`WASM_HOT`]. 0 disables.
///
/// `callers` restricts which callers get (re)scored: the incremental
/// rounds pass the callers previous runs/devirt touched instead of
/// rescanning the whole module. A caller outside the filter can't inline
/// anything anyway — `only` still gates which of its *pre-existing* sites
/// may go. `adj` is the callsite adjacency, reused across back-to-back
/// rounds; pass an empty `Option` to force a rebuild when other passes ran
/// in between. Returns the `Delta` the next round's filter is built from.
// r[impl iropt.inline.model]
// r[impl iropt.inline.budget]
// r[impl iropt.inline.free]
// r[impl iropt.inline.fanin]
// r[impl iropt.inline.hot]
pub fn run(
    ctx: &mut Context,
    st: &mut State,
    mode: Mode,
    only: Option<&FxHashSet<Ptr<Operation>>>,
    always_only: bool,
    callers: Option<&FxHashSet<String>>,
    adj: &mut Option<Adj>,
) -> Delta {
    let _qstats = crate::qstats::begin(
        &st.cgu,
        if always_only {
            "always"
        } else if only.is_some() {
            "sites"
        } else if callers.is_some() {
            "touched"
        } else {
            "full"
        },
    );
    let Mode {
        small,
        small_limit,
        hot,
    } = mode;
    let carry_on = crate::env_is("PLIRON_INLINE_CARRY", "1");
    let carried = st
        .inline_carry
        .take()
        .filter(|_| carry_on && !always_only && only.is_none() && callers.is_some());
    let limit = crate::env_get("PLIRON_INLINE")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if small { small_limit } else { DEFAULT_LIMIT });
    // -O0 still honours `#[inline(always)]` like LLVM's AlwaysInliner: wasm-bindgen
    // needs its describe markers inlined into each monomorphised shim.
    let limit = if always_only { usize::MAX / 16 } else { limit };
    if limit == 0 {
        return Delta::default();
    }
    if always_only && !st.funcs.values().any(|f| f.always_inline && has_body(ctx, f.op)) {
        return Delta::default();
    }
    // Local fns with one direct call site and no address use get 10x the limit:
    // inlining them removes the out-of-line copy (`PLIRON_INLINE_ONCE=0` disables).
    // The mode is `PLIRON_INLINE_ONCE` on every target; unset, small
    // (wasm) mode reads `PLIRON_INLINE_ONCE_WASM`, and the fallback is
    // on (`1`) for native and off for wasm.
    let once_mode = crate::env_get("PLIRON_INLINE_ONCE")
        .or_else(|| if small { crate::env_get("PLIRON_INLINE_ONCE_WASM") } else { None })
        .unwrap_or(if small { "0" } else { "1" });
    let once = !always_only && once_mode != "0";
    // `PLIRON_INLINE_ONCE=2`: the single-caller bonus only for callees
    // without a loop. A loop moved into its caller loses what the callee's
    // signature said about its pointers: hmget's map is a `noalias` param
    // of the kernel closure, and licm hoists its header loads past the
    // loop's stack stores on that fact alone; inlined next to the set-up
    // code the map is an ordinary pointer and the loads stay in the inner
    // loop (wasm kernels hmget +14 points, tokenize +17, sieve +6 with
    // `=1`). Loop-free single-caller bodies carry no such loop.
    let once_noloop = once_mode == "2";
    // `PLIRON_INLINE_ONCE=3`: the bonus for loop-free callees as in `=2`,
    // and for a callee with a loop only into a caller that has no loop
    // and has taken no such callee yet. One loop nest per function: the
    // kernel losses are a hot loop joined to another loop's code
    // (hmget's lookup loop to the map's set-up loop, tokenize's `next`
    // to its counting loop, sieve's fill to its sieve loop), while the
    // dsa gains of `=1` over `=2` (pages 3 points, `vm_collections` 8)
    // come from `from_iter`-style bodies moved into straight-line
    // callers.
    // Measured (wasm kernels): tokenize and sieve keep their numbers,
    // hashmap and sortw gain 2-3 points, hmget still goes +5.6% -> +19%:
    // `hmget::setup` moves into the loop-free `k_hmget`, where the map
    // is a local that escapes to calls instead of a `noalias` out
    // parameter.
    let once_oneloop = once_mode == "3";
    // `PLIRON_INLINE_ONCE=4` (opt-in): like `=3`, but a loop-free call
    // site may absorb any number of looped single-caller callees. The bar
    // is the site, not the whole caller: construction bodies such as
    // `ResolvedAdt::new` run several looped iterator closures in sequence,
    // while the kernel regression shape is a hot closure called inside the
    // benchmarking loop. Merging sequential loops is the LLVM shape; moving
    // a loop into a loop is not.
    // `=5` narrows that waiver to large call-dense glue: at least 800 ops,
    // three warm calls, and one warm call per hundred warm ops. Iterator
    // adapter bodies clear that bar; allocator and arithmetic loops do not
    // (dlmalloc `sys_alloc`: 2 warm calls in 1,103 warm ops), and small
    // control loops keep mode 3's one-loop bar.
    let once_manyloops = once_mode == "4" || once_mode == "5";
    let once_calldense = once_mode == "5";
    // `PLIRON_INLINE_ONCE_DEVIRT=1` (opt-in): modes 3-5 still take a
    // single-caller callee with a loop into a caller with loops when the
    // site devirtualizes it: a constant function address (a vtable) reaches
    // a param that feeds the callee's indirect call target, and the site is
    // outside the caller's loops. hashbrown's `reserve_rehash` calls
    // `rehash_in_place(&dyn Fn)` with its `make_hasher` closure: out of
    // line the closure lives in the caller's frame (its address escapes to
    // the call), the resize loop next to it re-reads the `RandomState`
    // keys through two slots for every element and recomputes the
    // key-only start of SipHash. Inlined, the callback is a direct call,
    // the closure is SROA'd, and the frozen `&RandomState` loads hoist
    // (LLVM inlines it: one caller in the CGU). The body dies, so the
    // module shrinks.
    let once_devirt = TEST_ONCE_DEVIRT
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_ONCE_DEVIRT", "1"));
    // `PLIRON_INLINE_FANIN=<m>` (0 = off; default 8 via DEFAULT_VALUES):
    // a callee is inlined at a plain site only while `its size x its
    // remaining call sites <= m x the site's threshold` — a fat helper
    // called from everywhere stays one out-of-line body (syn's
    // `drop_glue<Vec<Attribute>>`). Sites in loops, `#[inline(always)]`
    // and single-site callees are exempt. Skipped in `small`/wasm mode:
    // keeping helpers out of line there grew regex-wasm CODE
    // (440→489 KiB with FANIN=8); the waffle inliner re-duplicates them.
    let fanin: usize = if always_only || small {
        0
    } else {
        crate::env_get("PLIRON_INLINE_FANIN")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    // `PLIRON_INLINE_HOTWARM=<m>` (default 2, `=0` off): small mode's
    // loop-site bonus may treat a numeric callee as leaf-ish when its warm
    // calls are leaf-ish, its warm body fits the loop bonus, and its size times the
    // number of distinct caller functions stays within `m` times the base
    // threshold.
    // rapier2d's fixed-matrix `wrap_mut` closure is 847 ops with 13 cold
    // panic calls but zero warm calls; a bounded warm fan-in waiver inlines
    // it into the `array::from_fn` loops while broadly shared numeric glue
    // stays out of line.
    let hot_warm: usize = crate::env_get("PLIRON_INLINE_HOTWARM")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // `PLIRON_INLINE_WASM_LEAF=1` (wasm -O; default off): raise the cold
    // threshold and exempt from `loopy` when a callee has zero warm calls
    // (only cold/panic callees), fits within `PLIRON_INLINE_WASM_LEAF_MAX`
    // (default 320), and is called from at most
    // `PLIRON_INLINE_WASM_LEAF_CALLERS` distinct functions (default 3; 0 =
    // unbounded). On `bench/wasm`, `dragon::div_2pow10` (n=188, 1 caller),
    // `Big32x40::add` (n=299, 2 callers), and `Big32x40::mul_pow2` (n=159,
    // 3 callers) all have loops but zero warm calls; capping distinct callers
    // avoids duplicating `dlmalloc::{insert,unlink}_large_chunk` (5-6 callers).
    let wasm_leaf = small && hot > 1 && crate::env_is("PLIRON_INLINE_WASM_LEAF", "1");
    let wasm_leaf_max: usize = crate::env_get("PLIRON_INLINE_WASM_LEAF_MAX")
        .and_then(|s| s.parse().ok())
        .unwrap_or(320);
    let wasm_leaf_callers: usize = crate::env_get("PLIRON_INLINE_WASM_LEAF_CALLERS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    // `PLIRON_INLINE_CLEAN=1`: DCE + block merge on each caller once its
    // inlining is done, before it is cloned into its own callers.
    let pure = (!always_only && crate::env_is("PLIRON_INLINE_CLEAN", "1"))
        .then(crate::cleanup::Pure::new);
    let mut cleaned = crate::cleanup::Cleaned::default();
    // `PLIRON_INLINE_PAIR=<k>` (0 = off): a callee reachable from at
    // most `k` calling functions gets `pair_mul`x its callsite limit —
    // when every remaining site inlines, the out-of-line body dies, so
    // the net module delta is about one body (LLVM's last-call-to-
    // static bonus generalized to the last few sites; brotli's
    // `alloc_if<ZopfliNode>`, 2 callers, cost 596 vs 320, and
    // pulldown-cmark's `scalar_iterate_special_bytes`, 2 callers, cost
    // 5704 vs single-site 3840 — both inlined by LLVM). The bonus
    // multiplies whatever the callsite earned (flat, single-site or
    // loop), so a warm big body can only win on top of an existing
    // bonus. Address-taken/`#[cold]` callees are excluded; `fanin`
    // still bounds the total growth. Opt-in: +3.9% regex-syntax .text
    // at k=2 for ~5% pulldown-cmark runtime — kept as a knob, not
    // default.
    let pair: usize = if small {
        0
    } else {
        crate::env_get("PLIRON_INLINE_PAIR")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let pair_mul: usize = 2;
    if once || callers.is_some() || st.deadfree || fanin > 0 || hot_warm > 0 || pair > 0 || wasm_leaf {
        adj.get_or_insert_with(|| Adj::build(ctx, st));
    }
    let single: FxHashSet<String> = if once {
        let adj = adj.as_ref().unwrap();
        st.funcs
            .iter()
            .filter(|(n, f)| {
                f.linkage == Linkage::Local
                    && !adj.taken.contains(n.as_str())
                    && adj.callers(n.as_str()) == Some(1)
            })
            .map(|(n, _)| n.clone())
            .collect()
    } else {
        FxHashSet::default()
    };
    // PLIRON_INLINE_BU=0: one flat round, non-invoke sites only (the old heuristic).
    let bottom_up = crate::pass_enabled("PLIRON_INLINE_BU");
    let simp_late = crate::env_is("PLIRON_INLINE_SIMP", "2");
    // `=3`: only loop-free callers (a looping body that measures smaller
    // gets inlined into its callers: serde's escape loop into
    // `serialize_field`, +8% json).
    let simp_noloop = crate::env_is("PLIRON_INLINE_SIMP", "3");
    let mut simp = (bottom_up && (crate::env_is("PLIRON_INLINE_SIMP", "1") || simp_late || simp_noloop))
        .then(|| (crate::cleanup::Pure::new(), crate::constload::ImageCache::default()));
    let mut simp_n = 0usize;
    // EH-invoke inlining grows code ~14% (regex-syntax), so size-sensitive output skips it.
    let eh_invoke = crate::env_get("PLIRON_INLINE_EH_INVOKE").map_or(!small, |v| v != "0");
    // `PLIRON_INLINE_EHCATCH` (default on for an aarch64 build since
    // 2026-12-23 as `PLIRON_INLINE_EHCATCH_A64`, `=0` off, `=1` on any
    // target but wasm): callees with landing pads also go into an invoke
    // whose pad catches (`catch_unwind`'s `do_call`, every poll closure of
    // an async runtime). LLVM's inliner appends the site's catch clauses to
    // each inlined `landingpad` and turns `resume` into a branch to the
    // site's pad; here the catch is a flag on each invoke, so the clone's
    // invokes inherit it. Not on wasm (emulated EH, unmeasured).
    let eh_catch = !st.target.is_wasm()
        && crate::env_get("PLIRON_INLINE_EHCATCH").map_or(
            st.target.is_aarch64() && crate::env_is("PLIRON_INLINE_EHCATCH_A64", "1"),
            |v| v == "1",
        );
    let cap: usize = TEST_CALLER_MAX
        .with(|c| c.get())
        .or_else(|| crate::env_get("PLIRON_INLINE_CALLER_MAX").and_then(|s| s.parse().ok()))
        .unwrap_or(20_000);
    // `PLIRON_INLINE_ALWAYS_TF=1` (opt-in): exempt `#[inline(always)]`
    // `#[target_feature]` leaf wrappers (e.g. `core_arch` `_mm256_*`) and
    // `#[inline(always)]` non-feature wrappers that were blocked from
    // inlining them earlier in bottom-up `ALWAYS_ONLY` (`blake3::avx2::round`)
    // from the raw-op `PLIRON_INLINE_CALLER_MAX` cap up to 16x, and charge
    // each accepted leaf wrapper as 1 op instead of its pre-SROA scaffolding.
    // Never weakens `tf::inline_ok`.
    let always_tf = TEST_ALWAYS_TF
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_ALWAYS_TF", "1"));
    // Callees up to `bonus`x the limit whose indirect call target comes from a
    // parameter are inlined where that argument is a constant address
    // (`PLIRON_INLINE_DEVIRT=<x>`; e.g. hashbrown's `find_or_find_insert_index_inner`
    // taking `&mut dyn FnMut`).
    let bonus: usize = crate::env_get("PLIRON_INLINE_DEVIRT")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if small { 0 } else { 4 });
    // Similarly, callees up to `fold`x the limit whose param reaches a branch
    // condition are inlined where that argument is a scalar constant, which
    // folds the branch in the clone (`PLIRON_INLINE_FOLD=<x>`).
    let fold: usize = crate::env_get("PLIRON_INLINE_FOLD")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if small { 0 } else { 2 });
    // `#[inline]` callees get up to `hint`x the limit (`PLIRON_INLINE_HINT`):
    // rustc's hint means "small or hot leaf" — std's `hash_one`/iterator
    // adapters sit just over the base limit but must inline to match LLVM.
    let hint: usize = crate::env_get("PLIRON_INLINE_HINT")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if small { 0 } else { 4 });
    // `PLIRON_INLINE_SHAPE` (default on; `=0` off): shape-aware `#[inline]`
    // hint multipliers and bounded FOLD_USE/MEM_USE credits.
    // The two `=0` sub-switches bisect the hint and use-credit halves.
    let shape = crate::env_is("PLIRON_INLINE_SHAPE", "1");
    let shape_hint = shape && !crate::env_is("PLIRON_INLINE_SHAPEHINT", "0");
    let shape_cap = shape && !crate::env_is("PLIRON_INLINE_SHAPECAP", "0");
    // `PLIRON_INLINE_SWITCHSHAPE` (default on; `=0` off): prevents bottom-up
    // self-blinding on large-enum `derive(Clone)` bodies (`Token::clone` <-
    // `CowRcStr::clone`). Two halves: (1) `param_uses` takes `max` instead of
    // `sum` across mutually-exclusive `SwitchOp` arms; (2) `combinator_shape`
    // is sticky across the CGU's inlining passes (`st.comb_shape`, recorded
    // before a caller absorbs callees), so dropping `nwarm` to 0 cannot lift
    // `shape_hint` / `shape_cap`.
    let switchshape = crate::env_is("PLIRON_INLINE_SWITCHSHAPE", "1");
    let noopcall = crate::env_is("PLIRON_INLINE_NOOPCALL", "1");
    let trampoline = crate::env_is("PLIRON_INLINE_TRAMPOLINE", "1");
    if trampoline {
        adj.get_or_insert_with(|| Adj::build(ctx, st));
    }
    let mut comb_shape = if switchshape {
        std::mem::take(&mut st.comb_shape)
    } else {
        FxHashMap::default()
    };
    // Cap how many sites may inline one callee per run — a fat helper
    // cloned into every caller duplicates its body module-wide
    // (`PLIRON_INLINE_MAXDUP`; 0 = unbounded). `#[inline(always)]`
    // bypasses: it's a semantic requirement.
    let maxdup: usize = crate::env_get("PLIRON_INLINE_MAXDUP")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut dup: FxHashMap<String, usize> = FxHashMap::default();
    // `PLIRON_INLINE_LOOPY=<n>` (small mode; default 100 on wasm -O, 0 on
    // -Os/-Oz or explicit `=0`): a callee over `n` ops with loops of its own,
    // called outside every caller loop, stays out of line unless free. Its
    // loops amortize the call; each inlined copy only adds code (`mul_pow10`
    // took five 414-op `mul_digits` copies under the flat `WASM_LIMIT`).
    let loopy_min: usize = crate::env_get("PLIRON_INLINE_LOOPY")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if small && hot > 1 { 100 } else { 0 });
    // `PLIRON_INLINE_LOOPY_NATIVE=1` (opt-in): the same rule outside small
    // mode. A looping callee pasted into a non-loop site moves its loop
    // into a bigger frame (serde's escape loop in `serialize_field`, regex's
    // `follow_epsilons` in `next_state`) and saves only the one call.
    let loopy_native = crate::env_is("PLIRON_INLINE_LOOPY_NATIVE", "1");
    // `PLIRON_INLINE_LOOPYHINT=1` (opt-in): `loopy` also refuses
    // `#[inline]` callees — see the gate.
    let loopy_hint = crate::env_is("PLIRON_INLINE_LOOPYHINT", "0");
    let mut has_loop: FxHashMap<String, bool> = FxHashMap::default();
    // The profitability model (`PLIRON_INLINE_MODEL=0` gives the fixed
    // thresholds). `small` stays on the legacy rules: wasm/-Os/-Oz must not
    // grow code on heuristics tuned for speed.
    let model = crate::pass_enabled("PLIRON_INLINE_MODEL") && !small;
    // `PLIRON_INLINE_LOOPCALLS=<n>` (default 4): the in-loop bonus only
    // for callees with at most `n` calls of their own — small mode's
    // leaf-ish rule. A callee that carries many calls just moves them into
    // the loop: parser loops (`while input.peek(..)`) took 25-call drop
    // glues at 3x the base threshold. syn CPU -65%, kernels neutral.
    // Default 2 since 11-03, counting warm calls only (`PLIRON_INLINE_WARMCALLS`
    // below); it was 4 against all calls, which bounds-check panics inflate.
    let loop_calls: usize = crate::env_get("PLIRON_INLINE_LOOPCALLS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    // `PLIRON_INLINE_WARMCALLS`: `0` counts every call, so the bonus only
    // rescues leaf-ish bodies — a callee carrying panic calls it never
    // executes still moves those into the loop (regex-syntax's parser
    // loops inlined `bump`/`char`, 9 and 6 calls each: −9% parse_only,
    // −5% .text). `1` gates on the warm calls only; `2` keeps that gate and
    // instead prices the callee by its warm ops and warm calls (see
    // `CInfo::nwarm_ops`): a documented negative (regex +2%, binary +4%).
    let warm_mode: u8 = crate::env_get("PLIRON_INLINE_WARMCALLS").and_then(|v| v.parse().ok()).unwrap_or(3);
    let warm_gate = warm_mode == 1;
    let warm_cost = warm_mode == 2;
    // `3` (the default) keeps the all-calls gate but also lets a
    // warm-call-sparse call-carrier earn the loop bonus when its warm
    // body alone fits the loop-bonus budget `limit + limit*LOOP/4` and
    // it passes the `fanin` growth bound: brotli's
    // `EvaluateNode` (18 calls, 1 warm — the rest are `panic_bounds_check`
    // scaffolding — 297 warm ops, 3 callers, all in the zopfli node loop;
    // LLVM inlines it) gets the bonus, while regex's `bump`/`char`
    // (61–132 callers — the d21d9da growth regression) stay out on
    // fanin. The warm calls are what run each iteration, so the warm
    // body may spend the bonus the site earns — the base-limit bound
    // this replaced kept num-bigint-dig's `mac_digit` (352 warm ops,
    // LLVM-inlined into its multiply loops) and `sub2`/`div_rem_digit`
    // calls at ~200-330 machine instructions; with it they were calls
    // inside their loops (blind-sig x1.019 -> x1.015, 2026-11-27; fanin
    // still bounds the total growth across the callee's remaining
    // sites).
    let warm_fanin = warm_mode == 3;
    // `PLIRON_INLINE_LOOP` = bonus in limit/4 units.
    // A callsite in a loop pays the call+prologue cost
    // every iteration, so a fatter callee is worth it
    // (hashbrown's `hash_one`: SipHash inlined into the
    // probe loop wins ~30% on `HashMap::get`).
    let lb: usize = crate::env_get("PLIRON_INLINE_LOOP")
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    // `PLIRON_INLINE_CALLW`: per-nested-call cost weight (`CALL_OP_W`).
    let call_w: usize = crate::env_get("PLIRON_INLINE_CALLW")
        .and_then(|s| s.parse().ok())
        .unwrap_or(CALL_OP_W);
    // `PLIRON_INLINE_HIST=0` lets a site cloned out of an inlined body
    // inline a callee already on its clone chain (`State::inline_hist`).
    let hist = crate::pass_enabled("PLIRON_INLINE_HIST");
    // `PLIRON_INLINE_SCC` (`=0` disables): a site cloned out of an inlined body may not
    // inline a callee in its caller's own (nontrivial) call-graph SCC —
    // LLVM's CGSCC rule for edges inlining created inside an SCC. Original
    // sites still inline one level; re-entering the recursion stops.
    let recstack = crate::env_is("PLIRON_INLINE_RECSTACK", "1");
    // `PLIRON_INLINE_RECSELF=1` (opt-in): the single-caller bonus may also
    // fire into a *self*-recursive caller — a one-function loop like
    // regex's `Compiler::fill` (its Hole::Many arm calls itself) taking
    // `MaybeInst::fill`, cost 1,686 against the flat 320, ~10.6k calls a
    // run at ~40 instructions of call overhead each that LLVM inlines
    // away. The multi-function-SCC clause of `recstack` still applies: a
    // callee pasted into one member of a mutual cycle still stacks its
    // frame at every level (`inlinerec`).
    let recself = crate::env_is("PLIRON_INLINE_RECSELF", "1");
    let once1 = crate::env_is("PLIRON_INLINE_ONCE1", "1");
    // `PLIRON_INLINE_SINGLE_LIVE=1` (opt-in): require `adj.callers(cs) == Some(1)`
    // live at decision time, not only in the run-start `single` snapshot. Earlier
    // inlines clone calls into new callers, so a stale `single` callee no longer
    // dies on inline (e.g. serde-json `ValueVisitor::deserialize_any` under G640:
    // `single=true` with `callers=4`, slipping under `loopeng` and pasting
    // 1,332 + 1,605 ops of `callers=2..4` callees with zero `grown` charge).
    let single_live = crate::env_is("PLIRON_INLINE_SINGLE_LIVE", "1");
    let scc_limit = crate::env_is("PLIRON_INLINE_SCCLIMIT", "1");
    // `PLIRON_INLINE_SMALLSCC=1` (small mode only): no inlining at all
    // along a call-graph cycle — a callee in the caller's own SCC (or a
    // self-recursive caller) stays a call. On wasm the flat 512-op
    // limit lets each member of a recursive drop-glue mesh (`Ast::drop`
    // -> `drop_glue<Vec<Ast>>` -> `Vec::drop` -> `drop_glue<Ast>` ...)
    // take one full level of the whole mesh: regex-syntax's `Ast::drop`
    // 7,240 B against LLVM's 1,275. The original-site-one-level rule
    // (`PLIRON_INLINE_SCC`) is what LLVM does for speed; size-sensitive
    // output can't afford it.
    let smallscc = small && crate::env_is("PLIRON_INLINE_SMALLSCC", "1");
    let dupcost = crate::env_is("PLIRON_INLINE_DUPCOST", "1");
    // `PLIRON_INLINE_HOTCAP=<k>` (default off): at most `k` copies of one
    // callee per caller get in on the wasm loop-site bonus (`hot`). A site
    // past the cap is scored against the flat limit like any other. The
    // bonus pays for the call every iteration of the loop around one site;
    // `k` more copies of the same body in one caller are `k` times the code
    // for loops that are often not hot (`hash_one` 9 times in one dsa
    // function), while the kernels' `hash_one` sites are at most 2 per
    // caller (`hashmap::run`).
    let hot_cap: usize = crate::env_get("PLIRON_INLINE_HOTCAP").and_then(|s| s.parse().ok()).unwrap_or(0);
    // `PLIRON_INLINE_HOTCAP_MIN=<ops>`: the cap applies only to callees
    // whose cost is above this (default 0, every bonus callee). Two copies
    // of `hash_one` (926) in `hashmap::run` and four of `Big32x40::cmp`
    // (574) in `format_exact` are what `hashmap` and `strwork` run: a cap
    // on them costs those kernels 1.5 and 1.4 points (2026-11-17).
    let hot_cap_min: usize = crate::env_get("PLIRON_INLINE_HOTCAP_MIN").and_then(|s| s.parse().ok()).unwrap_or(0);
    let glue_warm = crate::env_is("PLIRON_INLINE_GLUEWARM", "1");
    let warm_callw: u8 = crate::env_get("PLIRON_INLINE_WARMCALLW").and_then(|v| v.parse().ok()).unwrap_or(0);
    // `PLIRON_INLINE_NOSCAFFOLD` (default 0, opt-in): exclude zero-cost
    // scaffolding (`br`, `alloca`, `llvm.lifetime.*`) from `callee_info` op counts.
    let no_scaffold: u8 = crate::env_get("PLIRON_INLINE_NOSCAFFOLD").and_then(|v| v.parse().ok()).unwrap_or(0);
    // `PLIRON_INLINE_FREEMAX=<n>` (opt-in): a single-site callee over n ops
    // gets no "free" threshold. memchr's 809-op search closure, inlined
    // into its one site in `search_slice_with_raw`, made pulldown's
    // `scan_nextline` too big to inline into its callers; LLVM keeps the
    // closure out of line.
    let freemax: Option<usize> = crate::env_get("PLIRON_INLINE_FREEMAX").and_then(|s| s.parse().ok());
    // `PLIRON_INLINE_FREEFRAME=<n>`: outside loops, a dense EH/call-heavy
    // single-caller body that would make the joined frame larger than n
    // ops does not get the free threshold. The copy's death makes the IR
    // delta look neutral, but the merged frame is where downstream loops,
    // error paths and register pressure expand together. `=0` restores the
    // previous 3500-op ceiling.
    let freeframe: usize = freeframe_cap(crate::env_get("PLIRON_INLINE_FREEFRAME"));
    // `PLIRON_INLINE_FREEMUL=<k>`: the free (single-site) threshold as a
    // multiple of the base limit (default 10). pulldown's `parse_line`
    // closure (4,594 raw ops, one site) missed it at 4,200, and its scan
    // loop paid a call, seven spills and a result through memory per
    // special byte; LLVM inlines it (last-call bonus on the simplified body).
    let free_mul: usize = crate::env_get("PLIRON_INLINE_FREEMUL").and_then(|s| s.parse().ok()).unwrap_or(10);
    // `PLIRON_INLINE_SPEC=1`: size each callsite's callee as specialized to
    // that site (`inline_cost`), scaled by `PLIRON_INLINE_SPEC_SCALE`
    // percent (default 147: code-free ops are ~32% of the raw count the
    // thresholds were tuned on). Replaces the fold/mem bonuses.
    let spec = model && crate::env_is("PLIRON_INLINE_SPEC", "1");
    // `PLIRON_INLINE_SPECMIN=1` (opt-in): size the callee as
    // min(raw count, specialized cost) — the accurate walk can only ever
    // *remove* ops that provably die post-inline, so unlike `SPEC` this
    // never rejects a callee the raw model accepts: it is a strictly
    // additive waiver for bodies whose size is memory-carried noise
    // (std `hash_one`'s SipHash state init is 931 raw ops, ~150 real).
    let specmin = model && crate::env_is("PLIRON_INLINE_SPECMIN", "1");
    // `PLIRON_INLINE_SPECLEAF=1|2`: apply `specmin` selectively to leaf-ish
    // callees (`=1`: `ci.nwarm == 0, ci.n <= 1600, size <= 600`; `=2`:
    // `ci.nwarm <= 1, ci.n <= 2000, size <= 1200`, covering 1-call `TryMap`
    // adapters around `winnow::token::take_till1`) at non-loop sites, avoiding
    // pasting multi-call combinators (`syn_parse`) or inner loop nests into
    // hot outer NFA loops (`regex_search` `PikeVM::search_imp`).
    let specleaf_mode = if model { specleaf_mode() } else { 0 };
    let spec_scale: usize =
        crate::env_get("PLIRON_INLINE_SPEC_SCALE").and_then(|s| s.parse().ok()).unwrap_or(147);
    // `PLIRON_INLINE_SPECREF` (`pliron-cfg` holds the default): size a
    // callee as specialized to the constants this site passes *by
    // reference*: bytes the caller just stored into a stack slot whose
    // address is an argument (`inline_cost::ref_consts`). winnow's `ws` is
    // `take_while(0.., (b' ', b'\t')).parse_next(input)`: it builds the
    // range and the byte pair in a slot and calls a 2,043-op closure whose
    // `match (start, end)` picks one of four scan loops; with the range
    // known, one loop is left (LLVM's `ws` is 26 instructions, ours was a
    // call into an 832-byte body). Taken only when the specialized size is
    // at most `PLIRON_INLINE_SPECREF_PCT` percent of the raw one (default
    // 15): the callee is mostly a dispatch on what the slot holds. At 15
    // the 8-app bench keeps 91% of toml_roundtrip's gain at 50 and `.text`
    // shrinks 8 KB; from 35 up it grows 9 KB, in regex-syntax and
    // tiny-skia-path bodies that no benchmark moves for.
    // `PLIRON_INLINE_SPECREF_MAX` (default 4096) caps the raw size of the
    // callees it looks at.
    let specref = model && specref_on();
    // `PLIRON_INLINE_PROBE=<substr>[,<substr>..]` (measurement probe, never
    // a default): a callee whose symbol contains one of the substrings
    // scores as free at every site, so "what would inlining X buy" is one
    // build. Every structural rule (recursion, EH, growth caps) still applies.
    let probe: Vec<&str> = crate::env_get("PLIRON_INLINE_PROBE")
        .map(|s| s.split(',').filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    // `PLIRON_INLINE_NOPROBE=<substr>[,<substr>..]` (measurement probe,
    // never a default): a callee whose symbol contains one of the
    // substrings is never inlined, so "what does inlining X cost" is one
    // build (`docs/history/2026-12-22-wasm-op-genus.md`).
    let noprobe: Vec<&str> = crate::env_get("PLIRON_INLINE_NOPROBE")
        .map(|s| s.split(',').filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let specref_max: usize =
        crate::env_get("PLIRON_INLINE_SPECREF_MAX").and_then(|s| s.parse().ok()).unwrap_or(4096);
    let specref_pct: usize =
        crate::env_get("PLIRON_INLINE_SPECREF_PCT").and_then(|s| s.parse().ok()).unwrap_or(15);
    // `PLIRON_INLINE_SPECREF_LEAN=1` (opt-in): a callee with no warm call,
    // at a site that passes it constants by reference, is scored by its
    // lean size there (`inline_cost::lean_cost_ref`: slot traffic free,
    // the site's constants folded) when that is under the threshold the
    // raw count missed. `PLIRON_INLINE_SPECREF` looks for a callee that is
    // mostly a dispatch on its configuration (15% left); once it has
    // inlined the dispatch, the scan loop behind it is a call again, with
    // the byte set it compares against in the caller's slot: winnow's
    // `take_till1` under `take_while(1.., BASIC_UNESCAPED)` is 878 raw ops
    // and 124 lean, and loads its nine set bytes from the closure on every
    // call (toml_edit's string bodies). The constants are the evidence
    // that the caller built this callee's configuration, not a measure:
    // the estimate folds none of `take_till1`'s loads. They are looked for
    // through conditional branches too and `PLIRON_INLINE_SPECREF_SCAN`
    // ops back (default 1024), both for this rule and for
    // `PLIRON_INLINE_SPECREF`'s own: the call sits inside the inlined
    // dispatch.
    let specref_lean = specref && specref_lean_on();
    let specref_scan: usize = crate::env_get("PLIRON_INLINE_SPECREF_SCAN")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1024);
    // Nested maps keyed `cs` -> const-key -> value: probing borrows `cs`,
    // so the hit path pays no `cs.clone()` String alloc.
    let mut specref_lean_cache: FxHashMap<
        String,
        FxHashMap<Vec<Option<u128>>, FxHashMap<Vec<crate::inline_cost::RefConst>, usize>>,
    > = FxHashMap::default();
    let mut specref_images = crate::constload::ImageCache::default();
    let mut specref_cache: FxHashMap<
        String,
        FxHashMap<Vec<Option<u128>>, FxHashMap<Vec<crate::inline_cost::RefConst>, crate::inline_cost::SpecCost>>,
    > = FxHashMap::default();
    let mut spec_cache: FxHashMap<String, FxHashMap<Vec<Option<u128>>, crate::inline_cost::SpecCost>> = FxHashMap::default();
    // Per-(callee, specmem) `cost_of_ref` setups (block list, predecessor
    // counts, aliases, escaped slots) — rebuilt per call site otherwise.
    // The current caller's own entry is dropped at the end of each round's
    // call phase: its body is the one thing inlining rewrites.
    let specmem_env = crate::env_is("PLIRON_INLINE_SPECMEM", "1");
    let refsetups: std::cell::RefCell<
        FxHashMap<(Ptr<Operation>, bool), crate::inline_cost::RefSetup>,
    > = std::cell::RefCell::new(FxHashMap::default());
    let cold_sites = crate::env_is("PLIRON_INLINE_COLD", "1");
    let cold_once = crate::env_is("PLIRON_INLINE_COLDONCE", "1");
    // `PLIRON_INLINE_COLDONCE_HOT=1` (opt-in): a `#[cold]` single-caller
    // callee without `#[inline]` never gets the free single-site inline into
    // a non-`#[cold]` caller. Unlike `PLIRON_INLINE_COLDONCE=1`, this keeps
    // `#[cold] -> #[cold]` single-caller inlining intact (e.g.
    // `RawVecInner::reserve::do_reserve_and_handle -> finish_grow`), while
    // keeping cold slow paths out of small hot wrappers like `Vec::reserve`.
    let cold_once_hot = crate::env_is("PLIRON_INLINE_COLDONCE_HOT", "1");
    // `PLIRON_INLINE_COLDONCE_LOOP=1` (opt-in): a `#[cold]` single-caller
    // callee that contains a loop never gets the free single-site inline
    // into a non-`#[cold]` caller. Pasting a cold loop into a small hot
    // wrapper (e.g. `BitWriter::write_bits_64 -> write_bits_64_cold`)
    // injects loop-carried spills into the fast path and bloats the
    // wrapper past its own callers' inline threshold, while keeping
    // loop-free cold shims (`RawVecInner::reserve::do_reserve_and_handle`)
    // unchanged.
    let cold_once_loop = crate::env_is("PLIRON_INLINE_COLDONCE_LOOP", "1");
    // `PLIRON_INLINE_DROPLIM=<n>` (opt-in): a drop-glue callee's threshold
    // never exceeds n. Glue bodies lower ~1 op:1 insn (stores and calls, no
    // slack), so even mid-size glue is far past LLVM's threshold — LLVM
    // keeps `drop_glue<Box<ClassSet>>` a call at ~30 insns where our 320-op
    // limit + alloca-arg save accepts the 104-op body, cloning its dealloc
    // and landing-pad paths into every site (regex-syntax `pop_class_op`,
    // +518 insns over LLVM). `free` sites stay exempt: the out-of-line copy
    // dies there, so inlining can't grow the crate.
    // `PLIRON_INLINE_DROPLIM_WASM=<n>` overrides it on wasm. V8 inlines a
    // hot callee up to 500 wasm body bytes itself, so glue kept out of
    // line below that size still reaches its hot callers; past it, the
    // recursive glue mesh only pushes callers over the same cutoff.
    let droplim_base: usize = crate::env_get("PLIRON_INLINE_DROPLIM")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let droplim: usize = if st.target.is_wasm() {
        crate::env_get("PLIRON_INLINE_DROPLIM_WASM")
            .and_then(|s| s.parse().ok())
            .unwrap_or(droplim_base)
    } else {
        droplim_base
    };
    // `PLIRON_INLINE_GLUET=<n>` (opt-in): a drop-glue callee's threshold is
    // at least n, applied after the default-on `DROPLIM` cap (64), which
    // otherwise takes it back. Glue is priced by its warm ops plus 20 per warm call, so
    // `drop_glue<RawVec<u8>>` (63 ops, one `__rust_dealloc`) scores 83 and
    // `drop_glue<Cow<[u8]>>` 67 against the base 64; LLVM inlines both (a
    // tag test and a call, ~45 of its 225). html-rewriter calls them
    // ~250k times a run (stock: inlined into every caller).
    // TODO(2026-11-19): at 90 this trades (compression +1.25%, regex
    // +0.35%) for html-rewriter -0.84%; narrow it until nothing loses and
    // flip it (docs/PARITY.md codegen queue item 12).
    // 2026-11-25: narrowed variants measured and abandoned — a floor only
    // where an arg is (a gep of) a local alloca still cost compression
    // +2.1% instr (846->251 sites), a floor only for leaf glue
    // (ncalls<=1) the same (+1.18M exact, `ProcessCommandsInternal` +649k),
    // and GLUET=300+DUPCOST=0+GROWTH=100000 (every glue call inlined:
    // pop_up_to 7 direct `__rust_dealloc` like LLVM's 8) still lost
    // +0.8% instr on html — the temps stay pinned by the
    // sret->memcpy->drop chain (`accesses: out of range / self-copy`,
    // block-arg flow), so call removal alone doesn't dissolve them.
    let glue_t: usize = crate::env_get("PLIRON_INLINE_GLUET")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let always_all = crate::pass_enabled("PLIRON_INLINE_ALWAYS");
    // `PLIRON_INLINE_WASM_COLDKEEP=1` (small mode; default off): non-keep
    // callees use `WASM_COLDKEEP_THRESH` as the flat cold cap; keep-list
    // (hash/num/str/ast-parse) keeps `limit`.
    let coldkeep = small && crate::env_is("PLIRON_INLINE_WASM_COLDKEEP", "1");
    let keep_thresh: usize = WASM_COLDKEEP_THRESH;
    let mut free_used: FxHashSet<String> = FxHashSet::default();
    // Self-recursive functions (`scc` keeps only multi-function cycles).
    // Valid until the first inline below: nothing before it changes a body.
    let mut callee_memo = CalleeMemo::default();
    let self_rec: FxHashSet<String> = if recstack || smallscc {
        st.funcs
            .iter()
            .filter(|(n, f)| has_body(ctx, f.op) && callee_memo.get(ctx, st, n).iter().any(|c| c == *n))
            .map(|(n, _)| n.clone())
            .collect()
    } else {
        FxHashSet::default()
    };
    let scc_rule = crate::pass_enabled("PLIRON_INLINE_SCC");
    let scc: FxHashMap<String, u32> = if scc_rule || recstack || scc_limit || smallscc {
        scc_ids(ctx, st, &mut callee_memo)
    } else {
        FxHashMap::default()
    };
    // `PLIRON_INLINE_RECX=1` (opt-in): a site cloned out of an inlined
    // body may not inline a member of a call-graph cycle that its clone
    // chain has already entered. `on_chain` stops the same function
    // twice on a chain; a derived `Clone` of a recursive AST is a cycle of
    // dozens of functions (`ExprKind::clone`, `Box<Expr>::clone`,
    // `to_vec::<Expr>`, `to_vec::<Stmt>`, ...), each under the limit, and
    // a caller outside the cycle unrolled it along every path without a
    // repeat: `Matrix::defaulted` (732 bytes under LLVM) took 317 of them
    // and stopped at the 20,000-op caller cap, 721 KB. One level of a
    // foreign recursion is what the original site asked for.
    // `PLIRON_INLINE_RECX_WASM=1` is the same switch for small (wasm)
    // mode only; `PLIRON_INLINE_RECX=0` turns both off.
    let recx = crate::env_is("PLIRON_INLINE_RECX", "1")
        || (small && crate::env_is("PLIRON_INLINE_RECX_WASM", "1") && !crate::env_is("PLIRON_INLINE_RECX", "0"));
    let op_scc: FxHashMap<Ptr<Operation>, u32> = if recx {
        scc.iter().filter_map(|(name, &c)| st.funcs.get(name).map(|f| (f.op, c))).collect()
    } else {
        FxHashMap::default()
    };
    let pgo_inline = !st.pgo_inline_suppress && !crate::env_is("PLIRON_PGO_INLINE", "0");
    // Ablations of the two older call-site rules: `PLIRON_PGO_COLDSITE=0`
    // keeps never-run sites inlinable, `PLIRON_PGO_WARM=0` drops the
    // +2x-limit bonus of sites that ran at least 4 times.
    let pgo_coldsite = !crate::env_is("PLIRON_PGO_COLDSITE", "0");
    let pgo_warm = !crate::env_is("PLIRON_PGO_WARM", "0");
    let pgo_hot: usize = if pgo_inline {
        pliron_cfg::pgo_knob("PLIRON_PGO_HOT", "13").and_then(|s| s.parse().ok()).unwrap_or(0)
    } else {
        0
    };
    let pgo_heavy: u64 = if pgo_inline {
        pliron_cfg::pgo_knob("PLIRON_PGO_HEAVY", "256").and_then(|s| s.parse().ok()).unwrap_or(0)
    } else {
        0
    };
    // `PLIRON_INLINE_MOVE=1`: a callee's last site takes its body instead of
    // a clone (`erased_after_inline`, `move_blocks_into`); compile time
    // only, the output is the clone's. `PLIRON_INLINE_MOVE_CHECK=1`
    // (observability) recomputes the callee's tags before each move.
    let inline_move = crate::env_is("PLIRON_INLINE_MOVE", "1");
    let inline_move_check = inline_move && crate::env_is("PLIRON_INLINE_MOVE_CHECK", "1");
    let verbose = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::inline", tracing::Level::DEBUG);
    // Non-free ops a single caller may absorb (`PLIRON_INLINE_GROWTH`; the
    // model only). `cap` still bounds the caller's absolute size.
    // `PLIRON_INLINE_LEAN=<k>` (`0` off): a callee that is at most `k`
    // ops and one call once constant branches, slot traffic and dead
    // compares are taken out (`inline_cost::lean_cost`) passes the score
    // whatever its raw op count, and is exempt from `fanin` and the
    // caller's growth budget: it is a call wrapper, and inlining it costs
    // about the call it replaces. `drop_glue::<RawVec<u8>>` (63 raw ops,
    // `cost=83 t=64`) was a call at 1106 sites of lol_html.
    // `PLIRON_INLINE_LEAN_X64` is the same knob read on x86-64 only, when
    // `PLIRON_INLINE_LEAN` is unset: the target records where a value was
    // measured (the 8-app bench on Linux and Windows), not a property of
    // the architecture. The held-out aarch64 programs have a number for 32
    // only, and pulldown-cmark lost there. `PLIRON_INLINE_LEAN_A64` is the
    // aarch64 counterpart (16, with `PLIRON_INLINE_LEAN_WARM_A64` and
    // `PLIRON_IDIOM_PASSTHRU_A64`: tokio's guard drops, held-out protobuf,
    // html, regex, json).
    // `PLIRON_INLINE_LEAN_DISC=1` (opt-in): a callee that has absorbed lean
    // wrappers is tested for leanness as it was before it absorbed them
    // (its `lean_cost` less theirs), and also when it passes the plain
    // score. Without it a wrapper's standing depended on what was inlined
    // *into* it: toml_edit's `drop_glue::<RawString>` is lean at 8 ops while
    // it calls `drop_glue::<String>` and costs its caller nothing; once the
    // `String` glue is lean too and goes into it, it scores 13 ops, passes
    // the plain test, and its caller pays 12 for it. Three levels up
    // `Value::decorated` went from `cost=355` to `387` against `t=360` and
    // its six callers kept a call (`PLIRON_INLINE_LEAN=24`, toml_roundtrip
    // +0.6%).
    let lean_disc = !always_only
        && TEST_LEAN_DISC
            .with(|c| c.get())
            .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_LEAN_DISC", "1"));
    // `PLIRON_INLINE_LEAN_FANIN=1` (opt-in): the wrapper test also runs for
    // a callee that passes the plain score when `fanin` is what would keep
    // the call. A wrapper too big for the score was exempt from `fanin`, a
    // smaller one was not: `RawVecInner::deallocate` (59 raw ops, `cost=79
    // t=320`, `if cap != 0 { __rust_dealloc(..) }`) stayed a call at 1,234
    // sites of the 8-app bench, in every `String`/`Vec<u8>` drop glue.
    // `=2`: the test runs for every callee, so `growth` cannot keep a
    // wrapper out either and its caller is scored without it.
    let lean_fanin: u8 = if always_only {
        0
    } else {
        TEST_LEAN_FANIN.with(|c| c.get()).unwrap_or_else(|| {
            crate::env_get("PLIRON_INLINE_LEAN_FANIN").and_then(|s| s.parse().ok()).unwrap_or(0)
        })
    };
    // `PLIRON_INLINE_LOOPENG_LEAF=1` (`=0` off on every target), or
    // `PLIRON_INLINE_LOOPENG_LEAF_X64=1` on x86-64 when the first is unset:
    // the looping-engine guard of the single-caller rule (below) leaves
    // callees without a call alone. The `_X64` scope records where it was
    // measured, as `PLIRON_INLINE_LEAN_X64` does.
    let loopeng_leaf = TEST_LOOPENG_LEAF.with(|c| c.get()).unwrap_or_else(|| {
        match crate::env_get("PLIRON_INLINE_LOOPENG_LEAF") {
            Some(v) => v == "1",
            None => st.target.is_x64() && crate::env_is("PLIRON_INLINE_LOOPENG_LEAF_X64", "1"),
        }
    });
    // `PLIRON_INLINE_LOOPENG_WARMLEAF=1`: treat single-caller non-EH callees
    // with zero warm calls (`ci.nwarm == 0`, only cold panic/bounds checks) as
    // leaf arithmetic for the `loopeng` guard too (`sha512::rounds_0_63_avx2`).
    let loopeng_warmleaf = TEST_LOOPENG_WARMLEAF
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_LOOPENG_WARMLEAF", "1"));
    // `PLIRON_INLINE_LEAN_WARM=1` (opt-in, `=0` off on every target), or
    // `PLIRON_INLINE_LEAN_WARM_A64=1` on aarch64 when the first is unset:
    // the lean waiver is not given to a site in a block that cannot reach a
    // `return` (cleanup pads, panic paths): such a site runs at most once
    // per frame, and the inlined body still costs the frame registers and
    // code (zstd's `compress_block`: 18 drop glue sites, most on unwind
    // paths, one more callee-saved pair at `PLIRON_INLINE_LEAN_A64=16`).
    let lean_warm = match crate::env_get("PLIRON_INLINE_LEAN_WARM") {
        Some(v) => v == "1",
        None => st.target.is_aarch64() && crate::env_is("PLIRON_INLINE_LEAN_WARM_A64", "1"),
    };
    // `PLIRON_INLINE_LEAN_WARM_DROP` (default on since 2026-12-26, `=0` off):
    // exempt `drop_glue`/`drop_in_place` unwind edges from `lean_warm`. On `image`'s
    // `horizontal_sample`, blocking the lean waiver on unwind pads left outer
    // `drop_glue::<ImageBuffer<...>>` out-of-line (while `RawVec<f32>` still
    // inlined on normal exit), expanding the frame 0x1a0 -> 0x1b0 and spilling
    // 5 values inside the 556,800-iter pixel loop (+2.95M total on `image`).
    let lean_warm_drop = crate::env_is("PLIRON_INLINE_LEAN_WARM_DROP", "1");
    // `PLIRON_INLINE_LEAN_TP=1|2|3`: the lean wrapper test after a two-pass
    // (mode 2) refusal too. `PLIRON_INLINE_LEAN_TP_A64` is read on aarch64
    // when the plain name is unset (measured there only).
    let lean_tp: u8 = crate::env_get("PLIRON_INLINE_LEAN_TP")
        .or_else(|| if st.target.is_aarch64() { crate::env_get("PLIRON_INLINE_LEAN_TP_A64") } else { None })
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let lean_k: usize = if always_only {
        0
    } else if let Some(k) = TEST_LEAN.with(|c| c.get()) {
        k
    } else {
        crate::env_get("PLIRON_INLINE_LEAN")
            .or_else(|| if st.target.is_x64() { crate::env_get("PLIRON_INLINE_LEAN_X64") } else { None })
            .or_else(|| if st.target.is_aarch64() { crate::env_get("PLIRON_INLINE_LEAN_A64") } else { None })
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    // `PLIRON_INLINE_LEANCOST=<w>` (default 2 with the FP shape gate,
    // `0` off): a callee with at
    // most `w` warm calls scores by its `lean_cost` (constant branches
    // folded; slot loads/stores, jumps, allocas, markers and dead compares
    // free) when that is below the threshold its raw count missed.
    // nalgebra's `Matrix<2,3> * Matrix<3,2>` is 2,294 raw ops (765 `br`,
    // 431 lifetime markers, 225 allocas) and 478 lean, and becomes 33
    // instructions once the CLIF pipeline unrolls `gemm`; LLVM, which
    // scores the simplified body, inlines it into rapier2d's
    // `assemble_operator` and unrolls the loops around it.
    let leancost_w: Option<usize> = if always_only {
        None
    } else {
        crate::env_get("PLIRON_INLINE_LEANCOST").and_then(|s| s.parse().ok()).filter(|&w| w > 0)
    };
    // `PLIRON_INLINE_LEANCOST_PCT` (default 30): only a callee whose lean
    // size is at most this share of its raw count, i.e. one that is mostly
    // scaffolding (the nalgebra product is 21%; dlmalloc's helpers, real
    // code, are not).
    let leancost_pct: usize =
        crate::env_get("PLIRON_INLINE_LEANCOST_PCT").and_then(|s| s.parse().ok()).unwrap_or(30);
    // `PLIRON_INLINE_LEANCOST_FP=<n>` (default 4, `0` = no shape
    // gate): the lean-cost waiver applies only to a callee carrying at
    // least n floating-point arithmetic ops. The evidence for the waiver
    // is constant-size numeric kernels (nalgebra's matrix products); the
    // broad waiver also moved integer/memory scaffolding and cost package
    // size for mixed results (2026-11-29), so this restricts the experiment
    // to the shape it was built for.
    let leancost_fp: usize =
        crate::env_get("PLIRON_INLINE_LEANCOST_FP").and_then(|s| s.parse().ok()).unwrap_or(0);
    // `PLIRON_INLINE_V8CAP=<lean ops>` (opt-in, wasm only): V8 inlines a
    // wasm callee only up to 500 body bytes (`--wasm-inlining-max-size`),
    // about 115 `lean_cost` ops (rapier2d's 2,401 functions: median 4.4
    // bytes per lean op; `lean > 100` predicts `> 500 B` for 93% of them).
    // An inline that takes a caller from at most `<lean ops>` to past it,
    // where the caller has at least `PLIRON_INLINE_V8CAP_SITES` (default
    // 2) call sites, is refused unless the callee is call-sized
    // (`PLIRON_INLINE_V8CAP_TINY`, default 8 lean ops): the caller stops
    // being one V8 can inline at those sites (`drop_glue::<DecKind>` with
    // `drop_glue::<Literal>` inlined: 523 bytes, LLVM's 239). Free inlines
    // are exempt for now: refusing one always leaves a body static inlining
    // would have removed, a size cost shared callees do not pay. A callee
    // already over the cap is exempt too: V8 could not inline it either way.
    let v8cap: usize = if st.target.is_wasm() && small && !always_only {
        crate::env_get("PLIRON_INLINE_V8CAP").and_then(|s| s.parse().ok()).unwrap_or(0)
    } else {
        0
    };
    let v8cap_sites: usize =
        crate::env_get("PLIRON_INLINE_V8CAP_SITES").and_then(|s| s.parse().ok()).unwrap_or(2);
    let v8cap_calls: usize =
        crate::env_get("PLIRON_INLINE_V8CAP_CALLS").and_then(|s| s.parse().ok()).unwrap_or(3);
    let v8cap_tiny: usize =
        crate::env_get("PLIRON_INLINE_V8CAP_TINY").and_then(|s| s.parse().ok()).unwrap_or(8);
    if v8cap > 0 {
        adj.get_or_insert_with(|| Adj::build(ctx, st));
    }
    let lean_pure = crate::cleanup::Pure::new();
    let mut lean_memo: FxHashMap<String, crate::inline_cost::SpecCost> = FxHashMap::default();
    // Callees `lean_cost_le` proved over `(n, ncalls)` (kept with
    // `lean_memo`: a bound is dropped when the body changes).
    let mut lean_over: FxHashMap<String, (usize, usize)> = FxHashMap::default();
    // `PLIRON_INLINE_TWOPASS=<cap>` (default `0` = off): two-pass refined
    // post-opt scoring (`docs/history/2026-12-21-inline-cost-model-design.md`).
    // Pass 1 keeps `callee_info` for cheap ordering/bounds (`ci.n <= limit * cap`).
    // Pass 2 evaluates `inline_cost::lean_cost` (optionally with site constants
    // + slot forwarding under `PLIRON_INLINE_TWOPASS_SPEC=1`) and warm-only
    // call weights (`PLIRON_INLINE_TWOPASS_WARMCALL=1`, default) against a
    // re-anchored threshold (`PLIRON_INLINE_TWOPASS_T`, default `limit / 2`),
    // charging `grown`/`fanin` in the same clean unit.
    // - `MODE=1`: borderline rescue (only when raw `cost > t`).
    // - `MODE=2`: unified clean-unit scoring for all eligible sites <= cap*limit.
    let twopass_cap: usize = if always_only || !model {
        0
    } else if let Some(cap) = TEST_TWOPASS.with(|c| c.get()) {
        cap
    } else {
        crate::env_get("PLIRON_INLINE_TWOPASS")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let twopass_mode: u8 = crate::env_get("PLIRON_INLINE_TWOPASS_MODE")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let twopass_t: usize = crate::env_get("PLIRON_INLINE_TWOPASS_T")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| (limit / 2).max(1));
    let twopass_callw: usize = crate::env_get("PLIRON_INLINE_TWOPASS_CALLW")
        .and_then(|s| s.parse().ok())
        .unwrap_or(call_w);
    let twopass_warmcall = !crate::env_is("PLIRON_INLINE_TWOPASS_WARMCALL", "0");
    let twopass_spec = crate::env_is("PLIRON_INLINE_TWOPASS_SPEC", "1");
    let twopass_nosave = crate::env_is("PLIRON_INLINE_TWOPASS_NOSAVE", "1");
    // `PLIRON_INLINE_CAPSAVE=1` (opt-in): `NOSAVE` takes back only the part
    // of a site's fold/mem savings that is still in `t`. A cap applied
    // after the savings were added (`DROPLIM`'s 64 for drop glue, the cold
    // ratio) already discarded them; subtracting them again priced tokio's
    // guard drops (`ResetGuard`: 7 lean ops and one call) against
    // `(64 - 41) * 170 / 320 = 12`.
    let capsave = crate::env_is("PLIRON_INLINE_CAPSAVE", "1");
    let twopass_keep_slotmem = crate::env_is("PLIRON_INLINE_TWOPASS_SLOTMEM", "1");
    let smallslot_leaf = crate::env_is("PLIRON_INLINE_SMALLSLOT_LEAF", "1");
    // Off outside the two-pass walk in that mode (set back on per callee).
    crate::inline_cost::SMALLSLOT_GATE.with(|g| g.set(!smallslot_leaf));
    let twopass_fanin_raw = crate::env_is("PLIRON_INLINE_TWOPASS_FANIN", "1");
    let twopass_nonoret = crate::env_is("PLIRON_INLINE_TWOPASS_NONORET", "1");
    let twopass_zero_warm = crate::env_is("PLIRON_INLINE_TWOPASS_ZERO_WARM", "1");
    let twopass_zw_warmops = TEST_TWOPASS_ZW_WARMOPS
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_TWOPASS_ZW_WARMOPS", "1"));
    let twopass_warmleaf = TEST_TWOPASS_WARMLEAF
        .with(|c| c.get())
        .unwrap_or_else(|| crate::env_is("PLIRON_INLINE_TWOPASS_WARMLEAF", "1"));
    let twopass_inval = crate::env_is("PLIRON_INLINE_TWOPASS_INVAL", "1");
    let twopass_rt_cap: usize = crate::env_get("PLIRON_INLINE_TWOPASS_RT_CAP")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let twopass_growth: usize = crate::env_get("PLIRON_INLINE_TWOPASS_GROWTH")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| twopass_t.saturating_mul(GROWTH_MULT));
    let mut twopass_spec_cache: FxHashMap<
        String,
        FxHashMap<Vec<Option<u128>>, crate::inline_cost::SpecCost>,
    > = FxHashMap::default();
    let mut twopass_memo: FxHashMap<String, crate::inline_cost::SpecCost> = FxHashMap::default();
    let growth: usize = crate::env_get("PLIRON_INLINE_GROWTH")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| limit.saturating_mul(GROWTH_MULT));
    // `PLIRON_INLINE_WASM_GROWTH=<n>` (wasm -O; default 2000, 0 = off):
    // per-caller cap on non-free, non-loop-hot ops absorbed in small mode,
    // preventing cold dispatchers (`dragon::mul_pow10`, `Formatter::pad_*`,
    // `dlmalloc::dispose_chunk`) from absorbing thousands of ops while leaving
    // hot-loop leaves (`hash_one`) and single-caller closures untouched.
    let wasm_growth: usize = if small && hot > 1 {
        crate::env_get("PLIRON_INLINE_WASM_GROWTH")
            .and_then(|s| s.parse().ok())
            .unwrap_or(2000)
    } else {
        0
    };
    let wasm_loopbase = small && hot > 1 && crate::pass_enabled("PLIRON_INLINE_WASM_LOOPBASE");
    let wasm_loopwarm: usize = crate::env_get("PLIRON_INLINE_WASM_LOOPWARM")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let wasm_cold_explicit: Option<usize> = if small {
        crate::env_get("PLIRON_INLINE_WASM_COLD").and_then(|s| s.parse().ok())
    } else {
        None
    };
    // Callee infos are computed lazily at first use — a filtered round
    // profiles only the callees its callers actually reference.
    let mut infos: FxHashMap<String, Option<CInfo>> = FxHashMap::default();
    macro_rules! add_info {
        ($sym:expr) => {{
            let info = callee_info(
                ctx,
                st,
                $sym,
                model,
                limit,
                bonus,
                fold,
                leancost_fp > 0,
                no_scaffold,
                once_devirt,
                switchshape,
                noopcall,
            );
            if switchshape && let Some(ci) = info.as_ref() {
                record_shape_bits(&mut comb_shape, ci.op, ci.nwarm, ci.nwarm_ops, ci.eh);
            }
            infos.insert($sym.to_string(), info);
        }};
    }
    let order: Vec<String> = if bottom_up {
        post_order(ctx, st, callers, &mut callee_memo)
    } else {
        st.funcs
            .iter()
            .filter(|(_, f)| has_body(ctx, f.op))
            .filter(|(s, _)| callers.is_none_or(|c| c.contains(*s)))
            .filter(|(s, _)| !st.dead_fns.contains(s.as_str()) && !st.dead_unopt.contains(s.as_str()))
            .map(|(s, _)| s.clone())
            .collect()
    };
    let mut tf_blocked: FxHashSet<String> = FxHashSet::default();
    let mut delta = Delta::default();
    let mut rw = IRRewriter::<DummyListener>::default();
    let _setup_end = tracing::info_span!(target: "pliron::iropt", "inline-prep").entered();
    drop(_setup_end);
    let _scan = tracing::info_span!(target: "pliron::iropt", "inline-scan").entered();
    let (mut t_scan, mut t_call, mut t_info) = (0f64, 0f64, 0f64);
    let mut t0 = std::time::Instant::now();
    // Lazily-built per-callee side-table annotation lists; a callee's
    // entry is dropped when that function's own body is rewritten below
    // (it may be inlined again afterwards with the new body).
    let mut tagcache: FxHashMap<Ptr<Operation>, CalleeTags> = FxHashMap::default();
    // Everything the memos' values depend on besides the bodies: a carry
    // made under other parameters is dropped.
    let carry_params = {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        (
            (small, small_limit, hot, model, limit, bonus, fold, leancost_fp),
            (no_scaffold, once_devirt, specmem_env, bottom_up, twopass_inval, simp_late, switchshape),
        )
            .hash(&mut h);
        h.finish()
    };
    // `PLIRON_INLINE_CARRY`: carried `infos` entries no query of this run
    // has read yet (see `caller_shape_checked`).
    let mut carried_info: FxHashSet<String> = FxHashSet::default();
    // Callers whose body changed after `add_info!` scored it (`clean_fn`
    // erased something, or `simplify_fn` ran): their `infos` entry is not
    // carried.
    let mut stale_info: FxHashSet<String> = FxHashSet::default();
    if let Some(c) = carried.filter(|c| c.params == carry_params) {
        let skip = callers.unwrap();
        let InlineCarry {
            params: _,
            infos: c_infos,
            tagcache: c_tags,
            refsetups: c_setups,
            spec_cache: c_spec,
            specref_cache: c_specref,
            specref_lean_cache: c_specref_lean,
            lean_memo: c_lean,
            lean_over: c_over,
            twopass_memo: c_tp,
            twopass_spec_cache: c_tps,
        } = *c;
        let tp_ok = |k: &String| twopass_inval || !skip.contains(k);
        for (k, v) in c_infos {
            if bottom_up || !skip.contains(&k) {
                carried_info.insert(k.clone());
                infos.insert(k, v);
            }
        }
        tagcache.extend(c_tags);
        refsetups.borrow_mut().extend(c_setups);
        spec_cache.extend(c_spec.into_iter().filter(|(k, _)| !skip.contains(k)));
        specref_cache.extend(c_specref.into_iter().filter(|(k, _)| tp_ok(k)));
        specref_lean_cache.extend(c_specref_lean.into_iter().filter(|(k, _)| tp_ok(k)));
        lean_memo.extend(c_lean.into_iter().filter(|(k, _)| tp_ok(k)));
        lean_over.extend(c_over.into_iter().filter(|(k, _)| tp_ok(k)));
        twopass_memo.extend(c_tp.into_iter().filter(|(k, _)| tp_ok(k)));
        twopass_spec_cache.extend(c_tps.into_iter().filter(|(k, _)| tp_ok(k)));
    }
    // `PLIRON_DEADFREE`: ops freed since the last side-table purge, and in all.
    let (mut freed_ops, mut freed_total) = (0usize, 0usize);
    let mut purge_at = FREE_PURGE;
    // `PLIRON_INLINE_XCGU_LATE=1` (default off): the first full round leaves
    // cross-CGU copies (`xcgu_made`) as they arrived, so a caller here takes
    // a copy small and then decides on the copy's callees with its own
    // budget; `late_copies` hands the copies still called to the second
    // round. Bottom-up, a copy first takes its own callees and then is too
    // big for its callers: blind-sig with `PLIRON_XCGU_SIZE=100` copied
    // `SmallVec::extend` next to `from_iter`, `from_iter` grew from 57 to
    // 974 ops by inlining it and stayed a call in `clone`, `add`, `div_rem`.
    let late = !always_only
        && only.is_none()
        && callers.is_none()
        && crate::env_is("PLIRON_INLINE_XCGU_LATE", "1");
    for sym in order {
        let (caller, caller_tf, caller_cold) = {
            let cf = &st.funcs[&sym];
            (cf.op, cf.target_features, cf.cold)
        };
        if st.opt_skip.contains(&caller) || (late && st.xcgu_made.contains(sym.as_str())) {
            continue;
        }
        let mut size: usize = blocks_iter(ctx, caller)
            .map(|b| b.deref(ctx).iter(ctx).count())
            .sum();
        let mut grown = 0usize;
        // `PLIRON_INLINE_V8CAP`: the caller's lean size, computed at its
        // first candidate site and grown by each accepted callee's.
        let mut caller_lean: Option<(usize, usize)> = None;
        // `PLIRON_INLINE_DUPCOST`: copies of each callee inlined into this
        // caller so far.
        let mut copies: FxHashMap<String, usize> = FxHashMap::default();
        // `only` (the devirt-inline pass) restricts which pre-existing
        // callsites may inline; ops this run itself splices in are fair game —
        // e.g. devirt'd `{closure}` exposes `hash_one` inside `reserve_rehash`.
        let pre: FxHashSet<Ptr<Operation>> = only
            .map(|_| {
                blocks_iter(ctx, caller)
                    .flat_map(|b| b.deref(ctx).iter(ctx))
                    .collect()
            })
            .unwrap_or_default();
        // Inlining exposes nested callsites the scan hadn't seen: e.g.
        // `HashMap::get` brings `hash_one` inside the caller's loop, where
        // the in-loop bonus may now accept it. Rescan until a round finds
        // nothing worth inlining (`size`/`grown`/`cap` bound the fixpoint).
        // `inline_call` only ever *adds* blocks (the split continuation and
        // the cloned callee body) — existing blocks never gain a new CallOp
        // (branches/erase don't produce one), so each block is scanned once
        // and later rounds walk only freshly spliced blocks.
        let mut done_blocks: crate::helpers::SparseSet<Ptr<BasicBlock>> = Default::default();
        // Persistent mirror of the caller's block order: inlining splices
        // the split continuation right after the callsite block and appends
        // callee clones at the region end, so a rescan can't just extend —
        // `pending` holds continuations keyed by the block they follow and
        // the scan splices them in at the same point the real list would.
        let mut blklist = blocks(ctx, caller);
        let mut pending: crate::helpers::SparseMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> =
            Default::default();
        // DFS front stack: a block's pending continuations visit right
        // after it (the order `blklist.splice` used to produce, without
        // the tail memmove).
        let mut front: Vec<Ptr<BasicBlock>> = Vec::new();
        // Call ops each clone block was created with (`inline_call`'s
        // second return) — the scan iterates them directly rather than
        // re-walking every op of every clone.
        let mut clone_calls: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<Operation>>> =
            FxHashMap::default();
        let mut op_buf: Vec<Ptr<Operation>> = Vec::new();
        // `PLIRON_INLINE_ONCE=3`: this caller already took a single-caller
        // callee that has a loop.
        let mut took_loop = false;
        let mut caller_shape_checked = !switchshape || (infos.contains_key(&sym) && !carried_info.contains(&sym));
        for _round in 0..32 {
            let mut sites = Vec::new();
            let mut lean_add: Vec<[usize; 5]> = Vec::new();
            // `PLIRON_INLINE_HOTCAP`: bonus copies this scan took, folded
            // into `st.inline_hot_copies` after it.
            let mut hot_add: FxHashMap<String, usize> = FxHashMap::default();
            let mut loops: Option<FxHashSet<Ptr<BasicBlock>>> = None;
            let mut doomed: Option<FxHashSet<Ptr<BasicBlock>>> = None;
            let mut bi = 0;
            front.clear();
            loop {
                let Some(b) = front.pop().or_else(|| {
                    let x = blklist.get(bi).copied();
                    bi += x.is_some() as usize;
                    x
                }) else {
                    break;
                };
                if let Some(tail) = pending.remove(b) {
                    for &t in tail.iter().rev() {
                        front.push(t);
                    }
                }
                if !done_blocks.insert(b) {
                    continue;
                }
                // The site candidates of `b`: clone blocks carry their call
                // list from the clone step; other new blocks (the split
                // continuation, invoke-split tails, `slow`) are walked — only
                // ops that can name a callee matter to the checks below.
                op_buf.clear();
                if let Some(calls) = clone_calls.get(&b) {
                    op_buf.extend(calls.iter().copied().filter(|&op| {
                        op.deref(ctx).get_parent_block() == Some(b)
                    }));
                } else {
                    op_buf.extend(b.deref(ctx).iter(ctx).filter(|&op| {
                        st.calls.contains(op) || Operation::is_op::<CallOp>(op, ctx)
                    }));
                }
                for op in op_buf.drain(..) {
                    if !bottom_up && st.invokes.contains(op) {
                        continue;
                    }
                    if pre.contains(&op) && only.is_some_and(|o| !o.contains(&op)) {
                        continue;
                    }
                    let Some(cs) = direct_callee(ctx, st, op) else {
                        continue;
                    };
                    // `PLIRON_XCGU_OUTCOME`: the inliner considered this
                    // copy as a callee (any verdict). One branch per
                    // scanned site when the env var is off.
                    if st.xcgu_out.is_some() {
                        let tracked = st.xcgu_out.as_ref().is_some_and(|o| o.borrow().recs.contains_key(cs.as_str()));
                        if tracked {
                            let caller_copy = st.xcgu_made.contains(sym.as_str());
                            st.xcgu_out.as_ref().unwrap().borrow_mut().note_scan(cs, caller_copy);
                        }
                    }
                    let f = &st.funcs[cs];
                    let is_tf_intr = f.target_features != 0
                        && (f.target_features & crate::state::tf::OTHER) == 0;
                    let tf_intr_hint = always_tf
                        && is_tf_intr
                        && (f.always_inline || f.inline_hint);
                    // `always_only` profiles `#[inline(always)]` callees
                    // only — the old upfront profiling skipped the rest.
                    // Under `PLIRON_INLINE_ALWAYS_TF`, `#[inline]`
                    // `#[target_feature]` wrappers (the real `core_arch`
                    // shape) also enter: blocked in baseline helpers so the
                    // wrapper is flagged `tf_blocked`, and inlined into
                    // compatible `#[target_feature]` callers.
                    if always_only && !f.always_inline && !tf_intr_hint {
                        continue;
                    }
                    if noprobe.iter().any(|p| cs.contains(p)) {
                        continue;
                    }
                    // Never inline a callee that requires target features the
                    // caller lacks (matches LLVM's `areInlineCompatible`, prevents
                    // leaking AVX2/SSSE3/etc. ops into baseline functions).
                    if !crate::state::tf::inline_ok(caller_tf, f.target_features) {
                        if tf_intr_hint && caller_tf == 0 {
                            tf_blocked.insert(sym.clone());
                        }
                        pliron_cfg::remark!("inline", sym, cs; "reject (target_feature)");
                        if verbose && pliron_cfg::tracing_on() {
                            tracing::debug!(
                                target: "pliron::inline",
                                "inline {}: {sym} -> {cs}: reject (target_feature caller={:#x} callee={:#x})",
                                st.cgu,
                                caller_tf,
                                f.target_features,
                            );
                        }
                        continue;
                    }
                    if always_only && !f.always_inline && caller_tf == 0 {
                        continue;
                    }
                    if always_tf
                        && always_only
                        && caller_tf == 0
                        && f.always_inline
                        && f.target_features == 0
                        && tf_blocked.contains(cs.as_str())
                    {
                        tf_blocked.insert(sym.clone());
                    }
                    if !carried_info.is_empty() {
                        // Without the carry this query would have computed it.
                        carried_info.remove(cs);
                    }
                    if !infos.contains_key(cs) {
                        let ti = std::time::Instant::now();
                        let info = callee_info(
                            ctx,
                            st,
                            cs,
                            model,
                            limit,
                            bonus,
                            fold,
                            leancost_fp > 0,
                            no_scaffold,
                            once_devirt,
                            switchshape,
                            noopcall,
                        );
                        if switchshape && let Some(ci) = info.as_ref() {
                            record_shape_bits(&mut comb_shape, ci.op, ci.nwarm, ci.nwarm_ops, ci.eh);
                        }
                        infos.insert(cs.clone(), info);
                        t_info += ti.elapsed().as_secs_f64() * 1e3;
                    }
                    let ci = &infos[cs];
                    let Some(ci) = ci.as_ref() else {
                        if pliron_cfg::remarks_on() {
                            let g = &st.funcs[cs];
                            let why = if !has_body(ctx, g.op) {
                                "external (no body in this CGU)"
                            } else if g.no_inline {
                                "noinline"
                            } else if g.linkage == Linkage::Preemptible {
                                "preemptible"
                            } else {
                                "ineligible (too big, recursive or variadic)"
                            };
                            pliron_cfg::remark!("inline", sym, cs; "reject ({why})");
                        }
                        if verbose {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::inline", "inline {}: {sym} -> {cs}: reject (ineligible)", st.cgu)
                            };
                        }
                        continue;
                    };
                    // PGO: a callsite the profile says never ran isn't
                    // worth growing the caller for (`always_inline` is a
                    // semantic requirement and still fires).
                    // `PLIRON_PGO_INLINE=0`: ablation, the inliner ignores
                    // callsite counts.
                    let site_count = if pgo_inline { crate::pgo::block_count(st, b) } else { None };
                    // `PLIRON_PGO_COLDFN=1` (opt-in): the never-ran reject
                    // applies only in functions the profile actually saw run
                    // (nonzero entry count). A count-0 block in a hot caller
                    // is genuine cold evidence; a count-0 block in a caller
                    // the profile never saw is no information at all — the
                    // reject there vetoes the static loop-glue assembly of
                    // code that may run hot in production (the kernels bench
                    // profiled on hashmap+hmget ran tokenize's scan loop
                    // through out-of-line per-character iterator calls:
                    // 6.6x exact instructions; target/pginline-report.md).
                    let coldfn = crate::env_is("PLIRON_PGO_COLDFN", "1")
                        && !crate::pgo::func_count(st, caller).is_some_and(|c| c > 0);
                    if pgo_coldsite && !coldfn && !f.always_inline && site_count == Some(0) {
                        pliron_cfg::remark!("inline", sym, cs; "reject (cold callsite: profile count 0)");
                        if verbose {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::inline", "inline {}: {sym} -> {cs}: reject (cold callsite)",
                                    st.cgu
                                )
                            };
                        }
                        continue;
                    }
                    // Free inlines: the out-of-line copy disappears
                    // (single-callsite locals) or rustc demanded it.
                    // `PLIRON_INLINE_RECSTACK=1`: no single-site bonus into
                    // a caller on a recursion cycle the callee isn't on.
                    // The out-of-line copy still dies, but every level of
                    // the recursion now carries the callee's frame — stage
                    // 2 `walk_expr::<TailCallCkVisitor>` got `check_tail_call`
                    // through its 27 `visit_expr` copies (1,936-byte frame;
                    // LLVM, which keeps it out of line, 80).
                    let rec_caller = recstack
                        && (scc.get(&sym).is_some_and(|c| scc.get(cs) != Some(c))
                            || (!recself
                                && self_rec.contains(sym.as_str())
                                && !scc.contains_key(&sym)));
                    // `PLIRON_INLINE_ONCE1=1`: the bonus at most once per
                    // callee per run. `single` (one calling function) is
                    // computed at run start; a single-caller callee's call
                    // can be cloned into other bodies after that (27 copies
                    // of `check_tail_call`'s through `visit_expr`), and only
                    // one of those inlines is free.
                    // `PLIRON_INLINE_COLDONCE=1`: a `#[cold]` callee never
                    // inlines for free. Its one copy would land in a hot
                    // caller: `RawVec::reserve` took its cold
                    // `do_reserve_and_handle` (grow + realloc), outgrew its
                    // own callers' limit and paid a full prologue on the
                    // no-grow path (pulldown's `Vec<u8>::reserve`). LLVM
                    // keeps it out of line (rustc shares the instance from
                    // `alloc`, so no last-call bonus applies).
                    // An explicit RECSELF opt-in keeps its exact meaning for
                    // the self-recursive callers it names: the dense-frame cap
                    // is a default pipeline tightening, not a second recursion
                    // veto.
                    let recself_caller = recself
                        && self_rec.contains(sym.as_str())
                        && !scc.contains_key(&sym);
                    // Which frame guard kept a single-caller callee from the
                    // free rule (`guard=` in the debug trace).
                    let mut free_guard = "-";
                    // `PLIRON_INLINE_ONCE_DEVIRT`: a constant function
                    // address reaches the callee's indirect-call param here.
                    let devirt_site = once_devirt
                        && (once_oneloop || once_manyloops)
                        && !ci.dvirt.is_empty()
                        && {
                            let a = Operation::get_op::<CallOp>(op, ctx)
                                .map(|c| c.args(ctx))
                                .unwrap_or_default();
                            ci.dvirt.iter().any(|&i| {
                                a.get(i).is_some_and(|&v| const_fn_arg(ctx, st, v))
                            })
                        }
                        && !loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b);
                    let free = f.always_inline
                        || (once
                            && {
                                let ok = single_is_live(
                                    single.contains(cs),
                                    adj.as_ref().and_then(|a| a.callers(cs.as_str())),
                                    single_live,
                                );
                                if single_live && single.contains(cs) && !ok {
                                    free_guard = "stale-single";
                                }
                                ok
                            }
                            && !rec_caller
                            && !(cold_once && f.cold && !f.inline_hint)
                            && !{
                                let blocked = cold_once_hot
                                    && f.cold
                                    && !f.inline_hint
                                    && !caller_cold;
                                if blocked {
                                    free_guard = "coldhot";
                                }
                                blocked
                            }
                            && !{
                                let blocked = cold_once_loop
                                    && f.cold
                                    && !f.inline_hint
                                    && !caller_cold
                                    && callee_has_loop(ctx, st, &mut has_loop, cs, ci.op);
                                if blocked {
                                    free_guard = "coldloop";
                                }
                                blocked
                            }
                            && !(once1 && free_used.contains(cs.as_str()))
                            && freemax.is_none_or(|m| ci.n <= m)
                            // Guard against pasting multiple huge EH/call-heavy single-caller
                            // sub-parsers or combinators into one giant frame (e.g. syn
                            // `Pat::parse_single`, toml_edit `value`, winnow `separated`),
                            // which explodes spill counts and L1i footprint. Applies only in
                            // default `once_mode == "1"` so explicit `PLIRON_INLINE_ONCE=2..5`
                            // modes keep their exact documented semantics.
                            && (recself_caller || !{
                                let in_lp = loops
                                    .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                    .contains(&b);
                                let blocked = free_big_frame_blocked(
                                    once_mode,
                                    ci.n,
                                    ci.eh,
                                    ci.nwarm,
                                    size + ci.n,
                                    in_lp,
                                    freeframe,
                                );
                                if blocked {
                                    free_guard = "bigframe";
                                }
                                blocked
                            })
                            // Also guard against merging two huge (`> 500` ops) looping
                            // engines into one register-allocation frame (e.g. miniz_oxide
                            // `compress_inner` absorbing `compress_stored` + `compress_fast`
                            // + `compress_normal`), which forces regalloc spills across
                            // unrelated loop nests. Applies only in default `once_mode == "1"`
                            // so explicit `PLIRON_INLINE_ONCE=2..5` modes keep exact semantics.
                            // `PLIRON_INLINE_LOOPENG_LEAF`: the guard is for
                            // engines, which call out; a callee with no call
                            // at all is leaf arithmetic whose loops are lane
                            // loops (tiny-skia's lowp blend closures over
                            // `[u16; 16]`: the fourth channel's closure of
                            // `source_over` stayed a call taking four vectors
                            // by reference and returning one through memory).
                            && !{
                                let blocked = once_mode == "1"
                                    && ci.n > 500
                                    && size + ci.n > 2500
                                    && !(loopeng_leaf
                                        && (ci.ncalls == 0
                                            || (loopeng_warmleaf && ci.nwarm == 0 && !ci.eh)))
                                    && (took_loop
                                        || !loops
                                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                            .is_empty())
                                    && callee_has_loop(ctx, st, &mut has_loop, cs, ci.op);
                                if blocked {
                                    free_guard = "loopeng";
                                }
                                blocked
                            }
                            && !(once_noloop
                                && callee_has_loop(ctx, st, &mut has_loop, cs, ci.op))
                            && !((once_oneloop || once_manyloops)
                                && !devirt_site
                                && callee_has_loop(ctx, st, &mut has_loop, cs, ci.op)
                                && if once_manyloops {
                                    loops
                                        .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                        .contains(&b)
                                        || (once_calldense
                                            && !(ci.n >= 800 && ci.nwarm >= 3 && ci.nwarm.saturating_mul(100) >= ci.nwarm_ops))
                                } else {
                                    took_loop
                                        || !loops
                                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                            .is_empty()
                                }));
                    // `PLIRON_INLINE_WASM_COLD=<n>` (small mode only; unset =
                    // `limit`): flat non-loop threshold. Loop-site `hot`x still
                    // uses `limit` so `hash_one` (~926) keeps inlining at
                    // `WASM_LIMIT=512` while cold helpers stop growing
                    // regex-wasm. Measured: flat INLINE=384 kills tokenize
                    // (+43%); a cold/hot split is the candidate (2026-10-28-solo50.md).
                    // `COLDKEEP=1`: same as COLD=keep_thresh for non-allowlisted
                    // callees, full `limit` for hash/num/str/parse. Applied here
                    // (not a post-hoc reject) so loop sites with ncalls>2 that
                    // miss the hot× bonus still see the cold cap — a separate
                    // reject that exempted all loop blocks left Parser::bump
                    // through at t=512 and grew CODE +19 KiB.
                    let cold = if small {
                        if coldkeep {
                            if wasm_cold_keep(cs) {
                                wasm_cold_explicit.unwrap_or(limit)
                            } else {
                                wasm_cold_explicit.unwrap_or(keep_thresh)
                            }
                        } else if hot > 1 {
                            let is_wasm_leaf = wasm_leaf_ok(
                                wasm_leaf,
                                ci.nwarm,
                                ci.n,
                                wasm_leaf_max,
                                adj.as_ref().and_then(|a| a.caller_fns(cs.as_str())),
                                wasm_leaf_callers,
                            );
                            let default_cold = if is_wasm_leaf {
                                limit.min(wasm_leaf_max)
                            } else {
                                limit.min(160)
                            };
                            wasm_cold_explicit.unwrap_or(default_cold)
                        } else {
                            wasm_cold_explicit.unwrap_or(limit)
                        }
                    } else {
                        limit
                    };
                    // The loop-site bonus raised this site's threshold.
                    let mut hot_raised = false;
                    let mut t = if free {
                        limit.saturating_mul(free_mul)
                    } else {
                        cold
                    };
                    // `args` only feeds the bonus/fold/model scoring below —
                    // collect the operand Vec lazily so plain candidates skip
                    // the allocation entirely.
                    let need_args = (bonus > 1 && !ci.dvirt.is_empty())
                        || (fold > 1 && !ci.conds.is_empty())
                        || model;
                    let args = if need_args {
                        Operation::get_op::<CallOp>(op, ctx)
                            .map(|c| c.args(ctx))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    // A constant address feeding an indirect-call param lets
                    // `devirt` make the call direct; a scalar constant feeding a
                    // branch condition folds it. (The old `dv` map's bonuses.)
                    if bonus > 1
                        && ci.dvirt.iter().any(|&i| {
                            args.get(i).is_some_and(|a| {
                                matches!(st.consts.get(*a), Some(ConstVal::Sym { .. }))
                            })
                        })
                    {
                        t = t.max(limit.saturating_mul(bonus));
                    }
                    if fold > 1
                        && !spec
                        && ci
                            .conds
                            .iter()
                            .any(|&i| args.get(i).is_some_and(|a| const_arg(st, a)))
                    {
                        t = t.max(limit.saturating_mul(fold));
                    }
                    let in_loop = if (shape_hint && f.inline_hint) || shape_cap {
                        loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b)
                    } else {
                        false
                    };
                    let comb_shaped = if (shape_hint && f.inline_hint) || (shape_cap && !spec) {
                        is_comb_shaped(&comb_shape, ci, in_loop, switchshape)
                    } else {
                        false
                    };
                    let mut hint_mul = hint;
                    if shape_hint && f.inline_hint {
                        hint_mul = if comb_shaped { hint.min(2) } else { hint };
                    }
                    if hint > 1 && f.inline_hint {
                        t = t.max(limit.saturating_mul(hint_mul));
                    }
                    // PGO: a callsite the profile proves runs is worth
                    // more code growth than a static guess.
                    // `PLIRON_PGO_HEAVY=<k>` (bundle: 256; 0 off): no profile bonus for
                    // a callee that runs more than `k` blocks per call in
                    // the profile. A bonus buys back call overhead, and a
                    // callee that loops for hundreds of blocks per entry
                    // has none worth buying: regex's `follow_epsilons`
                    // (its hottest function, a loop nest) went into
                    // `next_state` and `exec_byte` on the hot/warm bonus
                    // and cost 3.3% instructions (two loop nests sharing
                    // one frame's registers).
                    let heavy = pgo_heavy > 0
                        && site_count.is_some()
                        && st.prof.get(f.op).is_some_and(|p| {
                            let e = p.blocks.first().copied().unwrap_or(0);
                            e > 0 && p.blocks.iter().fold(0u64, |a, &b| a.saturating_add(b)) / e > pgo_heavy
                        });
                    if heavy {
                        pliron_cfg::remark!("inline", sym, cs; "no profile bonus (heavy callee)");
                    }
                    if pgo_warm && !heavy && site_count.is_some_and(|c| c >= 4) {
                        t = t.saturating_add(limit.saturating_mul(2));
                    }
                    // `PLIRON_PGO_HOT=<k>` (opt-in): a call site whose count
                    // reaches the profile's hot count gets `k` times the
                    // base limit (LLVM: 3000 against 225) and is exempt
                    // from the static doubts below (`loopy`, `fanin`, the
                    // per-caller growth budget): the profile says this is
                    // where the time goes. LLVM's whole PGO gain on
                    // pulldown-cmark is this — `parse_line`,
                    // `escape_html_scalar`, `Tree::append` and
                    // `item_to_event` folded into their hot callers.
                    let hot_site = pgo_hot > 0
                        && !heavy
                        && !f.cold
                        && site_count.zip(st.prof_hot).is_some_and(|(c, h)| c >= h);
                    if hot_site {
                        t = t.max(limit.saturating_mul(pgo_hot));
                    }
                    // The callee's size at this site: specialized (`spec`) or raw.
                    let mut spec_sized = |args: &[Value]| {
                        let key: Vec<Option<u128>> = args
                            .iter()
                            .map(|a| match st.consts.get(*a) {
                                Some(ConstVal::Bits(b)) => Some(*b),
                                Some(ConstVal::Zero) => Some(0),
                                _ => None,
                            })
                            .collect();
                        if let Some(&v) = spec_cache.get(cs.as_str()).and_then(|m| m.get(&key)) {
                            return v;
                        }
                        let v = {
                            let mut rs = refsetups.borrow_mut();
                            let setup = rs
                                .entry((ci.op, specmem_env))
                                .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, specmem_env));
                            crate::inline_cost::spec_cost_mem_with(ctx, st, ci.op, args, setup)
                        };
                        spec_cache.entry(cs.clone()).or_default().insert(key, v);
                        v
                    };
                    let specleaf_here = specleaf_mode > 0
                        && !f.cold
                        && ci.nwarm <= usize::from(specleaf_mode >= 2)
                        && ci.n > limit
                        && ci.n <= if specleaf_mode >= 2 { 2000 } else { 1600 }
                        && size <= if specleaf_mode >= 2 { 1200 } else { 600 }
                        && (specleaf_mode < 3
                            || ((f.sret_ty.is_some()
                                || f.exts.params.first() == Some(&crate::state::ArgExt::SRet))
                                && args
                                    .iter()
                                    .skip(1)
                                    .any(|a| const_arg(st, a) || is_alloca_arg(ctx, st, *a))))
                        && !loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b);
                    let mut site_refs: Vec<crate::inline_cost::RefConst> = Vec::new();
                    let specref_here = if specref && !spec && !f.cold && ci.n > limit && ci.n <= specref_max {
                        let refs = if specref_lean {
                            crate::inline_cost::ref_consts_in(
                                ctx,
                                st,
                                &mut specref_images,
                                op,
                                &args,
                                specref_scan,
                                true,
                            )
                        } else {
                            crate::inline_cost::ref_consts(ctx, st, &mut specref_images, op, &args)
                        };
                        if refs.is_empty() {
                            None
                        } else {
                            if specref_lean && ci.nwarm == 0 {
                                site_refs.clone_from(&refs);
                            }
                            let key: Vec<Option<u128>> = args
                                .iter()
                                .map(|a| match st.consts.get(*a) {
                                    Some(ConstVal::Bits(b)) => Some(*b),
                                    Some(ConstVal::Zero) => Some(0),
                                    _ => None,
                                })
                                .collect();
                            let nrefs = refs.len();
                            let sc = if let Some(&v) = specref_cache
                                .get(cs.as_str())
                                .and_then(|m| m.get(&key))
                                .and_then(|m| m.get(&refs))
                            {
                                v
                            } else {
                                let v = {
                                    let mut rs = refsetups.borrow_mut();
                                    let setup = rs
                                        .entry((ci.op, true))
                                        .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, true));
                                    crate::inline_cost::spec_cost_ref_with(ctx, st, ci.op, &args, &refs, setup)
                                };
                                specref_cache
                                    .entry(cs.clone())
                                    .or_default()
                                    .entry(key)
                                    .or_default()
                                    .insert(refs, v);
                                v
                            };
                            let specn = sc.n.saturating_mul(spec_scale) / 100;
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(
                                    target: "pliron::specref",
                                    "{sym} <- {cs}: bytes={nrefs} n={} calls={} warm={} spec={specn} speccalls={}",
                                    ci.n,
                                    ci.ncalls,
                                    ci.nwarm,
                                    sc.ncalls,
                                );
                            }
                            (specn.saturating_mul(100) <= ci.n.saturating_mul(specref_pct)).then_some((specn, sc.ncalls))
                        }
                    } else {
                        None
                    };
                    let probed = probe.iter().any(|p| cs.contains(p));
                    let (sn, scalls) = if let Some(sized) = specref_here {
                        sized
                    } else if spec {
                        let sc = spec_sized(&args);
                        (sc.n.saturating_mul(spec_scale) / 100, sc.ncalls)
                    } else if specmin || specleaf_here {
                        let sc = spec_sized(&args);
                        let specn = sc.n.saturating_mul(spec_scale) / 100;
                        if specn < ci.n {
                            (specn, sc.ncalls)
                        } else {
                            (ci.n, ci.ncalls)
                        }
                    } else {
                        (ci.n, ci.ncalls)
                    };
                    let mut cost = sn;
                    let mut site_save = 0usize;
                    let mut t_withsave = 0usize;
                    let mut loop_bonus_given = false;
                    if model {
                        // `PLIRON_INLINE_WARMCALLW=1`: only calls that can run
                        // on a normal path pay `call_w`. A panic or unwind
                        // call moves no call traffic into the caller; its
                        // ops still count. `Vec::extend_trusted` for
                        // `to_ascii_lowercase` is 317 ops with 6 calls, all
                        // cold: 437 against t=320 kept it a call in html's
                        // `from_iter` (7.5k calls, ~33 instructions each).
                        // `=2`: only for callees with no warm call at all
                        // (a normal-path leaf; blake3's recursive
                        // `compress_subtree_wide` has 7 and was inlined
                        // into its own closures); `=3`: and only when the
                        // ops alone fit the base limit (miniz's `transfer`,
                        // 682 ops, went into the 8.5k-op `decompress`).
                        let waive = match warm_callw {
                            1 => true,
                            2 => ci.nwarm == 0,
                            3 => ci.nwarm == 0 && sn <= limit,
                            _ => false,
                        };
                        let ncalls_w = if waive { scalls.min(ci.nwarm) } else { scalls };
                        cost = sn.saturating_add(ncalls_w.saturating_mul(call_w));
                        if warm_cost && !spec {
                            cost = ci.nwarm_ops.saturating_add(ci.nwarm.saturating_mul(call_w));
                        }
                        // `PLIRON_INLINE_GLUEWARM`: drop glue is priced by its
                        // warm body — the EH scaffold (`_Unwind_Resume`,
                        // `panic_in_cleanup`, exn stores) never executes on a
                        // normal drop, and charging it prices leaf glue out of
                        // exactly the doomed cleanup sites where inlining kills
                        // the temp slot feeding it (regex-syntax's
                        // `visit_class_set_item_post`: `drop_glue<Vec<_>>` at
                        // 74 sites, warm cost 59 vs the cold-site t=64; LLVM
                        // inlines them and calls `__rust_dealloc` directly).
                        if glue_warm && !spec && is_drop_glue(cs) {
                            cost = ci.nwarm_ops.saturating_add(ci.nwarm.saturating_mul(call_w));
                        }
                        let mut save = 0usize;
                        // Cap the use credit at combinator-shaped non-loop
                        // sites, whether or not rustc wrote `#[inline]`. Hot
                        // leaf/memory bodies (tiny-skia's pipeline stages,
                        // hashbrown's rehash, miniz's `transfer`) keep the
                        // legacy credit: it models
                        // real register/slot traffic there, and capping it
                        // recreates the leaf-crate size regression the shape
                        // split is meant to avoid.
                        if shape_cap && !spec && comb_shaped {
                            let fold_save = capped_use_save(
                                args.iter().enumerate().filter_map(|(i, a)| {
                                    const_arg(st, a).then(|| ci.fold.get(i).copied().unwrap_or(0))
                                }),
                                FOLD_USE,
                                FOLD_USE_ARG_CAP,
                                limit / 2,
                            );
                            let mem_save = capped_use_save(
                                args.iter().enumerate().filter_map(|(i, a)| {
                                    (const_arg(st, a) || st.allocas.contains(*a))
                                        .then(|| ci.mem.get(i).copied().unwrap_or(0))
                                }),
                                MEM_USE,
                                MEM_USE_ARG_CAP,
                                limit / 2,
                            );
                            save = fold_save.saturating_add(mem_save);
                        } else {
                            for (i, a) in args.iter().enumerate().filter(|_| !spec) {
                                if const_arg(st, a) {
                                    save = save.saturating_add(
                                        FOLD_USE * ci.fold.get(i).copied().unwrap_or(0) as usize,
                                    );
                                }
                                if const_arg(st, a) || st.allocas.contains(*a) {
                                    save = save.saturating_add(
                                        MEM_USE * ci.mem.get(i).copied().unwrap_or(0) as usize,
                                    );
                                }
                            }
                        }
                        t = t.saturating_add(save);
                        site_save = save;
                        t_withsave = t;
                        if f.cold {
                            cost = cost.saturating_mul(COLD_W);
                        }
                        // `PLIRON_INLINE_WARMCALLS=1`: gate on the warm calls
                        // only; `=3` (default): a call-carrier over
                        // `loop_calls` total calls still qualifies when its
                        // warm calls fit, its warm body alone scores under
                        // the loop-bonus budget `limit + limit*LOOP/4` — the
                        // warm body is the per-iteration code the bonus pays
                        // for, so it may spend it (num-bigint-dig's
                        // `mac_digit`, 352 warm ops, is LLVM-inlined into its
                        // multiply loops); the cold scaffolding a call-carrier
                        // trails stays outside that bound — and total growth
                        // stays under the `fanin` bound. `PLIRON_INLINE_LOOP=0`
                        // restores the old base-limit warm-body bound.
                        let leafish =
                            (if warm_gate { ci.nwarm } else { ci.ncalls }) <= loop_calls;
                        let warm_leaf = warm_fanin
                            && !leafish
                            && ci.nwarm <= loop_calls
                            && ci.nwarm_ops <= warm_ops_bound(limit, lb)
                            && fanin > 0
                            && adj
                                .as_ref()
                                .and_then(|a| a.callers(cs.as_str()))
                                .is_some_and(|n| {
                                    sn.saturating_mul(n) <= t.saturating_mul(fanin)
                                });
                        if (leafish || warm_leaf)
                            && loops
                                .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                .contains(&b)
                        {
                            t = t.saturating_add(limit * lb / 4);
                            loop_bonus_given = true;
                        }
                        if pair > 0
                            && !f.always_inline
                            && !f.cold
                            && adj.as_ref().is_some_and(|a| {
                                !a.taken.contains(cs.as_str())
                                    && a
                                        .callers_of
                                        .get(cs.as_str())
                                        .is_some_and(|v| v.len() <= pair)
                            })
                        {
                            t = t.saturating_mul(pair_mul);
                        }
                        t = t.min(limit.saturating_mul(MAX_T));
                        if free {
                            // Net global growth is ~0 — the callee's out-of-line
                            // copy dies — so nested calls and coldness aren't
                            // charged; `cap` still bounds the caller's size.
                            cost = sn;
                        }
                    } else if hot > 1
                        && (ci.ncalls <= 2
                            || (hot_warm != 0
                                && warm_loop_leafish(ci.nwarm, ci.nwarm_ops, ci.fp, limit, lb, loop_calls)
                                && adj
                                    .as_ref()
                                    .and_then(|a| a.caller_fns(cs.as_str()))
                                    .is_some_and(|n| {
                                        sn.saturating_mul(n) <= t.saturating_mul(hot_warm)
                                    })))
                        && (hot_cap == 0
                            || cost <= hot_cap_min
                            || st.inline_hot_copies.get(sym.as_str()).and_then(|m| m.get(cs.as_str())).copied().unwrap_or(0)
                                + hot_add.get(cs.as_str()).copied().unwrap_or(0)
                                < hot_cap)
                        && loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b)
                    {
                        // Small mode keeps the flat rule everywhere except a
                        // callsite in a loop: it runs the callee once per
                        // iteration, so up to `hot`x the limit is worth it
                        // (std `hash_one` into hashbrown's probe loop).
                        // Leaf-ish bodies only — a callee that still carries
                        // many calls of its own (`try_fold` folds, ~5 calls)
                        // just moves that call traffic into the loop and
                        // regressed `tokenize` ~30% at `hot=2`.
                        t = t.max(limit.saturating_mul(hot));
                        hot_raised = true;
                    } else if wasm_loopbase
                        && ci.nwarm <= wasm_loopwarm
                        && loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b)
                    {
                        // Warm-leaf loop sites (e.g. `Chars::next` with 3 cold
                        // panic calls and 0 warm calls, `from_ascii_bytes_radix_impl`
                        // with 4 cold calls and 0 warm calls) keep the base wasm
                        // limit even when non-loop sites use the tighter `wasm_cold`
                        // cap, without letting call-heavy parser/visitor dispatchers
                        // inline inside `while` loops in regex-wasm.
                        t = t.max(limit);
                    }
                    // A callee with landing pads may go into an invoke whose pad is a
                    // cleanup: its `_Unwind_Resume` becomes an invoke of that pad. Into
                    // a catch pad only under `PLIRON_INLINE_EHCATCH`: unwinder phase 1
                    // must see the catch from the callee's own pads, so the clone's
                    // invokes take the site's catch action (`inline_call_impl`).
                    let eh_block = ci.eh
                        && st
                            .invokes.get(op)
                            .is_some_and(|&(_, catch)| if catch { !(eh_catch && eh_invoke) } else { !eh_invoke });
                    // `PLIRON_INLINE_LOOPYHINT=1` (opt-in): the `loopy`
                    // gate also covers `#[inline]` callees. core's
                    // `eq_ignore_ascii_case_simple` is `#[inline]` +
                    // carries a loop: pasting it into `LocalName::eq`
                    // (and onward into `Stack::pop_up_to`'s scan loop)
                    // unrolls ~30 live byte values into the loop's frame
                    // and spills; LLVM keeps it a call. inlinehint raises
                    // LLVM's threshold too but doesn't force the inline.
                    let is_wasm_leaf = wasm_leaf_ok(
                        wasm_leaf,
                        ci.nwarm,
                        ci.n,
                        wasm_leaf_max,
                        adj.as_ref().and_then(|a| a.caller_fns(cs.as_str())),
                        wasm_leaf_callers,
                    );
                    let loopy = (small || loopy_native)
                        && loopy_min > 0
                        && !hot_site
                        && !free
                        && !(f.inline_hint && !loopy_hint)
                        && !is_wasm_leaf
                        && ci.n > loopy_min
                        && !loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b)
                        && callee_has_loop(ctx, st, &mut has_loop, cs, ci.op);
                    // `PLIRON_INLINE_SCCLIMIT=1`: a callee on the caller's own
                    // recursion cycle gets the base limit and no bonuses.
                    // Every level of the recursion pays the inlined body's
                    // frame: `walk_expr` took `visit_expr` (with
                    // `check_tail_call` already inside) at 27 sites.
                    if scc_limit && !f.always_inline && scc.get(&sym).is_some_and(|c| scc.get(cs) == Some(c)) {
                        t = t.min(limit);
                        cost = cost.max(ci.n);
                    }
                    // `PLIRON_INLINE_DUPCOST=1`: the k-th copy of one callee in
                    // one caller costs k times its size, so a fat callee
                    // isn't pasted at every site of a big `match`. Callees
                    // no bigger than a call are exempt.
                    if dupcost && !f.always_inline && ci.n > limit / 8 {
                        cost = cost.saturating_mul(copies.get(cs).copied().unwrap_or(0) + 1);
                    }
                    // `PLIRON_INLINE_COLD=1`: a site in a block that can't
                    // reach a `return` (panics, diverging calls, unwinding)
                    // gets LLVM's cold-callsite ratio (45 of 225) of the
                    // limit: it runs at most once per frame, and its body
                    // would grow the frame on every path.
                    if cold_sites
                        && !f.always_inline
                        && doomed.get_or_insert_with(|| doomed_blocks(ctx, st, caller)).contains(&b)
                    {
                        t = t.min(limit / 5);
                    }
                    if droplim > 0
                        && !free
                        && !f.always_inline
                        && is_drop_glue(cs)
                    {
                        t = t.min(droplim);
                    }
                    if trampoline
                        && !free
                        && !hot_site
                        && !f.always_inline
                        && trampoline_cap(
                            &sym,
                            size,
                            adj.as_ref().is_some_and(|a| a.taken.contains(cs)),
                            ci.n,
                            limit,
                        )
                    {
                        t = t.min(limit);
                    }
                    // After the `DROPLIM` cap: a floor under it.
                    if glue_t > 0 && !f.always_inline && !f.cold && is_drop_glue(cs) {
                        t = t.max(glue_t);
                    }
                    // `PLIRON_INLINE_PROBE`: the callee is free here, whatever
                    // the cost rules above made of it.
                    if probed {
                        cost = 0;
                    }
                    // `PLIRON_INLINE_LEAN`: a wrapper passes the score.
                    let mut lean_n = usize::MAX;
                    // What the callee's own wrappers added to its lean
                    // count (`PLIRON_INLINE_LEAN_DISC`).
                    let (lean_dn, lean_dc) = if lean_disc {
                        st.lean_discount.get(&ci.op).map_or((0, 0), |d| (d[3], d[4]))
                    } else {
                        (0, 0)
                    };
                    let mut lean_calls = 0usize;
                    // `PLIRON_INLINE_LEAN_FANIN`: the score passes and `fanin`
                    // would refuse (the rule below, on the same numbers).
                    let fanin_bites = match lean_fanin {
                        0 => false,
                        1 => {
                            cost <= t
                                && fanin > 0
                                && !free
                                && !hot_site
                                && !f.always_inline
                                && adj
                                    .as_ref()
                                    .and_then(|a| a.callers(cs.as_str()))
                                    .is_some_and(|n| sn.saturating_mul(n) > t.saturating_mul(fanin))
                        }
                        _ => true,
                    };
                    let mut lean = lean_k > 0
                        && !f.cold
                        && (cost > t || lean_dn + lean_dc > 0 || fanin_bites)
                        && !(lean_warm
                            && !(lean_warm_drop && is_drop_glue(cs))
                            && doomed.get_or_insert_with(|| doomed_blocks(ctx, st, caller)).contains(&b))
                        && {
                        // Only `lean_n <= lean_k && lean_calls <= 1` is asked:
                        // a walk that proves the callee over stops early and
                        // is remembered as a bound (`lean_over`).
                        let (nmax, cmax) = (lean_k.saturating_add(lean_dn), 1usize.saturating_add(lean_dc));
                        let lc = if let Some(&v) = lean_memo.get(cs) {
                            Some(v)
                        } else if lean_over.get(cs).is_some_and(|&(n, c)| nmax <= n && cmax <= c) {
                            None
                        } else {
                            let mut rs = refsetups.borrow_mut();
                            let setup = rs
                                .entry((ci.op, specmem_env))
                                .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, specmem_env));
                            let v = crate::inline_cost::lean_cost_le_with(ctx, st, ci.op, &lean_pure, nmax, cmax, setup);
                            match v {
                                Some(v) => {
                                    lean_memo.insert(cs.clone(), v);
                                }
                                None => {
                                    lean_over.insert(cs.clone(), (nmax, cmax));
                                }
                            }
                            v
                        };
                        match lc {
                            Some(lc) => {
                                lean_n = lc.n.saturating_sub(lean_dn);
                                lean_calls = lc.ncalls.saturating_sub(lean_dc);
                                lean_n <= lean_k && lean_calls <= 1
                            }
                            None => false,
                        }
                    };
                    if lean && cost > t {
                        t = cost;
                    }
                    // `PLIRON_INLINE_LEANCOST`: scored by its lean size.
                    let mut leancost = false;
                    if let Some(w) = leancost_w
                        && !lean
                        && !f.cold
                        && cost > t
                        && ci.nwarm <= w
                        && ci.fp >= leancost_fp
                    {
                        let lc = if let Some(&v) = lean_memo.get(cs) {
                            v
                        } else {
                            let v = crate::inline_cost::lean_cost(ctx, st, ci.op, &lean_pure);
                            lean_memo.insert(cs.clone(), v);
                            v
                        };
                        lean_n = lc.n;
                        if lc.n <= t && lc.n.saturating_mul(100) <= ci.n.saturating_mul(leancost_pct) {
                            leancost = true;
                            t = cost;
                        }
                    }
                    // `PLIRON_INLINE_TWOPASS`: two-pass refined cost model
                    // (Pass 1 raw filter, Pass 2 `inline_cost::lean_cost` with
                    // warm-only call weights and re-anchored threshold).
                    let mut grow = sn;
                    let mut eff_sn = sn;
                    let eff_t = t;
                    let mut twopass_active = false;
                    let mut twopass_hit = false;
                    if twopass_cap > 0
                        && !free
                        && !f.always_inline
                        && !f.cold
                        && !lean
                        && !leancost
                        && ci.n <= limit.saturating_mul(twopass_cap)
                        && (twopass_mode == 2 || cost > t)
                    {
                        // `PLIRON_INLINE_SMALLSLOT_LEAF=1`: the small-slot
                        // discount only for a callee with no warm call.
                        if smallslot_leaf {
                            crate::inline_cost::SMALLSLOT_GATE.with(|g| g.set(ci.nwarm == 0));
                        }
                        let lc = if twopass_spec
                            && args
                                .iter()
                                .any(|a| matches!(st.consts.get(*a), Some(ConstVal::Bits(_) | ConstVal::Zero)))
                        {
                            let key: Vec<Option<u128>> = args
                                .iter()
                                .map(|a| match st.consts.get(*a) {
                                    Some(ConstVal::Bits(b)) => Some(*b),
                                    Some(ConstVal::Zero) => Some(0),
                                    _ => None,
                                })
                                .collect();
                            if let Some(&v) = twopass_spec_cache.get(cs.as_str()).and_then(|m| m.get(&key)) {
                                v
                            } else {
                                let v = {
                                    let mut rs = refsetups.borrow_mut();
                                    let setup = rs
                                        .entry((ci.op, true))
                                        .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, true));
                                    crate::inline_cost::clean_cost_ref_with(
                                        ctx,
                                        st,
                                        ci.op,
                                        &args,
                                        &lean_pure,
                                        &[],
                                        setup,
                                        !twopass_keep_slotmem,
                                    )
                                };
                                twopass_spec_cache.entry(cs.clone()).or_default().insert(key, v);
                                v
                            }
                        } else if twopass_keep_slotmem || twopass_spec {
                            // Use internal store-to-load forwarding (`specmem`)
                            // whenever `TWOPASS_SPEC=1`, even with no callsite
                            // constant/alloca args: rustc's MIR lowering leaves
                            // fresh local-state initializers (`RandomState::
                            // hash_one`'s `len = 0` + 4x72 B state copies)
                            // behind memory, pricing it 753 vs 143 ops.
                            if let Some(&v) = twopass_memo.get(cs) {
                                v
                            } else {
                                let sm = specmem_env || twopass_spec;
                                let v = {
                                    let mut rs = refsetups.borrow_mut();
                                    let setup = rs
                                        .entry((ci.op, sm))
                                        .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, sm));
                                    crate::inline_cost::clean_cost_ref_with(
                                        ctx,
                                        st,
                                        ci.op,
                                        &[],
                                        &lean_pure,
                                        &[],
                                        setup,
                                        !twopass_keep_slotmem,
                                    )
                                };
                                twopass_memo.insert(cs.clone(), v);
                                v
                            }
                        } else if let Some(&v) = lean_memo.get(cs) {
                            v
                        } else {
                            let v = crate::inline_cost::lean_cost(ctx, st, ci.op, &lean_pure);
                            lean_memo.insert(cs.clone(), v);
                            v
                        };
                        if smallslot_leaf {
                            crate::inline_cost::SMALLSLOT_GATE.with(|g| g.set(false));
                        }
                        let eff_calls = if twopass_nonoret {
                            lc.ncalls.saturating_sub(lc.noret_calls)
                        } else {
                            lc.ncalls
                        };
                        let wc = twopass_warmcall
                            || (twopass_zero_warm
                                && ci.nwarm == 0
                                && if twopass_zw_warmops {
                                    ci.nwarm_ops <= limit
                                } else {
                                    ci.n <= limit
                                });
                        let rc = twopass_score(lc.n, eff_calls, ci.nwarm, wc, twopass_callw);
                        // PLIRON (`PLIRON_INLINE_TWOPASS_WARMLEAF=1`, opt-in):
                        // Pass 1's `warm_leaf` loop-bonus check ran on raw
                        // uncleaned `ci.nwarm_ops` and raw `sn`, penalizing
                        // warm-call-sparse loop helpers whose raw IR is bloated
                        // by alloca/lifetime/br scaffolding (e.g. pulldown-cmark
                        // `scan_containers` 581->295 lean, `scan_code_fence`
                        // 991->182 lean). Re-evaluate `warm_leaf` using the
                        // already-computed clean `lc.n`.
                        let mut t_for_tp = t;
                        if twopass_warmleaf
                            && twopass_mode == 2
                            && model
                            && warm_fanin
                            && !loop_bonus_given
                            && ci.nwarm <= loop_calls
                            && lc.n <= warm_ops_bound(twopass_t, lb)
                            && fanin > 0
                            && adj
                                .as_ref()
                                .and_then(|a| a.callers(cs.as_str()))
                                .is_some_and(|n| lc.n.saturating_mul(n) <= t.saturating_mul(fanin))
                            && loops
                                .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                .contains(&b)
                        {
                            t_for_tp = t.saturating_add(limit * lb / 4).min(limit.saturating_mul(MAX_T));
                        }
                        // What the caps since the savings took off `t`.
                        let capped = t_withsave.saturating_sub(t);
                        let mut rt = twopass_threshold(
                            t_for_tp,
                            if capsave { site_save.saturating_sub(capped) } else { site_save },
                            limit,
                            twopass_t,
                            twopass_mode == 2 && twopass_nosave,
                        );
                        if twopass_rt_cap > 0
                            && eff_calls > 0
                            && !loops
                                .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                .contains(&b)
                        {
                            rt = rt.min(twopass_t.saturating_mul(twopass_rt_cap));
                        }
                        if twopass_mode == 2 {
                            twopass_active = true;
                            twopass_hit = true;
                            lean_n = lc.n;
                            cost = rc;
                            t = rt;
                            if !twopass_fanin_raw {
                                eff_sn = lc.n;
                            }
                            // Keep `eff_t` at the unscaled `t` budget for `fanin`:
                            // scaling it down to `rt` (0.53x at T=170) falsely
                            // rejected pure-SIMD leaves like `tiny_skia`'s
                            // `u16x16::{add,mul}` (133->114, 149->130; +25% ins).
                            grow = lc.n;
                        } else if rc <= rt {
                            twopass_active = true;
                            twopass_hit = true;
                            lean_n = lc.n;
                            t = cost;
                            if !twopass_fanin_raw {
                                eff_sn = lc.n;
                            }
                            grow = lc.n;
                        }
                    }
                    // `PLIRON_INLINE_LEAN_TP`: the wrapper test also runs for
                    // a callee that passed the raw score and that the
                    // two-pass rescore (mode 2) refuses. The waiver above
                    // runs only where the raw score failed, so a wrapper
                    // raw scoring let through and mode 2's scaled threshold
                    // turned down kept its call (tokio's `Result::unwrap_or`
                    // dropping its unused `Poll<RestoreOnPending>` default:
                    // 8 lean ops, one call, 28 against 23).
                    // `=2`: only where the site passes the callee constants by
                    // reference (`ref_consts_in`: the default built in a slot).
                    // `=3`: only where the first argument is a caller slot of
                    // at most 16 bytes (the inline is what lets sroa split it).
                    if lean_tp > 0
                        && twopass_active
                        && twopass_mode == 2
                        && !lean
                        && !leancost
                        && cost > t
                        && lean_k > 0
                        && !f.cold
                        && !(lean_warm
                            && !(lean_warm_drop && is_drop_glue(cs))
                            && doomed.get_or_insert_with(|| doomed_blocks(ctx, st, caller)).contains(&b))
                        && (lean_tp == 1
                            || lean_tp == 3
                                && args.first().is_some_and(|a| st.allocas.get(*a).is_some_and(|&(sz, _)| sz <= 16))
                            || lean_tp == 2
                                && !crate::inline_cost::ref_consts_in(
                                ctx,
                                st,
                                &mut specref_images,
                                op,
                                &args,
                                specref_scan,
                                true,
                            )
                            .is_empty())
                    {
                        let (nmax, cmax) = (lean_k.saturating_add(lean_dn), 1usize.saturating_add(lean_dc));
                        let lc = if let Some(&v) = lean_memo.get(cs) {
                            Some(v)
                        } else if lean_over.get(cs).is_some_and(|&(n, c)| nmax <= n && cmax <= c) {
                            None
                        } else {
                            let mut rs = refsetups.borrow_mut();
                            let setup = rs
                                .entry((ci.op, specmem_env))
                                .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, specmem_env));
                            let v = crate::inline_cost::lean_cost_le_with(ctx, st, ci.op, &lean_pure, nmax, cmax, setup);
                            match v {
                                Some(v) => {
                                    lean_memo.insert(cs.clone(), v);
                                }
                                None => {
                                    lean_over.insert(cs.clone(), (nmax, cmax));
                                }
                            }
                            v
                        };
                        if let Some(lc) = lc {
                            let ln = lc.n.saturating_sub(lean_dn);
                            let lcalls = lc.ncalls.saturating_sub(lean_dc);
                            if ln <= lean_k && lcalls <= 1 {
                                if verbose && pliron_cfg::tracing_on() {
                                    tracing::debug!(target: "pliron::inline", "lean_tp {sym} <- {cs}: lean={ln} cost={cost} t={t}");
                                }
                                lean = true;
                                lean_n = ln;
                                lean_calls = lcalls;
                                t = cost;
                            }
                        }
                    }
                    // `PLIRON_INLINE_SPECREF_LEAN`: scored by its lean size
                    // with the site's by-reference constants folded. The
                    // caller's growth budget is charged that size too
                    // (`grow`): the hot sites sit in callers that have
                    // already taken the combinators around them.
                    if !site_refs.is_empty() && !lean && !leancost && cost > t {
                        let key: Vec<Option<u128>> = args
                            .iter()
                            .map(|a| match st.consts.get(*a) {
                                Some(ConstVal::Bits(b)) => Some(*b),
                                Some(ConstVal::Zero) => Some(0),
                                _ => None,
                            })
                            .collect();
                        let with = if let Some(&v) = specref_lean_cache
                            .get(cs.as_str())
                            .and_then(|m| m.get(&key))
                            .and_then(|m| m.get(&site_refs))
                        {
                            v
                        } else {
                            let v = {
                                let mut rs = refsetups.borrow_mut();
                                let setup = rs
                                    .entry((ci.op, true))
                                    .or_insert_with(|| crate::inline_cost::ref_setup(&*ctx, st, ci.op, true));
                                crate::inline_cost::lean_cost_ref_with(ctx, st, ci.op, &args, &lean_pure, &site_refs, setup).n
                            };
                            specref_lean_cache
                                .entry(cs.clone())
                                .or_default()
                                .entry(key)
                                .or_default()
                                .insert(std::mem::take(&mut site_refs), v);
                            v
                        };
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(
                                target: "pliron::specref",
                                "{sym} <- {cs}: lean={with} n={} cost={cost} t={t}",
                                ci.n,
                            );
                        }
                        if with <= t {
                            lean_n = with;
                            leancost = true;
                            t = cost;
                            eff_sn = with;
                            grow = with;
                        }
                    }
                    // `#[inline(always)]` skips the score like LLVM's
                    // AlwaysInliner (`PLIRON_INLINE_ALWAYS=0` restores it; the
                    // caller `cap` and the recursion/EH rules still apply).
                    // blake3's 9k-op `compress_pre` scored past even the free
                    // x10 threshold, so `compress_in_place` called it and
                    // spilled the whole state through memory every block.
                    // Tiny straight-line zero-call non-cold leaves (e.g. `f32x8::mul`
                    // = 44 raw pliron ops across 3 `br`-chained blocks after inlining
                    // `f32x4::mul` -> 2 `mulps` instructions) are smaller inlined than
                    // the call + spill overhead they replace; never reject on `fanin`
                    // or `growth`.
                    let tiny_leaf = ci.ncalls == 0
                        && !f.cold
                        && sn <= 80
                        && blocks_iter(ctx, ci.op).all(|bb| {
                            bb.deref(ctx).get_tail().is_none_or(|t| {
                                !Operation::is_op::<CondBrOp>(t, ctx)
                                    && !Operation::is_op::<SwitchOp>(t, ctx)
                            })
                        });
                    let tf_leaf = tf_intr_hint
                        && caller_tf != 0
                        && ci.ncalls == 0
                        && !ci.eh
                        && ci.n <= 80;
                    if always_only && !f.always_inline && !tf_leaf {
                        continue;
                    }
                    let tf_wrap = always_tf
                        && always_only
                        && f.always_inline
                        && f.target_features == 0
                        && caller_tf != 0
                        && tf_blocked.contains(cs.as_str());
                    let eff_cap = if tf_leaf || tf_wrap {
                        cap.saturating_mul(16)
                    } else {
                        cap
                    };
                    // `probed` again here: the two-pass and lean rules above
                    // re-derive `cost`, which undid the probe's zero.
                    let why = if cost > t && !probed && !(always_all && f.always_inline) {
                        "reject (score)"
                    } else if loopy {
                        "reject (loopy)"
                    } else if eh_block {
                        "reject (eh)"
                    } else if ci.op == caller || st.calls[op].fn_ty != f.ty {
                        "reject (self/fnty)"
                    } else if hist && on_chain(st, op, ci.op) {
                        "reject (recursive)"
                    } else if recx && scc.get(cs).is_some_and(|&c| chain_in_scc(st, op, &op_scc, c)) {
                        "reject (rec-chain)"
                    } else if scc_rule
                        && st.inline_hist.contains(op)
                        && scc.get(cs).is_some_and(|c| scc.get(&sym) == Some(c))
                    {
                        "reject (scc)"
                    } else if smallscc
                        && !f.always_inline
                        && (scc.get(cs).is_some_and(|c| scc.get(&sym) == Some(c))
                            || self_rec.contains(cs))
                    {
                        "reject (small-scc)"
                    } else if size + ci.n > eff_cap {
                        "reject (cap)"
                    } else if v8cap > 0
                        && !f.always_inline
                        && !free
                        && adj
                            .as_ref()
                            .and_then(|a| a.callers_of.get(sym.as_str()))
                            .is_some_and(|v| v.len() >= v8cap_sites)
                        && {
                            let (cl, ccalls) = *caller_lean.get_or_insert_with(|| {
                                let c = crate::inline_cost::lean_cost(ctx, st, caller, &lean_pure);
                                (c.n, c.ncalls)
                            });
                            let ce = if let Some(&v) = lean_memo.get(cs) {
                                v.n
                            } else {
                                let v = crate::inline_cost::lean_cost(ctx, st, ci.op, &lean_pure);
                                lean_memo.insert(cs.clone(), v);
                                v.n
                            };
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::inline", "v8cap {sym} <- {cs}: caller lean={cl} calls={ccalls} callee lean={ce}");
                            }
                            // A call-dense caller is a dispatcher, not a leaf:
                            // keeping it small only moves its callees into
                            // each of its callers (dragon's `mul_pow10`).
                            ccalls <= v8cap_calls
                                && cl <= v8cap
                                && cl + ce > v8cap
                                && ce > v8cap_tiny
                                && ce <= v8cap
                        }
                    {
                        "reject (v8cap)"
                    } else if fanin > 0
                        && !free
                        && !hot_site
                        && !lean
                        && !tiny_leaf
                        && !f.always_inline
                        && adj
                            .as_ref()
                            .and_then(|a| a.callers(cs.as_str()))
                            .is_some_and(|n| eff_sn.saturating_mul(n) > eff_t.saturating_mul(fanin))
                        && !loops
                            .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                            .contains(&b)
                    {
                        "reject (fanin)"
                    } else if model
                        && !free
                        && !hot_site
                        && !lean
                        && !tiny_leaf
                        && !f.always_inline
                        && grown + grow
                            > if ci.nwarm == 0
                                && !f.cold
                                && ci.n <= limit
                                && ((f.inline_hint
                                    && ci.n <= 200
                                    && ci.op
                                        .deref(ctx)
                                        .get_region(ctx, 0)
                                        .deref(ctx)
                                        .iter(ctx)
                                        .nth(1)
                                        .is_none())
                                    || loops
                                        .get_or_insert_with(|| loop_blocks(ctx, st, caller))
                                        .contains(&b))
                            {
                                growth.saturating_mul(4)
                            } else if twopass_active && twopass_mode == 2 {
                                twopass_growth
                            } else {
                                growth
                            }
                    {
                        "reject (growth)"
                    } else if wasm_growth > 0
                        && !free
                        && !hot_raised
                        && !f.always_inline
                        && grown + sn > wasm_growth
                    {
                        "reject (wasm-growth)"
                    } else if maxdup > 0
                        && !f.always_inline
                        && dup.get(cs).copied().unwrap_or(0) >= maxdup
                    {
                        "reject (dup)"
                    } else {
                        if let Some((cl, _)) = caller_lean.as_mut() {
                            let ce = if let Some(&v) = lean_memo.get(cs) {
                                v.n
                            } else {
                                let v = crate::inline_cost::lean_cost(ctx, st, ci.op, &lean_pure);
                                lean_memo.insert(cs.clone(), v);
                                v.n
                            };
                            *cl += ce;
                        }
                        if (model && !free && !lean && !f.always_inline)
                            || (wasm_growth > 0 && !free && !hot_raised && !f.always_inline)
                        {
                            grown += grow;
                        }
                        if maxdup > 0 {
                            if let Some(v) = dup.get_mut(cs.as_str()) {
                                *v += 1;
                            } else {
                                dup.insert(cs.clone(), 1);
                            }
                        }
                        if once1 && free && !f.always_inline && !free_used.contains(cs.as_str()) {
                            free_used.insert(cs.clone());
                        }
                        if (once_oneloop || (once_mode == "1" && ci.n > 500))
                            && free
                            && !f.always_inline
                            && callee_has_loop(ctx, st, &mut has_loop, cs, ci.op)
                        {
                            took_loop = true;
                        }
                        if dupcost {
                            if let Some(v) = copies.get_mut(cs.as_str()) {
                                *v += 1;
                            } else {
                                copies.insert(cs.clone(), 1);
                            }
                        }
                        if hot_cap > 0 && hot_raised && cost > limit {
                            if let Some(v) = hot_add.get_mut(cs.as_str()) {
                                *v += 1;
                            } else {
                                hot_add.insert(cs.clone(), 1);
                            }
                        }
                        size += if tf_leaf { 1 } else { ci.n };
                        // The callee's own discount moves into the caller
                        // with its body; a wrapper adds what it has beyond
                        // the call it replaces.
                        let mut d = st.lean_discount.get(&ci.op).copied().unwrap_or([0; 5]);
                        if lean {
                            d[0] += ci.n.saturating_sub(1);
                            d[1] += ci.ncalls.saturating_sub(1);
                            d[2] += ci.nwarm.saturating_sub(1);
                            if lean_disc {
                                d[3] += lean_n.saturating_sub(1);
                                d[4] += lean_calls.saturating_sub(1);
                            }
                        }
                        if leancost || (twopass_hit && twopass_mode != 2) {
                            // Its caller is scored as what it absorbed.
                            d[0] += ci.n.saturating_sub(lean_n);
                        }
                        if d != [0; 5] {
                            lean_add.push(d);
                        }
                        sites.push((op, ci.op, cs.clone()));
                        "accept"
                    };
                    if why != "accept" {
                        pliron_cfg::remark!("inline", sym, cs; "{why} n={} calls={} warm={}/{} fp={} cost={cost} t={t} size={size} cap={cap} grown={grown} growth={growth} lean={}",
                            ci.n, ci.ncalls, ci.nwarm, ci.nwarm_ops, ci.fp, if lean_n == usize::MAX { -1 } else { lean_n as i64 });
                    }
                    if verbose {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::inline", "inline {}: {sym} -> {cs}: n={} calls={} warm={}/{} cost={cost} t={t}: {why} [lean={} single={} local={} taken={} callers={} rec={} used={} guard={free_guard} dv={devirt_site}/{:?} size={size}]",
                                st.cgu, ci.n, ci.ncalls, ci.nwarm, ci.nwarm_ops,
                                if lean_n == usize::MAX { -1 } else { lean_n as i64 },
                                single.contains(cs), f.linkage == Linkage::Local,
                                adj.as_ref().is_some_and(|a| a.taken.contains(cs.as_str())),
                                adj.as_ref().and_then(|a| a.callers(cs.as_str())).unwrap_or(0),
                                rec_caller, free_used.contains(cs.as_str()),
                                ci.dvirt
                            )
                        };
                    }
                }
            }
            t_scan += t0.elapsed().as_secs_f64() * 1e3;
            t0 = std::time::Instant::now();
            if sites.is_empty() {
                break;
            }
            if !caller_shape_checked {
                caller_shape_checked = true;
                if !comb_shape.contains_key(&caller) {
                    let (nwarm, nwarm_ops, eh) = body_shape_facts(ctx, st, caller);
                    record_shape_bits(&mut comb_shape, caller, nwarm, nwarm_ops, eh);
                }
            }
            for (cs, k) in hot_add {
                *st.inline_hot_copies.entry(sym.to_string()).or_default().entry(cs).or_default() += k;
            }
            if !lean_add.is_empty() {
                let e = st.lean_discount.entry(caller).or_default();
                for d in &lean_add {
                    for k in 0..5 {
                        e[k] += d[k];
                    }
                }
            }
            for (call, callee, cs) in sites {
                let tags = tagcache
                    .entry(callee)
                    .or_insert_with(|| callee_tags(&*ctx, st, callee));
                // `PLIRON_INLINE_MOVE`: the sweep below erases `cs` right
                // after this inline, so its body moves here instead of
                // being cloned and freed.
                let mv = inline_move
                    && st.deadfree
                    && tags.movable
                    && adj.as_ref().is_some_and(|a| erased_after_inline(ctx, st, a, &sym, &cs, tags))
                    && blocks(ctx, callee) == tags.src;
                if mv && inline_move_check {
                    let fresh = callee_tags(&*ctx, st, callee);
                    assert!(
                        fresh.src == tags.src && fresh.ops == tags.ops && fresh.vals == tags.vals
                            && fresh.blocks == tags.blocks && fresh.call_ops == tags.call_ops,
                        "PLIRON_INLINE_MOVE_CHECK: stale tags for {cs} in {sym}"
                    );
                }
                let moved = mv.then_some((callee, tags.ob.2));
                if mv && verbose {
                    tracing::debug!(target: "pliron::inline", "inline {}: {sym} -> {cs}: move {} ops", st.cgu, tags.ob.2);
                }
                let (b, mut news) =
                    inline_call(ctx, st, &mut rw, call, callee, &cs, &sym, tags, mv);
                // `news[0]` is the split continuation (follows `b` in region
                // order); the rest are callee clones appended at region end.
                pending.or_default(b).push(news.remove(0).0);
                for (nb, calls) in news {
                    if let Some(calls) = calls {
                        clone_calls.insert(nb, calls);
                    }
                    blklist.push(nb);
                }
                if let Some(a) = adj.as_mut() {
                    a.inlined(ctx, st, &sym, &cs, &tags.call_ops);
                }
                // `PLIRON_XCGU_OUTCOME`: one branch per inline event when off.
                if st.xcgu_out.is_some() {
                    let caller_copy = st.xcgu_made.contains(sym.as_str());
                    st.xcgu_out.as_ref().unwrap().borrow_mut().note_inline(&cs, &sym, caller_copy);
                }
                // `PLIRON_DEADFREE=1`: a local callee whose last call was
                // just inlined is freed now, as LLVM's inliner deletes it,
                // so the clones still to come reuse its arena slots instead
                // of growing the arena (syn's CGUs were 4x their lowered
                // size at publish, 43% of it bodies nothing called).
                // Its own calls stop counting, which can free its callees.
                if st.deadfree
                    && let Some(a) = adj.as_mut()
                {
                    let mut work = vec![cs.clone()];
                    let mut erased_moved = moved.is_none();
                    while let Some(c) = work.pop() {
                        if c == sym
                            || a.taken.contains(c.as_str())
                            || a.callers_of.get(c.as_str()).is_some_and(|v| !v.is_empty())
                            || st.dead_fns.contains(c.as_str())
                        {
                            continue;
                        }
                        let Some(f) = st.funcs.get(c.as_str()) else { continue };
                        let was_moved = moved.is_some_and(|m| m.0 == f.op);
                        if f.linkage != Linkage::Local || !(was_moved || has_body(ctx, f.op)) {
                            continue;
                        }
                        let fop = f.op;
                        let mlist: Vec<String> = match tagcache.get(&fop) {
                            Some(t) => t
                                .call_ops
                                .iter()
                                .filter_map(|&(_, o)| direct_callee(ctx, st, o).cloned())
                                .collect(),
                            None => callees(ctx, st, &c),
                        };
                        for m in mlist {
                            if a.remove_site(m.as_str(), c.as_str()) {
                                a.solo_note(st, &c, &m, false);
                            }
                            work.push(m);
                        }
                        tagcache.remove(&fop);
                        refsetups.borrow_mut().remove(&(fop, specmem_env));
                        refsetups.borrow_mut().remove(&(fop, true));
                        if verbose && c == cs && !was_moved {
                            let t = tagcache.get(&fop);
                            tracing::debug!(target: "pliron::inline", "inline {}: {sym} -> {cs}: cloned-then-erased movable={:?} n={}",
                                st.cgu, t.map(|t| t.movable), t.map_or(0, |t| t.ob.2));
                        }
                        freed_ops += erase_body(ctx, fop);
                        if was_moved {
                            // The ops `erase_body` would have counted.
                            freed_ops += moved.unwrap().1;
                            erased_moved = true;
                        }
                        st.dead_fns.insert(c);
                    }
                    assert!(erased_moved, "PLIRON_INLINE_MOVE: moved callee {cs} was not erased");
                    if freed_ops >= purge_at {
                        // Sweeping is O(tables); pace it by their size so
                        // the sweeps of one run cost O(freed + tables), not
                        // O(freed / FREE_PURGE * tables) (7% of polars_core's
                        // inliner). Entries are versioned keys: a stale one
                        // never matches, so the pace changes no lookup.
                        purge_at = FREE_PURGE.max(st.purge_dead(ctx) / 2);
                        freed_total += freed_ops;
                        freed_ops = 0;
                    }
                }
                delta.callers.insert(sym.clone());
                delta.callees.insert(cs);
            }
            t_call += t0.elapsed().as_secs_f64() * 1e3;
            t0 = std::time::Instant::now();
        }
        if !always_only
            && delta.callers.contains(&sym)
            && size > limit
            && let Some(f) = st.funcs.get_mut(&sym)
            && f.always_inline
            && f.target_features == 0
        {
            f.always_inline = false;
        }
        // `PLIRON_INLINE_SIMP=1`: simplify a caller that received code
        // before scoring it as a callee (`cleanup::simplify_fn`); `=2`
        // simplifies after scoring (same verdicts, isolates the rewrite).
        // `PLIRON_INLINE_CARRY`: a caller that took nothing keeps the entry a
        // query (or the carry) made from this same body, shape bits included.
        let info_fresh = carry_on && !delta.callers.contains(&sym) && infos.contains_key(&sym);
        let want_add_info = !always_only
            || (st.funcs[&sym].always_inline
                && (delta.callers.contains(&sym) || infos.contains_key(&sym)));
        if simp_late && bottom_up && !info_fresh && want_add_info {
            add_info!(&sym);
        }
        if let Some((p, images)) = &mut simp
            && delta.callers.contains(&sym)
            && !st.opt_skip.contains(&caller)
            && !(simp_noloop && crate::cleanup::has_loop(ctx, caller))
        {
            let dump = crate::env_get("PLIRON_DUMPFN").is_some_and(|w| sym.contains(w)) && pliron_cfg::tracing_on();
            if dump {
                tracing::info!(target: "pliron::dump", "==== pre-simp {sym} ====\n{}", pliron::printable::Printable::disp(&*caller.deref(ctx), ctx));
            }
            crate::cleanup::simplify_fn(ctx, st, p, images, caller);
            stale_info.insert(sym.clone());
            if dump {
                tracing::info!(target: "pliron::dump", "==== post-simp {sym} ====\n{}", pliron::printable::Printable::disp(&*caller.deref(ctx), ctx));
            }
            simp_n += 1;
        }
        if bottom_up && !simp_late && !info_fresh && want_add_info {
            add_info!(&sym);
        }
        // Clean a caller that received code, before its own callers clone
        // it. After `add_info!`: the score keeps counting the uncleaned
        // body, so the cleanup changes no inlining verdict.
        if let Some(p) = &pure
            && delta.callers.contains(&sym)
        {
            let c = crate::cleanup::clean_fn(ctx, st, p, caller);
            if carry_on && (c.ops > 0 || c.blocks > 0) {
                stale_info.insert(sym.clone());
            }
            cleaned.ops += c.ops;
            cleaned.blocks += c.blocks;
        }
        tagcache.remove(&caller);
        refsetups.borrow_mut().remove(&(caller, specmem_env));
        refsetups.borrow_mut().remove(&(caller, true));
        if twopass_inval && delta.callers.contains(&sym) {
            twopass_memo.remove(sym.as_str());
            twopass_spec_cache.remove(sym.as_str());
            lean_memo.remove(sym.as_str());
            lean_over.remove(sym.as_str());
            specref_cache.remove(sym.as_str());
            specref_lean_cache.remove(sym.as_str());
        }
    }
    if freed_ops > 0 {
        st.purge_dead(ctx);
        freed_total += freed_ops;
    }
    if simp_n > 0 && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats", "inline-simp {}: simplified {simp_n} callers", st.cgu);
    }
    if freed_total > 0 && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats", "deadfree {}: inliner freed {freed_total} ops", st.cgu);
    }
    if (cleaned.ops > 0 || cleaned.blocks > 0) && pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats", "clean {}: inliner erased {} ops, merged {} blocks", st.cgu, cleaned.ops, cleaned.blocks);
    }
    pliron_cfg::trace("in.scan", t_scan, &st.cgu);
    pliron_cfg::trace("in.call", t_call, &st.cgu);
    pliron_cfg::trace("in.info", t_info, &st.cgu);
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        left_stats(ctx, st, &mut infos, model, limit, bonus, fold);
    }
    // `PLIRON_INLINE_SIZELOG=<prefix>` (diagnostic): every bodied
    // function's raw op count and `lean_cost` after inlining, one line
    // each, to `<prefix>.<pid>` (calibrating op counts against wasm bytes).
    if !always_only && let Some(pfx) = crate::env_get("PLIRON_INLINE_SIZELOG") {
        use std::io::Write;
        let pure = crate::cleanup::Pure::new();
        let mut out = String::new();
        for (name, f) in &st.funcs {
            if !has_body(ctx, f.op) {
                continue;
            }
            let raw: usize = blocks_iter(ctx, f.op).map(|b| b.deref(ctx).iter(ctx).count()).sum();
            let lean = crate::inline_cost::lean_cost(ctx, st, f.op, &pure);
            out.push_str(&format!("{name}\t{raw}\t{}\t{}\n", lean.n, lean.ncalls));
        }
        if let Ok(mut fh) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(format!("{pfx}.{}", std::process::id()))
        {
            let _ = fh.write_all(out.as_bytes());
        }
    }
    if switchshape {
        st.comb_shape = comb_shape;
    }
    if carry_on && !always_only && only.is_none() && callers.is_none() {
        // Per memo, the entries its in-run invalidation left exact (see
        // `InlineCarry`); never a freed or moved callee's.
        let live =
            |s: &String| !st.dead_fns.contains(s.as_str()) && st.funcs.get(s).is_some_and(|f| has_body(ctx, f.op));
        let same = |s: &String| live(s) && !delta.callers.contains(s);
        let tp = |s: &String| live(s) && (twopass_inval || !delta.callers.contains(s));
        let live_ops: FxHashSet<Ptr<Operation>> =
            st.funcs.iter().filter(|(s, _)| live(s)).map(|(_, f)| f.op).collect();
        let mut c = InlineCarry { params: carry_params, ..Default::default() };
        c.infos = infos;
        let info_ok = |s: &String| live(s) && (bottom_up || !delta.callers.contains(s)) && !stale_info.contains(s);
        keep_s(&mut c.infos, &info_ok);
        c.tagcache = tagcache;
        c.tagcache.retain(|k, _| live_ops.contains(k));
        c.refsetups = refsetups.into_inner();
        c.refsetups.retain(|k, _| live_ops.contains(&k.0));
        c.spec_cache = spec_cache;
        keep_s(&mut c.spec_cache, &same);
        c.specref_cache = specref_cache;
        keep_s(&mut c.specref_cache, &tp);
        c.specref_lean_cache = specref_lean_cache;
        keep_s(&mut c.specref_lean_cache, &tp);
        c.lean_memo = lean_memo;
        keep_s(&mut c.lean_memo, &tp);
        c.lean_over = lean_over;
        keep_s(&mut c.lean_over, &tp);
        c.twopass_memo = twopass_memo;
        keep_s(&mut c.twopass_memo, &tp);
        c.twopass_spec_cache = twopass_spec_cache;
        keep_s(&mut c.twopass_spec_cache, &tp);
        st.inline_carry = Some(Box::new(c));
    }
    delta
}

fn keep_s<V>(m: &mut FxHashMap<String, V>, live: &impl Fn(&String) -> bool) {
    m.retain(|k, _| live(k));
}

/// Call-graph SCC id of every bodied function in a nontrivial SCC (two
/// or more members; self-recursion is handled by `callee_info`).
/// Iterative Tarjan over `callees`.
/// Blocks of `f` that can't reach a `return` or a loop: every path from
/// them ends in `unreachable`, a diverging call or a resume
/// (`PLIRON_INLINE_COLD`).
pub(crate) fn doomed_blocks(ctx: &Context, st: &State, f: Ptr<Operation>) -> FxHashSet<Ptr<BasicBlock>> {
    let bs = blocks(ctx, f);
    let mut preds: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    let mut work = Vec::new();
    for &b in &bs {
        for w in bsuccs(ctx, st, b) {
            preds.entry(w).or_default().push(b);
        }
        if b.deref(ctx).iter(ctx).last().is_some_and(|t| Operation::is_op::<ReturnOp>(t, ctx)) {
            work.push(b);
        }
    }
    // Blocks that can reach a loop count as live too: a function that
    // never returns (a `loop {}` server) has no `return` to reach, and
    // its hot loop must not look cold.
    work.extend(loop_blocks(ctx, st, f));
    let mut live: FxHashSet<Ptr<BasicBlock>> = work.iter().copied().collect();
    while let Some(b) = work.pop() {
        for &p in preds.get(&b).map(|v| v.as_slice()).unwrap_or(&[]) {
            if live.insert(p) {
                work.push(p);
            }
        }
    }
    bs.into_iter().filter(|b| !live.contains(b)).collect()
}

fn scc_ids(ctx: &Context, st: &State, memo: &mut CalleeMemo) -> FxHashMap<String, u32> {
    let names: Vec<&String> = st
        .funcs
        .iter()
        .filter(|(n, f)| has_body(ctx, f.op) && !st.dead_unopt.contains(n.as_str()))
        .map(|(n, _)| n)
        .collect();
    let ix: FxHashMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
    let succ: Vec<Vec<usize>> = names
        .iter()
        .map(|n| {
            memo.get(ctx, st, n)
                .iter()
                .filter_map(|c| ix.get(c.as_str()).copied())
                .collect()
        })
        .collect();
    const UNSEEN: u32 = u32::MAX;
    let n = names.len();
    let (mut index, mut low) = (vec![UNSEEN; n], vec![0u32; n]);
    let mut on = vec![false; n];
    let (mut stack, mut next, mut out) = (Vec::new(), 0u32, FxHashMap::default());
    let mut nscc = 0u32;
    for root in 0..n {
        if index[root] != UNSEEN {
            continue;
        }
        let mut dfs = vec![(root, 0usize)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        while let Some(&mut (v, ref mut k)) = dfs.last_mut() {
            if let Some(&w) = succ[v].get(*k) {
                *k += 1;
                if index[w] == UNSEEN {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    dfs.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            dfs.pop();
            if let Some(&(p, _)) = dfs.last() {
                low[p] = low[p].min(low[v]);
            }
            if low[v] == index[v] {
                let mut members = Vec::new();
                loop {
                    let w = stack.pop().unwrap();
                    on[w] = false;
                    members.push(w);
                    if w == v {
                        break;
                    }
                }
                if members.len() > 1 {
                    for w in members {
                        out.insert(names[w].clone(), nscc);
                    }
                    nscc += 1;
                }
            }
        }
    }
    out
}

/// Whether a function of call-graph cycle `c` was already inlined
/// somewhere on `site`'s clone chain.
fn chain_in_scc(st: &State, site: Ptr<Operation>, op_scc: &FxHashMap<Ptr<Operation>, u32>, c: u32) -> bool {
    let mut i = st.inline_hist.get(site).copied().unwrap_or(u32::MAX);
    while let Some(&(f, p)) = st.inline_hist_nodes.get(i as usize) {
        if op_scc.get(&f) == Some(&c) {
            return true;
        }
        i = p;
    }
    false
}

/// Whether `callee` was already inlined somewhere on `site`'s clone chain.
// r[impl iropt.inline.recursion]
fn on_chain(st: &State, site: Ptr<Operation>, callee: Ptr<Operation>) -> bool {
    let mut i = st.inline_hist.get(site).copied().unwrap_or(u32::MAX);
    while let Some(&(f, p)) = st.inline_hist_nodes.get(i as usize) {
        if f == callee {
            return true;
        }
        i = p;
    }
    false
}

/// Indirect calls whose callee is a constant function address (a vtable slot
/// folded by `constload`, e.g. hashbrown's `&mut dyn FnMut` probe callback)
/// become direct calls. Returns the rewritten calls plus the callers owning
/// them, so the next inline round can restrict itself to those callers.
// r[impl iropt.devirt]
pub fn devirt(ctx: &mut Context, st: &mut State) -> (FxHashSet<Ptr<Operation>>, FxHashSet<String>) {
    let mut out = FxHashSet::default();
    let mut owners = FxHashSet::default();
    let fns: Vec<(String, _)> = st
        .funcs
        .iter()
        .filter(|(_, f)| crate::opt_body(ctx, st, f.op))
        .map(|(n, f)| (n.clone(), f.op))
        .collect();
    for (fname, f) in fns {
        for b in blocks(ctx, f) {
            for c in ops(ctx, b) {
                let Some(call) = Operation::get_op::<CallOp>(c, ctx) else {
                    continue;
                };
                // `callee()` clones the attr for direct calls only to
                // discard it here — test the attr's presence instead. A
                // fmtfast rewrite is already direct, but it is a fresh
                // devirtualization all the same: seed the round with it so
                // the inliner reconsiders the concrete `write_str` body.
                if call.get_attr_llvm_call_callee(ctx).is_some() {
                    if st.fmtfast_sites.contains(c) {
                        out.insert(c);
                        owners.insert(fname.clone());
                    }
                    continue;
                }
                let p = call.get_operation().deref(ctx).get_operand(ctx, 0);
                let Some(ConstVal::Sym { sym, off: 0 }) = st.consts.get(p) else {
                    continue;
                };
                let (Some(fi), Some(info), Some(id)) = (
                    st.funcs.get(sym),
                    st.calls.get(c),
                    st.sym_to_ident.get(sym),
                ) else {
                    continue;
                };
                if info.fn_ty != fi.ty {
                    continue;
                }
                let (id, fty) = (id.clone(), info.fn_ty);
                let fty = TypedHandle::<FuncType>::from_handle(fty, ctx).unwrap();
                let args = call.args(ctx);
                let nc = CallOp::new(ctx, CallOpCallable::Direct(id), fty, args).get_operation();
                nc.insert_before(ctx, c);
                if c.deref(ctx).get_num_results() > 0 {
                    let (old, new) = (c.deref(ctx).get_result(ctx, 0), nc.deref(ctx).get_result(ctx, 0));
                    old.replace_all_uses_with(ctx, &new);
                }
                let info = st.calls.remove(c).unwrap();
                st.calls.insert(nc, info);
                if let Some(h) = st.inline_hist.remove(c) {
                    st.inline_hist.insert(nc, h);
                }
                if let Some(u) = st.invokes.remove(c) {
                    st.invokes.insert(ctx, nc, u);
                }
                if let Some(e) = st.expect.remove(c) {
                    st.expect.insert(nc, e);
                }
                if st.last_call == Some(c) {
                    st.last_call = Some(nc);
                }
                Operation::erase(c, ctx);
                out.insert(nc);
                owners.insert(fname.clone());
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
                {
                    if pliron_cfg::tracing_on() {
                        tracing::info!(target: "pliron::stats", "devirt {fname:?} -> {sym}")
                    };
                }
            }
        }
    }
    if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::stats", tracing::Level::INFO)
    {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats", "devirt {}: {} calls", st.cgu, out.len())
        };
    }
    (out, owners)
}

/// Why direct calls to defined functions were left in place (`PLIRON_STATS`).
/// Fills unqueried callee infos on demand so filtered rounds report right.
#[allow(clippy::too_many_arguments)]
fn left_stats(
    ctx: &Context,
    st: &State,
    infos: &mut FxHashMap<String, Option<CInfo>>,
    model: bool,
    limit: usize,
    bonus: usize,
    fold: usize,
) {
    let mut why: FxHashMap<&str, usize> = FxHashMap::default();
    for (sym, f) in &st.funcs {
        if !has_body(ctx, f.op) {
            continue;
        }
        for b in blocks_iter(ctx, f.op) {
            for op in b.deref(ctx).iter(ctx) {
                let Some(cs) = direct_callee(ctx, st, op) else {
                    continue;
                };
                let g = &st.funcs[cs];
                let r = if !has_body(ctx, g.op) {
                    "external"
                } else if g.no_inline {
                    "no_inline"
                } else if g.linkage == Linkage::Preemptible {
                    "preemptible"
                } else if cs == sym {
                    "self"
                } else if !crate::state::tf::inline_ok(f.target_features, g.target_features) {
                    "target_feature"
                } else if let Some(ci) = infos
                    .entry(cs.clone())
                    .or_insert_with(|| callee_info(ctx, st, cs, model, limit, bonus, fold, false, 0, false, false, false))
                    .as_ref()
                {
                    if ci.eh && st.invokes.contains(op) {
                        "eh callee at invoke (catch pad / EH_INVOKE=0)"
                    } else if st.calls[op].fn_ty != g.ty {
                        "fn type mismatch"
                    } else {
                        "eligible but left"
                    }
                } else {
                    "too big / recursive / va"
                };
                *why.entry(r).or_default() += 1;
            }
        }
    }
    if pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::stats", "inline left {}: {why:?}", st.cgu)
    };
}

/// The callee's `noalias readonly` params point at memory the caller can't
/// write for the call's duration (rustc's `&T` contract — `partition`'s
/// pivot scan is the payoff: the pivot stays in a register instead of
/// reloading per element). Record the cloned entry args they bind as
/// `region_frozen`: lowering seeds them into `noalias`/`deref`, so licm can
/// hoist their loads to a cloned loop's preheader — still inside the
/// region. `readonly can_move` flags would be wrong: the freeze holds only
/// for the clone's duration, and once a later pass forwards the entry arg
/// to a caller value the flag would leak out of the region.
///
/// Lazily-filled predecessor map for the `frozen_args` resolution walks:
/// a block's uses *are* its incoming edges, so materializing every
/// block's `(term, succ_idx)` list once per inline site paid O(caller)
/// per site. Lookups fill per queried block and cache for the walk.
struct Preds<'a> {
    ctx: &'a Context,
    cache: std::cell::RefCell<
        FxHashMap<Ptr<BasicBlock>, Option<std::rc::Rc<Vec<(Ptr<Operation>, usize)>>>>,
    >,
}

impl<'a> Preds<'a> {
    fn new(ctx: &'a Context) -> Self {
        Self {
            ctx,
            cache: std::cell::RefCell::default(),
        }
    }
    /// `(terminator, successor-index)` edges into `b`; `None` when `b`
    /// has no recorded preds — the resolution endpoint, same as the
    /// absent entries of the eagerly-built map this replaced.
    fn get(
        &self,
        b: Ptr<BasicBlock>,
    ) -> Option<std::rc::Rc<Vec<(Ptr<Operation>, usize)>>> {
        if let Some(v) = self.cache.borrow().get(&b) {
            return v.clone();
        }
        let v: Vec<_> = b
            .uses_iter(self.ctx)
            .map(|u| (u.user_op(), u.find_index(self.ctx)))
            .collect();
        let v = (!v.is_empty()).then(|| std::rc::Rc::new(v));
        self.cache.borrow_mut().insert(b, v.clone());
        v
    }
}

/// `v`'s uniform source through `b`'s predecessors: `Some` only when every
/// pred passes the same value (self-passes on back edges ignored). `None`
/// on any disagreement — a merged value can't be proven to carry one
/// pointer.
fn arg_src(
    ctx: &Context,
    preds: &Preds,
    b: Ptr<BasicBlock>,
    v: Value,
) -> Option<Value> {
    let pr = preds.get(b)?;
    let i = v.try_find_index(ctx).ok()?;
    let na = b.deref(ctx).get_num_arguments();
    let mut uniq = None;
    let ok = pr.iter().all(|&(t, si)| {
        let o = Operation::get_op_dyn(t, ctx);
        let Some(ops) =
            op_cast::<dyn BranchOpInterface>(&*o).map(|br| br.successor_operands(ctx, si))
        else {
            return false;
        };
        if ops.len() != na {
            return false;
        };
        let w = ops[i];
        w == v || *uniq.get_or_insert(w) == w
    });
    uniq.filter(|_| ok)
}

/// The `sub`-th leaf of an aggregate value: `insertvalue` chains decompose
/// into the inserted element; block args resolve leaf-wise through `preds`
/// (each pred's operand must yield the same leaf); opaque producers (loads)
/// yield `v` itself only when `sub == 0`.
fn extract_leaf(
    ctx: &Context,
    preds: &Preds,
    mut v: Value,
    mut sub: usize,
    depth: usize,
) -> Option<Value> {
    let mut seen = FxHashSet::default();
    let scan = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG);
    if depth > 24 {
        return None;
    }
    loop {
        if !seen.insert(v) {
            return None;
        }
        if let Some(b) = v.defining_block() {
            // An aggregate forwarded through a block arg: extract the leaf
            // from each pred's operand and require uniformity — preds may
            // pass different aggregates with the same leaf (the pivot tuple
            // is rebuilt per path).
            // Entry/edge-incomplete blocks have no recorded preds — the arg
            // itself is the resolution endpoint (it may carry a frozen
            // record).
            let Some(pr) = preds.get(b) else {
                return (sub == 0).then_some(v);
            };
            let Ok(i) = v.try_find_index(ctx) else {
                if scan {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::frozen", "extract_leaf: no idx for {v:?} in {b:?}")
                    };
                }
                return None;
            };
            let mut uniq = None;
            for &(t, si) in pr.iter() {
                let o = Operation::get_op_dyn(t, ctx);
                let Some(ops) =
                    op_cast::<dyn BranchOpInterface>(&*o).map(|br| br.successor_operands(ctx, si))
                else {
                    if scan {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::frozen", "extract_leaf: non-branch pred {t:?} of {b:?}")
                        };
                    }
                    return None;
                };
                let Some(&w) = ops.get(i) else {
                    if scan {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::frozen", "extract_leaf: arg {i} missing in {t:?} ops for {b:?}")
                        };
                    }
                    return None;
                };
                if w == v {
                    continue;
                }
                let l = extract_leaf(ctx, preds, w, sub, depth + 1)?;
                if uniq.is_some_and(|u| u != l) {
                    if scan {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::frozen", "extract_leaf: arg {v:?} of {b:?} merges {uniq:?} with {l:?}")
                        };
                    }
                    return None;
                }
                uniq = Some(l);
            }
            match uniq {
                Some(l) => {
                    v = l;
                    continue;
                }
                None => return (sub == 0).then_some(v),
            }
        }
        let Some(op) = v.defining_op() else {
            return (sub == 0).then_some(v);
        };
        if Operation::is_op::<InsertValueOp>(op, ctx) {
            let idx = Operation::get_op::<InsertValueOp>(op, ctx)
                .unwrap()
                .indices(ctx);
            let (s, n, _) = leaf_range(ctx, op.deref(ctx).get_operand(ctx, 0).get_type(ctx), &idx);
            if sub >= s && sub < s + n {
                sub -= s;
                v = op.deref(ctx).get_operand(ctx, 1);
            } else {
                v = op.deref(ctx).get_operand(ctx, 0);
            }
            continue;
        }
        if Operation::is_op::<UndefOp>(op, ctx) || Operation::is_op::<PoisonOp>(op, ctx) {
            return None;
        }
        return (sub == 0).then_some(v);
    }
}

/// `true` when `v` is produced by `llvm.alloca` — a distinct local object.
fn is_alloca(ctx: &Context, v: Value) -> bool {
    v.defining_op()
        .is_some_and(|o| Operation::is_op::<AllocaOp>(o, ctx))
}

/// The stored value reaching `load` through memory in its block: the last
/// store to the same resolved address, when every intervening write
/// provably misses it. This is how the comparator's `(a, b)` tuple reaches
/// `lt`: rustc spills it to a fresh alloca — `store b,slot+8; b' = load
/// slot+8` — and forwarding it keeps `b`'s frozen provenance.
/// Intervening same-object stores must be disjoint or exactly cover the
/// load; a store through a different resolved root can only be skipped
/// when the two are distinct `alloca` objects; calls, atomics, mem
/// intrinsics, and volatile ops all end the scan in a miss.
fn store_src(
    ctx: &Context,
    st: &State,
    preds: &Preds,
    load: Ptr<Operation>,
    mem: &mut FxHashSet<Ptr<Operation>>,
    memo: Option<&mut PtrBaseMemo>,
) -> Option<Value> {
    let scan = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG);
    let fail = |why: &str| -> Option<Value> {
        if scan {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::frozen", "store_src: {why} for {load:?}")
            };
        }
        None
    };
    if st.volatile.contains(load) {
        return fail("volatile");
    }
    let addr = load.deref(ctx).get_operand(ctx, 0);
    let mut memo = memo;
    let Some((lb, ll, loff)) = ptr_base_memo(ctx, st, preds, addr, mem, memo.as_deref_mut()) else {
        return fail("ptr_base");
    };
    let Some(loff) = loff else {
        return fail("dynoff");
    };
    let lsz = size_align(ctx, load.deref(ctx).get_result(ctx, 0).get_type(ctx)).0 as i64;
    let Some(b) = load.deref(ctx).get_parent_block() else {
        return fail("noblock");
    };
    let mut fuel = 32;
    store_src_in(
        ctx, st, preds, lb, ll, loff, lsz, b, Some(load), &mut fuel, scan, load, mem, memo,
    )
}

/// Find the value stored to slot `(lb,ll,loff..+lsz)` that dominates
/// op `pos` in `b` (None = block end). Single-predecessor chains are
/// walked; at a merge every predecessor's chain must yield the same value
/// (as `extract_leaf` does for block args). `fuel` bounds total work.
#[allow(clippy::too_many_arguments)]
fn store_src_in(
    ctx: &Context,
    st: &State,
    preds: &Preds,
    lb: Value,
    ll: Option<usize>,
    loff: i64,
    lsz: i64,
    mut b: Ptr<BasicBlock>,
    mut pos: Option<Ptr<Operation>>,
    fuel: &mut usize,
    scan: bool,
    load: Ptr<Operation>,
    mem: &mut FxHashSet<Ptr<Operation>>,
    mut memo: Option<&mut PtrBaseMemo>,
) -> Option<Value> {
    loop {
        *fuel = fuel.checked_sub(1)?;
        // The backward scan must see every op that could clobber the slot:
        // a truncated window would fall through to the pred walk as if the
        // block were transparent and silently skip an older same-slot store.
        // Walked back from `pos` over the list links: collecting the whole
        // block and finding `pos` in it was quadratic in a block's loads.
        let mut window: smallvec::SmallVec<[Ptr<Operation>; 32]> = smallvec::SmallVec::new();
        let mut cur = match pos {
            Some(p) => p.get_prev(ctx),
            None => b.deref(ctx).get_tail(),
        };
        while let Some(o) = cur {
            if window.len() == 400 {
                return None;
            }
            window.push(o);
            cur = o.get_prev(ctx);
        }
        for &o in &window {
            // `llvm.memcpy/memmove(dst, src, n)`: a load fully inside the
            // copied range reads the same bytes the *source* held just
            // before the copy — resolve the store to that source slot.
            if let Some(name) = st.intrinsics.get(o) {
                if name != "llvm.memcpy" && name != "llvm.memmove" {
                    if name.starts_with("llvm.mem") {
                        return None;
                    }
                    continue;
                }
                let od = o.deref(ctx);
                let Some(n) = crate::sroa::const_int(ctx, st, od.get_operand(ctx, 2)) else {
                    return None;
                };
                let Some((db, dl, doff)) =
                    ptr_base_memo(ctx, st, preds, od.get_operand(ctx, 0), mem, memo.as_deref_mut())
                else {
                    return None;
                };
                let Some(doff) = doff else { return None };
                if db == lb && dl == ll {
                    let (lo, hi) = (doff, doff + n as i64);
                    if loff >= lo && loff + lsz <= hi {
                        let Some((sb2, sl2, soff2)) =
                            ptr_base_memo(ctx, st, preds, od.get_operand(ctx, 1), mem, memo.as_deref_mut())
                        else {
                            return None;
                        };
                        let Some(soff2) = soff2 else { return None };
                        return store_src_in(
                            ctx,
                            st,
                            preds,
                            sb2,
                            sl2,
                            soff2 + (loff - doff),
                            lsz,
                            b,
                            Some(o),
                            fuel,
                            scan,
                            load,
                            mem,
                            memo,
                        );
                    }
                    if hi <= loff || lo >= loff + lsz {
                        continue;
                    }
                    return None;
                }
                if !(is_alloca(ctx, db) && is_alloca(ctx, lb)) {
                    return None;
                }
                continue;
            }
            if Operation::is_op::<StoreOp>(o, ctx) && !st.volatile.contains(o) {
                let od = o.deref(ctx);
                let (sb, sl, soff) =
                    ptr_base_memo(ctx, st, preds, od.get_operand(ctx, 1), mem, memo.as_deref_mut())?;
                let soff = soff?;
                let ssz = size_align(ctx, od.get_operand(ctx, 0).get_type(ctx)).0 as i64;
                if sb == lb && sl == ll {
                    if soff == loff && ssz == lsz {
                        return Some(od.get_operand(ctx, 0));
                    }
                    if soff < loff + lsz && loff < soff + ssz {
                        return None;
                    }
                    continue;
                }
                // Different resolved roots may still alias — only two
                // distinct `alloca` objects provably don't.
                if !(is_alloca(ctx, sb) && is_alloca(ctx, lb)) {
                    return None;
                }
                continue;
            }
            if Operation::is_op::<CallOp>(o, ctx)
                || Operation::is_op::<AtomicStoreOp>(o, ctx)
                || Operation::is_op::<AtomicRmwOp>(o, ctx)
                || Operation::is_op::<AtomicCmpxchgOp>(o, ctx)
                || Operation::is_op::<StoreOp>(o, ctx)
            {
                if scan {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::frozen", "store_src: writer {} for {load:?}", OpDbg { op: o, ctx })
                    };
                }
                return None;
            }
        }
        // No decisive store here — follow the predecessors.
        let mut pr: Vec<Ptr<BasicBlock>> = Vec::new();
        let Some(pr_ops) = preds.get(b) else {
            if scan {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::frozen", "store_src: no preds {b:?} for {load:?}")
                };
            }
            return None;
        };
        for (t, _) in pr_ops.iter() {
            let Some(p) = t.deref(ctx).get_parent_block() else {
                continue;
            };
            if !pr.contains(&p) {
                pr.push(p);
            }
        }
        if pr.len() == 1 {
            b = pr[0];
            pos = None;
            continue;
        }
        // Merge: every predecessor path must store the same value —
        // compared after arg/cast normalization: paths can store the same
        // pointer under different SSA names (`pivot` reborrowed into two
        // arg chains is still one pointer).
        let mut it = pr.iter();
        let v = store_src_in(
            ctx,
            st,
            preds,
            lb,
            ll,
            loff,
            lsz,
            *it.next()?,
            None,
            fuel,
            scan,
            load,
            mem,
            memo.as_deref_mut(),
        )?;
        for &p in it {
            let pv = store_src_in(
                ctx,
                st,
                preds,
                lb,
                ll,
                loff,
                lsz,
                p,
                None,
                fuel,
                scan,
                load,
                mem,
                memo.as_deref_mut(),
            );
            if pv != Some(v)
                && !pv.is_some_and(|w| {
                    let eq = same_ptr(ctx, st, preds, w, v, mem);
                    if scan && !eq {
                        fn d(ctx: &Context, v: Value) -> String {
                            v.defining_op()
                                .map(|o| OpDbg { op: o, ctx }.to_string())
                                .unwrap_or_else(|| format!("{v:?}"))
                        }
                        if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::frozen", "store_src: merge diff {} vs {}", d(ctx, w), d(ctx, v)) };
                    }
                    eq
                })
            {
                if scan {
                    if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::frozen", "store_src: merge {b:?} pred {p:?} -> {pv:?} vs {v:?} for {load:?}") };
                }
                return None;
            }
        }
        return Some(v);
    }
}

/// Same pointer after arg/cast normalization: two SSA names prove equal
/// when they resolve — through `arg_src`, GEPs, bitcasts, freezes, and
/// `extractvalue`, and store-forwarded loads — to the same base at the
/// same constant offset. `mem` bounds the load forwarding the same way it
/// bounds `ptr_base`.
fn same_ptr(
    ctx: &Context,
    st: &State,
    preds: &Preds,
    v1: Value,
    v2: Value,
    mem: &mut FxHashSet<Ptr<Operation>>,
) -> bool {
    fn norm(
        ctx: &Context,
        st: &State,
        preds: &Preds,
        mut v: Value,
        mem: &mut FxHashSet<Ptr<Operation>>,
    ) -> (Value, Option<i64>) {
        let mut off = Some(0i64);
        let mut seen = FxHashSet::default();
        loop {
            if !seen.insert(v) {
                return (v, off);
            }
            if let Some(b) = v.defining_block()
                && let Some(w) = arg_src(ctx, preds, b, v)
            {
                v = w;
                continue;
            }
            let Some(op) = v.defining_op() else {
                return (v, off);
            };
            if Operation::is_op::<GetElementPtrOp>(op, ctx) {
                off = off.and_then(|o| {
                    crate::sroa::gep_offset(ctx, st, op).and_then(|d| o.checked_add(d))
                });
                v = op.deref(ctx).get_operand(ctx, 0);
            } else if Operation::is_op::<BitcastOp>(op, ctx)
                || Operation::is_op::<FreezeOp>(op, ctx)
                || Operation::is_op::<AddrSpaceCastOp>(op, ctx)
            {
                v = op.deref(ctx).get_operand(ctx, 0);
            } else if Operation::is_op::<ExtractValueOp>(op, ctx) {
                let idx = Operation::get_op::<ExtractValueOp>(op, ctx)
                    .unwrap()
                    .indices(ctx);
                let agg = op.deref(ctx).get_operand(ctx, 0);
                let (s, n, _) = leaf_range(ctx, agg.get_type(ctx), &idx);
                if n != 1 {
                    return (v, off);
                }
                match extract_leaf(ctx, preds, agg, s, 0) {
                    Some(l) => v = l,
                    None => return (v, off),
                }
            } else if Operation::is_op::<LoadOp>(op, ctx) && mem.insert(op) {
                // Same-slot loads forwarded through their stores — the
                // `(a, b)` tuple is rebuilt and re-spilled per diamond
                // arm, so the arms' `b` values are distinct loads of
                // what is nonetheless the same source pointer.
                match store_src(ctx, st, preds, op, mem, None) {
                    Some(sv) => v = sv,
                    None => return (v, off),
                }
            } else {
                return (v, off);
            }
        }
    }
    // Each normalization gets its own `mem` clone — seeded with the
    // shared set for cycle-breaking, but independent so that a load `v1`
    // already forwarded isn't skipped when `v2`'s chain needs it.
    let (n1, n2) = (
        norm(ctx, st, preds, v1, &mut mem.clone()),
        norm(ctx, st, preds, v2, &mut mem.clone()),
    );
    if n1 != n2
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
    {
        let d = |v: Value| {
            v.defining_op()
                .map(|o| OpDbg { op: o, ctx }.to_string())
                .unwrap_or_else(|| format!("{v:?}"))
        };
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::frozen", "same_ptr: {n1:?} ({}) vs {n2:?} ({})", d(n1.0), d(n2.0))
        };
    }
    n1 == n2
}

/// Follow GEPs/bitcasts back to a block arg or instruction result,
/// accumulating the constant byte offset. `None` when an index is dynamic —
/// an unknown offset can't be bounded against the frozen pointee.
/// `preds` maps clone blocks to their (terminator, successor-index) preds:
/// a clone-interior block arg that every predecessor feeds the same value
/// (self-passes on back edges ignored) resolves to that value —
/// `partition`'s pivot reaches the scan loop phi-forwarded this way.
/// An `extractvalue` of an opaque aggregate yields `(agg, Some(leaf))` — the
/// leaf position — so callers can match a recorded frozen leaf.
/// `llvm.load` pointers forward through same-block stores — see
/// `store_src`.
type PtrBaseRes = Option<(Value, Option<usize>, Option<i64>)>;

/// Memo for [`ptr_base_memo`] valid while the IR, `preds`, and
/// `st.region_frozen` are unchanged.
#[derive(Default)]
struct PtrBaseMemo {
    /// Chains that never entered `LoadOp` (`store_src`) — independent of
    /// `mem`, so sound for both top-level and recursive callers.
    pure: FxHashMap<Value, PtrBaseRes>,
    /// Top-level results (`mem.is_empty()` on entry) — queried and filled
    /// only when `mem.is_empty()` on entry so cycle cuts stay exact.
    top: FxHashMap<Value, PtrBaseRes>,
}

fn ptr_base_memo(
    ctx: &Context,
    st: &State,
    preds: &Preds,
    mut v: Value,
    mem: &mut FxHashSet<Ptr<Operation>>,
    mut memo: Option<&mut PtrBaseMemo>,
) -> PtrBaseRes {
    let start_v = v;
    let top_level = mem.is_empty();
    if let Some(m) = memo.as_deref() {
        if let Some(&r) = m.pure.get(&start_v) {
            return r;
        }
        if top_level && let Some(&r) = m.top.get(&start_v) {
            return r;
        }
    }
    let mut off = Some(0i64);
    let mut entered_load = false;
    let mut seen_small: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
    let mut seen_big: Option<FxHashSet<Value>> = None;
    let gep_tid = <GetElementPtrOp as Op>::get_concrete_op_info().1;
    let bc_tid = <BitcastOp as Op>::get_concrete_op_info().1;
    let frz_tid = <FreezeOp as Op>::get_concrete_op_info().1;
    let asc_tid = <AddrSpaceCastOp as Op>::get_concrete_op_info().1;
    let ev_tid = <ExtractValueOp as Op>::get_concrete_op_info().1;
    let load_tid = <LoadOp as Op>::get_concrete_op_info().1;
    let res: PtrBaseRes = loop {
        if let Some(ref mut big) = seen_big {
            if !big.insert(v) {
                break None;
            }
        } else if seen_small.contains(&v) {
            break None;
        } else if seen_small.len() < 8 {
            seen_small.push(v);
        } else {
            let mut big: FxHashSet<Value> = seen_small.iter().copied().collect();
            big.insert(v);
            seen_big = Some(big);
        }
        if let Some(b) = v.defining_block()
            // A recorded arg is already the best base — `frozen_args`
            // captured any outer-clone region when the record was made.
            // Forwarding past it into the caller's operand chain can only
            // strand the record on an unreachable side path.
            && !st.region_frozen.contains(v)
            && let Some(w) = arg_src(ctx, preds, b, v)
        {
            v = w;
            continue;
        }
        let Some(op) = v.defining_op() else {
            break Some((v, None, off));
        };
        let tid = Operation::op_type_id(op, ctx);
        if tid == gep_tid {
            // A dynamic index poisons the offset but not the base — region
            // inheritance only needs which frozen arg it lands in.
            off = off
                .and_then(|o| crate::sroa::gep_offset(ctx, st, op).and_then(|d| o.checked_add(d)));
            v = op.deref(ctx).get_operand(ctx, 0);
        } else if tid == bc_tid || tid == frz_tid || tid == asc_tid {
            v = op.deref(ctx).get_operand(ctx, 0);
        } else if tid == ev_tid {
            // `extractvalue agg, idx` of a pointer leaf: decomposing `agg`
            // (`insertvalue` chains) keeps provenance; an opaque aggregate
            // returns the leaf position so callers can match a recorded
            // frozen leaf of the aggregate.
            let idx = ExtractValueOp::from_operation(op).indices(ctx);
            let agg = op.deref(ctx).get_operand(ctx, 0);
            let (s, n, _) = leaf_range(ctx, agg.get_type(ctx), &idx);
            if n != 1 {
                break Some((v, None, off));
            }
            // Same rule as the arg case: don't decompose a recorded
            // aggregate arg past its own leaf record.
            if st
                .region_frozen.get(agg)
                .is_some_and(|rs| rs.iter().any(|&(ss, _, _)| ss as usize == s))
            {
                break Some((agg, Some(s), off));
            }
            match extract_leaf(ctx, preds, agg, s, 0) {
                Some(l) => v = l,
                None => break Some((agg, Some(s), off)),
            }
        } else if tid == load_tid {
            // A pointer fetched through memory — the comparator's args
            // tuple is spilled to an alloca. Forward through the store
            // that produced it when the clobber scan proves it out.
            // `mem` is shared across the whole `ptr_base`/`store_src`
            // recursion: store pointers can themselves be load results,
            // and without it a value cycle overflows the stack (stage1
            // `core` did — SIGBUS).
            entered_load = true;
            if mem.len() >= 64 || !mem.insert(op) {
                break Some((v, None, off));
            }
            match store_src(ctx, st, preds, op, mem, memo.as_deref_mut()) {
                Some(sv) => v = sv,
                None => break Some((v, None, off)),
            }
        } else {
            break Some((v, None, off));
        }
    };
    if let Some(m) = memo.as_deref_mut() {
        if !entered_load {
            m.pure.insert(start_v, res);
        } else if top_level {
            m.top.insert(start_v, res);
        }
    }
    res
}

/// `(bytes, region)` for a base resolved at leaf `bl`: an enclosing
/// clone-arg record first; else a frozen param of the containing function
/// itself — the outermost region, anchored at its entry.
/// `anc` is `b` or a proper ancestor of it in the clone-region tree.
fn anc_or_self(st: &State, anc: Ptr<BasicBlock>, mut b: Ptr<BasicBlock>) -> bool {
    for _ in 0..64 {
        if b == anc {
            return true;
        }
        match st.region_parent.get(b) {
            Some(&p) if p != b => b = p,
            _ => return false,
        }
    }
    false
}

/// `(bytes, region)` for `*base` frozen within a region containing `entry`
/// (the clone being processed): an enclosing clone-arg record, a caller
/// operand record, or a frozen param of the containing function itself —
/// the outermost region, anchored at its entry. Among several claims the
/// shallowest anchor wins: it promises the widest frozen span, which is
/// what lets a nested load reach an enclosing loop's preheader.
fn frozen_of(
    ctx: &Context,
    st: &State,
    caller_frz: &[(usize, u64)],
    fentry: Option<Ptr<BasicBlock>>,
    entry: Ptr<BasicBlock>,
    base: Value,
    bl: Option<usize>,
    caller_la: Option<&[Option<(Value, usize)>]>,
) -> Option<(u64, Ptr<BasicBlock>)> {
    let mut best: Option<(u64, Ptr<BasicBlock>)> = None;
    let mut pick = |st: &State, bytes: u64, r: Ptr<BasicBlock>| {
        if anc_or_self(st, r, entry) && best.is_none_or(|rb| anc_or_self(st, r, rb.1)) {
            best = Some((bytes, r));
        }
    };
    if let Some(rs) = st.region_frozen.get(base) {
        for &(s, bytes, r) in rs {
            if bl.unwrap_or(0) == s as usize {
                pick(st, bytes, r);
            }
        }
    }
    if bl.is_none_or(|b| b == 0)
        && let Some(rs) = st.region_frozen_op.get(base)
    {
        for &(bytes, r) in rs {
            pick(st, bytes, r);
        }
    }
    if best.is_some() {
        return best;
    }
    let fe = fentry?;
    // `caller_la[k]`: `leaf_arg(fe, caller_frz[k].0)`, computed once per
    // `frozen_args` call (`PLIRON_INLINE_FROZENLA`).
    if let Some(la) = caller_la {
        return caller_frz.iter().zip(la).find_map(|(&(_, bytes), &r)| {
            let (a, s) = r?;
            (a == base && bl.unwrap_or(0) == s).then_some((bytes, fe))
        });
    }
    caller_frz.iter().find_map(|&(leaf, bytes)| {
        let (a, s) = leaf_arg(ctx, fe, leaf)?;
        (a == base && bl.unwrap_or(0) == s).then_some((bytes, fe))
    })
}

/// The callee's `noalias readonly` params point at memory the caller can't
/// write for the call's duration (rustc's `&T` contract — `partition`'s
/// pivot scan is the payoff: the pivot stays in a register instead of
/// reloading per element). Record:
/// - `region_frozen[arg] = (leaf, bytes, region)` for each frozen binding;
///   when the caller-side value is itself region-frozen, the region is the
///   *enclosing* clone's — the freeze outlives this call.
/// - `frozen_loads[op] = region` for clone loads proven to read inside the
///   frozen pointee (constant offset, bounded by `dereferenceable`).
/// - `region_blocks[b] = entry` for every cloned block, so lowering can map
///   the region to Cranelift blocks.
/// `readonly can_move` load flags would be wrong here: the freeze holds
/// only inside the clone, and a function-wide flag would escape the region.
/// The callee's `nonnull` params (`FuncInfo::nonnull`) hold for the
/// caller's operands bound to them, but only inside the clone (the call
/// dominates it; elsewhere the same value may be null). Recorded per
/// operand with the clone entry as its region (`State::region_nn_op`),
/// like `frozen_args`' `region_frozen_op`, so it survives the clone's
/// entry params being merged away. LLVM gets this by simplifying callees
/// with their own param attributes before inlining them (num-bigint-dig's
/// `add_mul_vvw` zip). `PLIRON_INLINENN=0` disables.
fn nonnull_args(
    ctx: &Context,
    st: &mut State,
    callee: &str,
    src: &[Ptr<BasicBlock>],
    map: &IrMapping,
    call_args: &[Value],
) {
    if !pliron_cfg::pass_enabled("PLIRON_INLINENN") {
        return;
    }
    let Some(entry) = src.first().and_then(|b| map.lookup_block(*b)) else {
        return;
    };
    let Some(f) = st.funcs.get(callee) else {
        return;
    };
    let eargs: Vec<Value> = entry.deref(ctx).arguments(ctx).collect();
    // The leaf indices describe the declared ABI; a rewritten signature
    // (`deadarg`, `sret2reg`) would shift them.
    let nleaves: usize = eargs.iter().map(|a| crate::types::leaves(ctx, a.get_type(ctx)).len()).sum();
    if f.nonnull.is_empty() || nleaves != f.nparams || eargs.len() != call_args.len() {
        return;
    }
    let mut marks: Vec<(Value, u64)> = Vec::new();
    for &i in &f.nonnull {
        let Some((a, off)) = crate::state::leaf_arg(ctx, entry, i) else { continue };
        let Some(k) = eargs.iter().position(|&e| e == a) else { continue };
        // `nonnull` only describes pointers: a non-pointer leaf here means
        // the ABI leaf index and the IR param layout disagree.
        if !crate::types::leaf_is_ptr(ctx, a.get_type(ctx)).get(off).copied().unwrap_or(false) {
            continue;
        }
        if off < 64 {
            marks.push((call_args[k], 1 << off));
        }
    }
    for (v, m) in marks {
        st.region_nn_op.or_default(v).push((m, entry));
    }
}

fn frozen_args(
    ctx: &Context,
    st: &mut State,
    callee: &str,
    caller: &str,
    src: &[Ptr<BasicBlock>],
    map: &IrMapping,
    call_args: &[Value],
    call_block: Ptr<BasicBlock>,
) {
    if !crate::pass_enabled("PLIRON_FROZEN_INLINE") {
        return;
    }
    let dbg = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG);
    let Some(entry) = src.first().and_then(|b| map.lookup_block(*b)) else {
        return;
    };
    // The containing function's entry block anchors the outermost region:
    // the function's own frozen params hold for the whole body.
    let fop = call_block.deref(ctx).get_parent_op(ctx);
    let fentry = fop
        .and_then(|o| Operation::get_op::<FuncOp>(o, ctx))
        .and_then(|o| o.get_entry_block(ctx));
    // The clone nests inside whatever region the callsite sits in (the
    // function body when the call is in original code) — the containment
    // chain licm walks to decide whether a preheader is in a tagged
    // load's region. This bookkeeping must run even when the callee has
    // no FuncInfo: a missing link breaks the ancestor walk for every
    // clone nested inside it.
    let parent = st
        .region_blocks.get(call_block)
        .copied()
        .or(fentry)
        .unwrap_or(entry);
    st.region_parent.insert(entry, parent);
    for &b in src {
        if let Some(nb) = map.lookup_block(b) {
            // Nested clones inside `src` keep their own (remapped) region;
            // only unclaimed blocks belong to this clone's region.
            st.region_blocks.or_insert_with(nb, || entry);
        }
    }
    let Some(f) = st.funcs.get(callee) else {
        if dbg {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::frozen", "frozen_args: callee {callee:?} not in funcs")
            };
        }
        return;
    };
    let callee_frozen = !f.frozen.is_empty();
    if dbg {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::frozen", "frozen_args: na={:?} frz={:?} callee={callee:?} entry={entry:?}",
                f.noalias.len(),
                f.frozen.len()
            )
        };
    }
    // CFG edges of the whole containing function, for `ptr_base`'s
    // block-arg resolution: a load's pointer (or a caller operand bound to
    // a frozen arg) is often phi-forwarded through args of *enclosing*
    // clone blocks — `partition`'s pivot reaches `lt` callsites that way.
    // Lazy: `Preds` reads a block's use list on demand instead of
    // scanning every region terminator here.
    let preds = Preds::new(ctx);
    // `(bytes, region)` for a base resolved at leaf `bl`: an enclosing
    // clone-arg record first; else a frozen param of the containing
    // function itself — the outermost region, anchored at its entry.
    let caller_frz: Vec<(usize, u64)> = st
        .funcs
        .get(caller)
        .map(|x| x.frozen.clone())
        .unwrap_or_default();
    // Caller-side operands bound to each entry arg, for region inheritance.
    // `inline_call` branches to `entry` with `args` positionally, so the
    // entry arg at index k is bound to `call_args[k]`.
    let eargs: Vec<Value> = entry.deref(ctx).arguments(ctx).collect();
    // `PLIRON_INLINE_FROZENLA`: the containing function's frozen leaves as
    // entry args, for `frozen_of`; nothing below changes the IR.
    let frozenla = crate::env_is("PLIRON_INLINE_FROZENLA", "1");
    let caller_la_v: Option<Vec<Option<(Value, usize)>>> = (frozenla && !caller_frz.is_empty())
        .then(|| caller_frz.iter().map(|&(leaf, _)| fentry.and_then(|fe| leaf_arg(ctx, fe, leaf))).collect());
    let caller_la = if frozenla { Some(caller_la_v.as_deref().unwrap_or(&[])) } else { None };
    // `PLIRON_SCOPED_NOALIAS=1` turns the records below into alias facts
    // loadfwd acts on (`pliron-clif-opt` `loadfwd::ScopedNa`: inside this
    // clone a `noalias` param's pointee is not touched through pointers
    // not based on it). The leaf indices describe the declared ABI, so
    // take them only when the clone's entry still has that layout (as
    // `nonnull_args` checks); otherwise record nothing for this clone.
    if crate::env_is("PLIRON_SCOPED_NOALIAS", "1") && !(f.frozen.is_empty() && f.noalias.is_empty()) {
        let nleaves: usize = eargs.iter().map(|a| crate::types::leaves(ctx, a.get_type(ctx)).len()).sum();
        if nleaves != f.nparams || eargs.len() != call_args.len() {
            return;
        }
    }
    for &(leaf, bytes) in &f.frozen {
        let Some((a, sub)) = leaf_arg(ctx, entry, leaf) else {
            if dbg {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::frozen", "frozen_args: leaf {leaf} unresolved")
                };
            }
            continue;
        };
        let cv = eargs
            .iter()
            .position(|&x| x == a)
            .and_then(|k| call_args.get(k).copied());
        // `a` may cover several leaves (comparator tuples pack both refs
        // into one operand) — resolve the `sub`-th leaf of the operand.
        let lv = cv.and_then(|v| extract_leaf(ctx, &preds, v, sub, 0));
        let rb = lv.and_then(|v| {
            ptr_base_memo(ctx, st, &preds, v, &mut FxHashSet::default(), None)
        });
        // Inherit the enclosing region only when the operand's pointee
        // provably sits inside the outer frozen range — `a = pivot + 8`
        // resolves to pivot's base but points *past* its 8 frozen bytes.
        // The clone-entry region is always valid: `a`'s own `readonly`
        // contract holds for this call regardless.
        let inh = rb.and_then(|(b, l, off)| {
            frozen_of(ctx, st, &caller_frz, fentry, entry, b, l, caller_la)
                .filter(|&(rb_, _)| off.is_some_and(|o| o >= 0 && o + bytes as i64 <= rb_ as i64))
                .map(|(_, r)| r)
        });
        let region = inh.unwrap_or(entry);
        if dbg
            && pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::frozen", "frozen_args: leaf {leaf} sub {sub} entry {entry:?} inh={inh:?} rb={rb:?} cv={cv:?}"
                )
            };
        }
        if dbg {
            let rbs = rb
                .and_then(|(v, ..)| v.defining_op())
                .map(|o| OpDbg { op: o, ctx }.to_string())
                .unwrap_or_default();
            let cvs = cv
                .and_then(|v| v.defining_op())
                .map(|o| OpDbg { op: o, ctx }.to_string())
                .unwrap_or_default();
            let cas = call_args
                .iter()
                .enumerate()
                .map(|(k, &v)| {
                    v.defining_op()
                        .map(|o| format!("{k}: {}", OpDbg { op: o, ctx }))
                        .unwrap_or_else(|| format!("{k}: {v:?}"))
                })
                .collect::<Vec<_>>()
                .join(" ; ");
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::frozen", "frozen_args: record leaf {leaf} sub {sub} bytes {bytes} region={region:?} callee={callee:?} cv={cv:?} rb={rb:?} {rbs} | {cvs} || {cas}"
                )
            };
        }
        st.frozen_regions.insert(region);
        st.region_frozen.or_default(a)
            .push((sub as u32, bytes, region));
        // `*operand` is frozen for the call's duration — exactly this
        // clone's span. Record the caller-side leaf too, in
        // `region_frozen_op` (not `region_frozen`: seeding `noalias` on a
        // caller value would claim function-wide disjointness it doesn't
        // have). Clone loads that forward it through entry args — the
        // partition pivot reaches `lt` callsites as the outer loop's own
        // block param — tag this clone's region, which reaches an
        // enclosing loop's preheader where the load's own entry can't.
        if let Some(lv) = lv {
            st.frozen_regions.insert(entry);
            st.region_frozen_op.or_default(lv)
                .push((bytes, entry));
        }
    }
    // Loads inside the clone that provably read inside a frozen pointee:
    // they may hoist within the region without a clobber scan. Nothing can
    // match while no frozen record exists anywhere — the usual case for
    // leaf callees — so skip the cloned-op walk outright.
    let any_frozen = callee_frozen
        || !caller_frz.is_empty()
        || !st.region_frozen.is_empty()
        || !st.region_frozen_op.is_empty();
    // `PLIRON_INLINE_FROZENSKIP`: a load is recorded only when `frozen_of`
    // finds a record whose region `anc_or_self` puts on `entry`'s chain
    // (or a frozen param of the containing function, `caller_frz`). With
    // no region of the chain in `frozen_regions` (the same 64 steps), and
    // no record made by this call (`callee_frozen`), every walk below
    // comes back with nothing. `_CHECK=1` walks anyway and asserts that.
    let fskip = any_frozen
        && caller_frz.is_empty()
        && !callee_frozen
        && crate::env_is("PLIRON_INLINE_FROZENSKIP", "1")
        && {
            let mut b = entry;
            let mut on_chain = false;
            for _ in 0..64 {
                if st.frozen_regions.contains(&b) {
                    on_chain = true;
                    break;
                }
                match st.region_parent.get(b) {
                    Some(&p) if p != b => b = p,
                    _ => break,
                }
            }
            !on_chain
        };
    let fskip_check = fskip && crate::env_is("PLIRON_INLINE_FROZENSKIP_CHECK", "1");
    let mut nrec = 0usize;
    if any_frozen && (!fskip || fskip_check) {
        let mut pb_memo = PtrBaseMemo::default();
        let mut pb_mem: FxHashSet<Ptr<Operation>> = FxHashSet::default();
        let load_tid = <LoadOp as Op>::get_concrete_op_info().1;
        for &b in src {
            let Some(nb) = map.lookup_block(b) else {
                continue;
            };
            for op in nb.deref(ctx).iter(ctx) {
                if Operation::op_type_id(op, ctx) != load_tid {
                    continue;
                }
                let ptr = op.deref(ctx).get_operand(ctx, 0);
                pb_mem.clear();
                let Some((base, bl, Some(off))) =
                    ptr_base_memo(ctx, st, &preds, ptr, &mut pb_mem, Some(&mut pb_memo))
                else {
                    continue;
                };
                let Some((bytes, region)) =
                    frozen_of(ctx, st, &caller_frz, fentry, entry, base, bl, caller_la)
                else {
                    if dbg
                        && pliron_cfg::tracing_on()
                        && tracing::enabled!(target: "pliron::frozen", tracing::Level::DEBUG)
                    {
                        let bs = base
                            .defining_op()
                            .map(|o| OpDbg { op: o, ctx }.to_string())
                            .unwrap_or_default();
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::frozen", "frozen_args: miss {op:?} base {base:?} leaf {bl:?} off {off} {bs}")
                        };
                    }
                    continue;
                };
                let sz =
                    size_align(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).0 as i64;
                if off < 0 || off + sz > bytes as i64 {
                    continue;
                }
                st.frozen_loads.insert(op, region);
                nrec += 1;
                if dbg {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::frozen", "frozen_args: load {op:?} base {base:?} off {off} region {region:?}")
                    };
                }
            }
        }
        assert!(
            !fskip_check || nrec == 0,
            "PLIRON_INLINE_FROZENSKIP_CHECK: {callee} into {caller} recorded {nrec} frozen loads"
        );
    }
    for &(leaf, _, _) in &f.noalias {
        let Some((a, sub)) = leaf_arg(ctx, entry, leaf) else {
            continue;
        };
        if dbg {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::frozen", "frozen_args: na record leaf {leaf} a={a:?} entry={entry:?}")
            };
        }
        st.region_noalias.or_default(a).push(sub as u32);
    }
}

/// Keep the invariant that an invoke ends its block (`call; br`): ops after
/// an invoke run only when it returns, but block-level dominance (domcheck,
/// sroa-fwd, licm, ...) treats the landing-pad edge as leaving at the
/// block's end and would credit them to the pad. Lowering splits there
/// anyway. Splits `inv`'s block after it when more than a terminator
/// follows and returns the new (normal-path) block, tagged like the old one.
pub fn end_block_at_invoke(
    ctx: &mut Context,
    st: &mut State,
    inv: Ptr<Operation>,
) -> Option<Ptr<BasicBlock>> {
    let b = inv.deref(ctx).get_parent_block()?;
    let next = inv.get_next(ctx)?;
    if Some(next) == b.deref(ctx).iter(ctx).last() {
        return None;
    }
    let mut rw = IRRewriter::<DummyListener>::default();
    let nb = rw.split_block(ctx, b, OpInsertionPoint::AfterOperation(inv), None);
    BrOp::new(ctx, nb, vec![]).get_operation().insert_after(ctx, inv);
    if let Some(&r) = st.region_blocks.get(b) {
        st.region_blocks.insert(nb, r);
    }
    if let Some(&c) = st.prof_bcount.get(b) {
        st.prof_bcount.insert(nb, c);
    }
    Some(nb)
}

/// Under `PLIRON_SM_MARKFLOW`: the inlined callee's `_Unwind_Resume`,
/// now an invoke of the callsite's pad, still leaves the callee's frame —
/// every one of its locals dies there. Slotmerge can no longer treat that
/// resume as the end of every slot (the unwind lands in this frame's pad,
/// which reads the caller's), so say which ones: an `llvm.lifetime.end`
/// before it for each local that has one elsewhere (cloned from it, so
/// size and intrinsic type match). `PLIRON_INLINE_RESUME_ENDS=0` skips it.
///
/// A local of the clone's entry (`clones[0]`) dominates every resume.
/// One defined elsewhere — SROA's escape copies sit next to their calls,
/// an earlier inline's locals in its clone — gets an end only at the
/// resumes its block dominates within the clone, under
/// `PLIRON_INLINE_RESUME_DOM=1`; a use it doesn't dominate is invalid SSA
/// (`erase_unreachable`/`guardelim` panicked). `PLIRON_INLINE_RESUME_INFO=
/// <caller substr>` counts what each inline covered.
#[allow(clippy::too_many_arguments)]
fn resume_ends(
    ctx: &mut Context,
    st: &mut State,
    invokes: &[Ptr<Operation>],
    locals: &[Value],
    clones: &[Ptr<BasicBlock>],
    caller: &str,
    cs: &str,
) {
    if !crate::env_is("PLIRON_SM_MARKFLOW", "1") || !crate::pass_enabled("PLIRON_INLINE_RESUME_ENDS") {
        return;
    }
    let resumes: Vec<Ptr<Operation>> = invokes
        .iter()
        .copied()
        .filter(|&op| direct_callee(ctx, st, op).is_some_and(|c| c == "_Unwind_Resume"))
        .collect();
    if resumes.is_empty() {
        return;
    }
    let entry = clones[0];
    let def_block = |ctx: &Context, v: Value| v.defining_op().and_then(|o| o.deref(ctx).get_parent_block());
    let dom = crate::env_is("PLIRON_INLINE_RESUME_DOM", "1");
    // Resumes each non-entry local's block dominates, by the clone's dominator
    // tree (Cooper-Harvey-Kennedy over its RPO; the entry is the root, edges
    // leaving the clone are exits).
    let mut dominated: FxHashMap<Value, Vec<Ptr<Operation>>> = FxHashMap::default();
    // Resumes the clone entry reaches (the rest sit in dead code an
    // earlier inline left: no end needed there).
    let mut live_resumes: Vec<Ptr<Operation>> = resumes.clone();
    let in_clone: FxHashSet<Ptr<BasicBlock>> = clones.iter().copied().collect();
    if dom && locals.iter().any(|&a| def_block(ctx, a).is_some_and(|x| x != entry)) {
        let idx: FxHashMap<Ptr<BasicBlock>, usize> = clones.iter().enumerate().map(|(k, &b)| (b, k)).collect();
        let succ: Vec<Vec<usize>> =
            clones.iter().map(|&b| bsuccs(ctx, st, b).into_iter().filter_map(|w| idx.get(&w).copied()).collect()).collect();
        let n = clones.len();
        let (mut rpo, mut seen, mut work) = (Vec::with_capacity(n), vec![false; n], vec![(0usize, 0usize)]);
        seen[0] = true;
        while let Some((v, k)) = work.last_mut() {
            if let Some(&w) = succ[*v].get(*k) {
                *k += 1;
                if !seen[w] {
                    seen[w] = true;
                    work.push((w, 0));
                }
            } else {
                rpo.push(*v);
                work.pop();
            }
        }
        rpo.reverse();
        let mut num = vec![usize::MAX; n];
        for (k, &v) in rpo.iter().enumerate() {
            num[v] = k;
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        for &v in &rpo {
            for &w in &succ[v] {
                preds[w].push(v);
            }
        }
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &v in &rpo[1..] {
                let mut new = usize::MAX;
                for &p in preds[v].iter().filter(|&&p| idom[p] != usize::MAX) {
                    new = if new == usize::MAX {
                        p
                    } else {
                        let (mut x, mut y) = (p, new);
                        while x != y {
                            while num[x] > num[y] {
                                x = idom[x];
                            }
                            while num[y] > num[x] {
                                y = idom[y];
                            }
                        }
                        x
                    };
                }
                if new != idom[v] {
                    idom[v] = new;
                    changed = true;
                }
            }
        }
        live_resumes.retain(|r| idx.get(&r.deref(ctx).get_parent_block().unwrap()).is_some_and(|&ri| num[ri] != usize::MAX));
        let dominates = |x: usize, mut r: usize| {
            if num[r] == usize::MAX {
                return false;
            }
            while r != x && r != 0 {
                r = idom[r];
            }
            r == x
        };
        for &a in locals {
            let Some(x) = def_block(ctx, a).filter(|&x| x != entry) else { continue };
            let Some(&xi) = idx.get(&x) else { continue };
            let ord = |o: Ptr<Operation>| x.deref(ctx).iter(ctx).position(|p| p == o);
            let d: Vec<Ptr<Operation>> = resumes
                .iter()
                .copied()
                .filter(|&r| {
                    let rb = r.deref(ctx).get_parent_block().unwrap();
                    if rb == x {
                        a.defining_op().and_then(ord) < ord(r)
                    } else {
                        idx.get(&rb).is_some_and(|&ri| dominates(xi, ri))
                    }
                })
                .collect();
            dominated.insert(a, d);
        }
    }
    // `PLIRON_INLINE_RESUME_HOIST=1` (with DOM): a local whose block
    // misses a live resume moves to the clone entry first — every alloca
    // lowers to a static slot wherever it sits, so only SSA cares — and
    // then ends at every live resume. Its size must be a constant (moved
    // along when the clone defines it) or a value from outside the clone.
    let hoist = dom && crate::env_is("PLIRON_INLINE_RESUME_HOIST", "1");
    // A value defined where it dominates the clone entry.
    let above = |ctx: &Context, v: Value| def_block(ctx, v).is_none_or(|b| b == entry || !in_clone.contains(&b));
    // (entry, entry without an end, other, other without an end, other ended, hoisted)
    let mut n = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for &a in locals {
        let at_entry = def_block(ctx, a) == Some(entry);
        let Some(m) = a.uses_iter(ctx).map(|u| u.user_op()).find(|&m| {
            st.intrinsics.get(m).is_some_and(|n| n == "llvm.lifetime.end")
                && m.deref(ctx).operands(ctx).any(|v| v == a)
        }) else {
            if at_entry { n.1 += 1 } else { n.3 += 1 }
            continue;
        };
        let at: Vec<Ptr<Operation>> = if at_entry {
            n.0 += 1;
            resumes.clone()
        } else {
            n.2 += 1;
            let mut at = dominated.remove(&a).unwrap_or_default();
            if hoist
                && at.len() < live_resumes.len()
                && let Some(al) = a.defining_op()
                && in_clone.contains(&al.deref(ctx).get_parent_block().unwrap())
            {
                let sz = al.deref(ctx).get_operand(ctx, 0);
                let szop = sz.defining_op().filter(|_| !above(ctx, sz));
                if szop.is_none_or(|c| Operation::is_op::<ConstantOp>(c, ctx)) {
                    al.unlink(ctx);
                    al.insert_at_front(entry, ctx);
                    if let Some(c) = szop {
                        c.unlink(ctx);
                        c.insert_at_front(entry, ctx);
                    }
                    at = live_resumes.clone();
                    n.5 += 1;
                }
            }
            n.4 += !at.is_empty() as usize;
            at
        };
        let ci = Operation::get_op::<CallIntrinsicOp>(m, ctx).unwrap();
        let iname = ci.get_attr_llvm_intrinsic_name(ctx).unwrap().clone();
        let fty = TypedHandle::<FuncType>::from_handle(ci.get_attr_llvm_intrinsic_type(ctx).unwrap().clone().into(), ctx)
            .unwrap();
        let args: Vec<Value> = m.deref(ctx).operands(ctx).collect();
        // A size operand next to the original end needn't dominate a resume.
        if args.iter().any(|&v| v != a && !above(ctx, v)) {
            continue;
        }
        for r in at {
            let new = CallIntrinsicOp::new(ctx, iname.clone(), fty, args.clone()).get_operation();
            new.insert_before(ctx, r);
            st.intrinsics.insert(new, "llvm.lifetime.end".to_string());
        }
    }
    if let Some(f) = crate::env_get("PLIRON_INLINE_RESUME_INFO")
        && caller.contains(f)
    {
        eprintln!(
            "inline-resume: {caller} <- {cs}: resumes={} live={} entry={} entry-noend={} other={} other-noend={} other-ended={} hoisted={}",
            resumes.len(),
            live_resumes.len(),
            n.0,
            n.1,
            n.2,
            n.3,
            n.4,
            n.5
        );
    }
}

/// Returns the callsite block plus the freshly created blocks in region
/// order (`cont` follows `block`; callee clones sit at the region end), so
/// the rescan worklist can track the list without re-walking it.
// r[impl iropt.inline.eh]
fn inline_call(
    ctx: &mut Context,
    st: &mut State,
    rw: &mut IRRewriter<DummyListener>,
    call: Ptr<Operation>,
    callee: Ptr<Operation>,
    cs: &str,
    caller: &str,
    tags: &CalleeTags,
    mv: bool,
) -> (Ptr<BasicBlock>, Vec<(Ptr<BasicBlock>, Option<Vec<Ptr<Operation>>>)>) {
    inline_call_impl(ctx, st, rw, call, callee, cs, caller, tags, None, mv)
}

/// `PLIRON_INLINE_MOVE`: whether the inliner's dead-callee sweep (the
/// `deadfree` loop after each inline in `run`) will erase `cs` once this
/// site of `sym` is inlined, so that its body may move instead of being
/// cloned. The same tests as that loop, evaluated as `Adj::inlined` will
/// leave the call graph: this site gone, a site of `sym` added for each
/// call of the body (a body that calls itself keeps a caller).
fn erased_after_inline(ctx: &Context, st: &State, a: &Adj, sym: &str, cs: &str, tags: &CalleeTags) -> bool {
    if cs == sym || a.taken.contains(cs) || st.dead_fns.contains(cs) {
        return false;
    }
    let Some(f) = st.funcs.get(cs) else { return false };
    if f.linkage != Linkage::Local || !has_body(ctx, f.op) {
        return false;
    }
    let left = a.callers_of.get(cs).map_or(0, |v| v.len() - usize::from(v.iter().any(|x| x == sym)));
    left == 0 && !tags.call_ops.iter().any(|&(_, op)| direct_callee(ctx, st, op).is_some_and(|m| m == cs))
}

/// `PLIRON_INLINE_MOVE`: the body of a callee its last caller inlines is
/// spliced into the caller's region instead of cloned, leaving the state a
/// clone followed by the callee's erasure leaves. Blocks go to the region's
/// end in `src` order, as clones would; `map` and `pairs` are the identity
/// over the body, so every side-table copy `inline_call_impl` makes from a
/// callee entity to its clone rewrites the entry in place. Entries a clone
/// would not have received (tables `callee_tags` does not list, and the
/// conditional copies below) are dropped: after a clone they would sit on
/// a dead callee entity.
fn move_blocks_into(
    ctx: &mut Context,
    st: &mut State,
    src: &[Ptr<BasicBlock>],
    region: Ptr<pliron::region::Region>,
    map: &mut IrMapping,
    pairs: &mut Vec<(Ptr<Operation>, Ptr<Operation>)>,
) {
    pairs.clear();
    let vals = !(st.lt_root.is_empty()
        && st.escape_copies.is_empty()
        && st.homes.is_empty()
        && st.sroa_defer.is_empty()
        && st.sroa_why.is_empty()
        && st.frozen.is_empty()
        && st.noalias.is_empty()
        && st.region_nn_op.is_empty()
        && st.nnargs.is_empty());
    // `PLIRON_INLINE_MOVEKIND`: `lt_root`, `escape_copies`, `homes`,
    // `sroa_defer` and `sroa_why` key allocas (SROA's slices and copies,
    // memcpyopt's homes); `frozen`, `noalias` and `nnargs` key block
    // parameters (entry params, an inlined call's continuation param). A
    // value never changes kind, so the other removes find nothing.
    let kind = crate::env_is("PLIRON_INLINE_MOVEKIND", "1");
    // `alloca`: `Some(true)` an alloca result, `Some(false)` another op's
    // result, `None` a block parameter.
    let drop_val = |st: &mut State, v: Value, alloca: Option<bool>| {
        if vals {
            let (a, p) = if kind { (alloca == Some(true), alloca.is_none()) } else { (true, true) };
            if a {
                st.lt_root.remove(v);
                st.escape_copies.remove(v);
                st.homes.remove(v);
                st.sroa_defer.remove(v);
                st.sroa_why.remove(v);
            } else {
                debug_assert!(
                    !st.lt_root.contains(v)
                        && !st.escape_copies.contains(v)
                        && !st.homes.contains(v)
                        && !st.sroa_defer.contains(v)
                        && !st.sroa_why.contains(v),
                    "move_blocks_into: alloca table keys a non-alloca value"
                );
            }
            if p {
                st.frozen.remove(v);
                st.noalias.remove(v);
                st.nnargs.remove(v);
            } else {
                debug_assert!(
                    !st.frozen.contains(v) && !st.noalias.contains(v) && !st.nnargs.contains(v),
                    "move_blocks_into: parameter table keys an op result"
                );
            }
            st.region_nn_op.remove(v);
        }
    };
    let call_tid = <CallOp as Op>::get_concrete_op_info().1;
    let icall_tid = <CallIntrinsicOp as Op>::get_concrete_op_info().1;
    let icmp_tid = <pliron_llvm::ops::ICmpOp as Op>::get_concrete_op_info().1;
    let func_tid = <FuncOp as Op>::get_concrete_op_info().1;
    let alloca_tid = <AllocaOp as Op>::get_concrete_op_info().1;
    for &b in src {
        b.unlink(ctx);
        b.insert_at_back(region, ctx);
        map.map_block(b, b);
        for a in b.deref(ctx).arguments(ctx) {
            map.map_value(a, a);
            drop_val(st, a, None);
        }
        for op in b.deref(ctx).iter(ctx) {
            pairs.push((op, op));
            // `PLIRON_INLINE_MOVEKIND`: these tables key only ops of one
            // kind (calls; the builder's `icmp`s for `ne_null`/`eq_null`;
            // `FuncOp`s for `dead_unopt_ops`), and an op never changes
            // kind, so on any other op each remove finds nothing.
            let tid = Operation::op_type_id(op, ctx);
            let alloca = Some(tid == alloca_tid);
            for r in op.deref(ctx).results(ctx) {
                map.map_value(r, r);
                drop_val(st, r, alloca);
            }
            let call = !kind || tid == call_tid || tid == icall_tid;
            if !call {
                debug_assert!(
                    !st.invokes.contains(op)
                        && !st.icp_calls.contains_key(&op)
                        && !st.inline_hist.contains(op)
                        && !st.memop_hints.contains(op)
                        && !st.fmtfast_sites.contains(op)
                        && !st.icall_sites.contains(op),
                    "move_blocks_into: call table keys a non-call op"
                );
            }
            if call {
                // Copied only from a call (`calls`) / an intrinsic.
                if !st.calls.contains(op) {
                    st.invokes.remove(op);
                    st.icp_calls.remove(&op);
                    st.inline_hist.remove(op);
                }
                if !st.intrinsics.contains(op) {
                    st.memop_hints.remove(op);
                }
                st.fmtfast_sites.remove(op);
                st.icall_sites.remove(op);
            }
            if !kind || tid == icmp_tid {
                st.ne_null.remove(op);
                st.eq_null.remove(op);
            } else {
                debug_assert!(
                    !st.ne_null.contains(op) && !st.eq_null.contains(op),
                    "move_blocks_into: null-compare table keys a non-icmp op"
                );
            }
            st.invariant.remove(op);
            if !kind || tid == func_tid {
                st.dead_unopt_ops.remove(&op);
            }
        }
    }
}

/// Partial inlining for `fastpath`: the blocks `part` of `callee` are
/// cloned in front of `call`, and `call` stays, in a block of its own that
/// every edge leaving `part` enters.
///
/// ```text
/// before:  ...; r = call f(a); rest(r)
/// after:   ...; br entry'(a)
///   part': the clones; a `return v` is `br cont(v')`, an edge to a block
///          outside `part` and an edge of `cut` is `br slow`
///   slow:  r = call f(a); br cont(r)
///   cont(r'): rest(r')
/// ```
///
/// The caller of this function owes: `part[0]` is the callee's entry;
/// every block of `part` is reached from the entry through `part` alone
/// (so every value a clone reads is a clone, a parameter or a global);
/// `part` without the edges `cut` (block, successor index) has no cycle
/// and still reaches each block from the entry; its ops write nothing but
/// the callee's own frame and none of them unwinds; `call` is a direct
/// call of a function with this signature (it may have a landing pad,
/// which it keeps). Then running the clones and falling into `slow` is
/// running nothing, and reaching `cont` from a clone is the call.
///
/// The clones join the call site's region and take no scoped facts of the
/// callee (region tags, frozen and `noalias` records): absent facts are
/// conservative. Returns the blocks it made (the clones, `slow` and the
/// edge blocks), not the block that now holds what followed the call.
pub(crate) fn inline_prefix(
    ctx: &mut Context,
    st: &mut State,
    rw: &mut IRRewriter<DummyListener>,
    call: Ptr<Operation>,
    callee: Ptr<Operation>,
    cs: &str,
    caller: &str,
    part: &[Ptr<BasicBlock>],
    cut: &[(Ptr<BasicBlock>, usize)],
) -> Vec<Ptr<BasicBlock>> {
    let tags = callee_tags(ctx, st, callee);
    inline_call_impl(ctx, st, rw, call, callee, cs, caller, &tags, Some((part, cut)), false)
        .1
        .into_iter()
        .map(|(b, _)| b)
        .collect()
}

fn inline_call_impl(
    ctx: &mut Context,
    st: &mut State,
    rw: &mut IRRewriter<DummyListener>,
    call: Ptr<Operation>,
    callee: Ptr<Operation>,
    cs: &str,
    caller: &str,
    tags: &CalleeTags,
    part: Option<(&[Ptr<BasicBlock>], &[(Ptr<BasicBlock>, usize)])>,
    mv: bool,
) -> (
    Ptr<BasicBlock>,
    Vec<(Ptr<BasicBlock>, Option<Vec<Ptr<Operation>>>)>,
) {
    let (part, cut) = (part.map(|p| p.0), part.map(|p| p.1).unwrap_or(&[]));
    let block = call.deref(ctx).get_parent_block().unwrap();
    let region = block.deref(ctx).get_parent_region().unwrap();
    let args = Operation::get_op::<CallOp>(call, ctx).unwrap().args(ctx);
    let res = (call.deref(ctx).get_num_results() > 0).then(|| call.deref(ctx).get_result(ctx, 0));
    let unwind = if part.is_some() { None } else { st.invokes.remove(call) };
    let cont = rw.split_block(ctx, block, OpInsertionPoint::AfterOperation(call), None);
    // PGO: scale the callee's counts by callsite/entry so cloned blocks
    // carry an honest count into the caller (LLVM's scaling rule).
    let callsite_c = st.prof_bcount.get(block).copied();
    if let Some(c) = callsite_c {
        st.prof_bcount.insert(cont, c);
    }
    let callee_entry = st.prof.get(callee).and_then(|p| p.blocks.first().copied());
    let scale = |x: u64| match (callsite_c, callee_entry) {
        // Never round a block that ran, cloned into a site that ran, down
        // to 0: a zero count means "cold" to every consumer (the inliner
        // rejects its call sites outright, layout moves it out of line),
        // and a callee with a large entry count scaled into a rarer site
        // truncated most of its body to exactly that.
        (Some(c), Some(e)) => {
            let v = ((x as u128 * c as u128) / e.max(1) as u128) as u64;
            if v == 0 && x > 0 && c > 0 { 1 } else { v }
        }
        _ => x,
    };

    if let (Some(c), Some(e)) = (callsite_c, callee_entry)
        && c > e.saturating_mul(2)
    {
        pliron_cfg::remark!("pgoscale", caller, cs; "site={c} entry={e}");
    }
    let src: &[Ptr<BasicBlock>] = part.unwrap_or(&tags.src);
    let mut map = IrMapping::bounded(tags.vb, tags.ob, tags.bb);
    // `inline_prefix`: `slow` holds the call, and each block outside
    // `part` that a clone would branch to is mapped to it ahead of the
    // cloning (through a block that takes the edge's arguments, when the
    // target has parameters).
    let inside: FxHashSet<Ptr<BasicBlock>> = part.map(|p| p.iter().copied().collect()).unwrap_or_default();
    let mut part_new: Vec<Ptr<BasicBlock>> = Vec::new();
    let slow = part.map(|p| {
        let slow = BasicBlock::new(ctx, None, vec![]);
        slow.insert_at_back(region, ctx);
        part_new.push(slow);
        for &b in p {
            let Some(t) = b.deref(ctx).get_tail() else { continue };
            let succs: Vec<Ptr<BasicBlock>> = t.deref(ctx).successors(ctx).collect();
            for s in succs {
                if inside.contains(&s) || map.lookup_block(s).is_some() {
                    continue;
                }
                let tys: Vec<pliron::r#type::TypeHandle> = s.deref(ctx).arguments(ctx).map(|a| a.get_type(ctx)).collect();
                let to = if tys.is_empty() {
                    slow
                } else {
                    let via = BasicBlock::new(ctx, None, tys);
                    via.insert_at_back(region, ctx);
                    BrOp::new(ctx, slow, vec![]).get_operation().insert_at_back(via, ctx);
                    part_new.push(via);
                    via
                };
                map.map_block(s, to);
            }
        }
        slow
    });
    // A whole-body clone reads its ops back from `pairs` by body position
    // (`ops_pos`, `call_pos`); a partial one (`part`) from the op map.
    let mut pairs: Vec<(Ptr<Operation>, Ptr<Operation>)> = Vec::new();
    if part.is_none() {
        map.skip_top_ops();
    }
    if mv && part.is_none() {
        move_blocks_into(ctx, st, src, region, &mut map, &mut pairs);
    } else {
        clone_blocks_into_pairs(src, region, ctx, rw, &mut map, &mut pairs);
    }
    // (Tags out of step with the body fall back to a search of `pairs`:
    // the same answer the op map gave.)
    let clone_of = |k: usize, op: Ptr<Operation>, pos: &[u32]| -> Option<Ptr<Operation>> {
        if part.is_some() {
            return map.lookup_op(op);
        }
        match pairs.get(pos[k] as usize) {
            Some(&(s, n)) if s == op => Some(n),
            _ => pairs.iter().find(|p| p.0 == op).map(|p| p.1),
        }
    };
    // `cut` edges join two clones: send each to `slow` instead.
    if let Some(slow) = slow {
        for &(b, i) in cut {
            let term = map.lookup_block(b).unwrap().deref(ctx).get_tail().unwrap();
            let old = term.deref(ctx).get_successor(ctx, i);
            let tys: Vec<pliron::r#type::TypeHandle> = old.deref(ctx).arguments(ctx).map(|a| a.get_type(ctx)).collect();
            let to = if tys.is_empty() {
                slow
            } else {
                let via = BasicBlock::new(ctx, None, tys);
                via.insert_at_back(region, ctx);
                BrOp::new(ctx, slow, vec![]).get_operation().insert_at_back(via, ctx);
                part_new.push(via);
                via
            };
            Operation::replace_successor(term, ctx, i, to);
        }
    }
    if part.is_some()
        && let Some(&r) = st.region_blocks.get(block)
    {
        for &b in src {
            st.region_blocks.insert(map.lookup_block(b).unwrap(), r);
        }
        for &nb in &part_new {
            st.region_blocks.insert(nb, r);
        }
    }
    // Debug info: the clones now run inlined at the call, so their
    // inlined-at chains continue at its location.
    let site = call.deref(ctx).dbg_loc();
    let mut dbg_memo = FxHashMap::default();
    if site != 0
        && let Some(d) = st.dbg.as_deref_mut()
    {
        let memo = &mut dbg_memo;
        let mut dbg_ops: Vec<Ptr<Operation>> = Vec::new();
        for &b in src {
            let nb = map.lookup_block(b).unwrap();
            ops_into(ctx, nb, &mut dbg_ops);
            for &op in &dbg_ops {
                let l = op.deref(ctx).dbg_loc();
                if l != 0 {
                    let n = d.inline_at(l, site, memo);
                    op.deref_mut(ctx).set_loc(pliron::location::Location::Dbg(n));
                }
            }
        }
    }
    // Region ids are `Ptr<BasicBlock>`s in the source's block space: every
    // record copied below must remap through `map` so a tag anchored at
    // the callee's own entry (or a nested clone's) resolves inside the
    // clone — verbatim copies point at blocks the caller's `region_blocks`
    // never maps, and licm's ancestry walk dead-ends on them.
    let remap = |r: Ptr<BasicBlock>| map.lookup_block(r).unwrap_or(r);
    for &(b, m) in &tags.blocks {
        if part.is_some() && !inside.contains(&b) {
            continue;
        }
        let nb = map.lookup_block(b).unwrap();
        if m & B_REGION != 0 && part.is_none() {
            st.region_blocks.insert(nb, remap(st.region_blocks[b]));
        }
        if m & B_PARENT != 0 && part.is_none() {
            st.region_parent.insert(nb, remap(st.region_parent[b]));
        }
        if m & B_BCOUNT != 0 {
            st.prof_bcount.insert(nb, scale(st.prof_bcount[b]));
        }
    }
    // The clone's own locals (for `resume_ends`).
    let mut locals: Vec<Value> = Vec::new();
    for &(v, m) in &tags.vals {
        let Some(nv) = map.lookup_value(v) else {
            continue;
        };
        if m & V_ALLOCAS != 0 {
            st.allocas.insert(nv, st.allocas[v]);
            locals.push(nv);
            // The clone's variables are the inlined instance's. When moving
            // (`mv && part.is_none()`, `nv == v`), take the entry out first so
            // `d.declare` creates a fresh group instead of appending to the
            // callee's (and drops it when `site == 0`, matching cloning).
            if let Some(d) = st.dbg.as_deref_mut()
                && let Some(g) = if mv && part.is_none() {
                    d.alloca_decls.remove(&v)
                } else {
                    d.alloca_decls.get(&v).copied()
                }
                && site != 0
            {
                for di in d.groups[g as usize].clone() {
                    let mut dc = d.decls[di as usize].clone();
                    dc.loc = d.inline_at(dc.loc, site, &mut dbg_memo);
                    d.declare(nv, dc);
                }
            }
        }
        if m & V_DBGNOTE != 0
            && let Some(d) = st.dbg.as_deref_mut()
        {
            // The clone holds the inlined instance's pieces. When moving
            // (`mv && part.is_none()`, `nv == v`), replace instead of
            // appending to the callee's existing piece list.
            let mut notes = ctx.dbg_notes.borrow_mut();
            let ids = if mv && part.is_none() {
                notes.remove(&v)
            } else {
                notes.get(&v).cloned()
            };
            if let Some(ids) = ids {
                let mut nids = NoteIds::new();
                for id in ids {
                    let mut pc = d.pieces.get_mut().unwrap().list[id as usize];
                    if site != 0 {
                        pc.loc = d.inline_at(pc.loc, site, &mut dbg_memo);
                    }
                    nids.push(d.pieces.get_mut().unwrap().id(pc));
                }
                notes.entry(nv).or_default().extend(nids);
            }
        }
        if m & V_PROMOTED != 0 {
            st.promoted.insert(nv, st.promoted[v]);
        }
        if m & V_LTSLICES != 0 {
            let sl: Vec<Value> = st.lt_slices[v].iter().filter_map(|&x| map.lookup_value(x)).collect();
            st.lt_slices.insert(nv, sl);
        }
        if m & V_CONSTS != 0 {
            st.consts.insert(nv, st.consts[v].clone());
        }
        if part.is_some() {
            continue;
        }
        if m & V_RFROZEN != 0 {
            let f: Vec<_> = st.region_frozen[v]
                .iter()
                .map(|&(s, b, r)| (s, b, remap(r)))
                .collect();
            st.frozen_regions.extend(f.iter().map(|x| x.2));
            st.region_frozen.insert(nv, f);
        }
        if m & V_RNOALIAS != 0 {
            st.region_noalias.insert(nv, st.region_noalias[v].clone());
        }
        if m & V_RFROZEN_OP != 0 {
            let f: Vec<_> = st.region_frozen_op[v]
                .iter()
                .map(|&(b, r)| (b, remap(r)))
                .collect();
            st.frozen_regions.extend(f.iter().map(|x| x.1));
            st.region_frozen_op.insert(nv, f);
        }
    }
    // History node for calls cloned out of this body, pushed on first use.
    let parent = st.inline_hist.get(call).copied().unwrap_or(u32::MAX);
    // A promoted call (`devirt::promote`) is being inlined.
    if !st.icp_calls.is_empty()
        && let Some(r) = st.icp_calls.remove(&call)
    {
        st.icp_inlined.push(r);
    }
    let mut hist_node = None;
    // Plain calls of the body that become invokes to this callsite's pad.
    let mut fresh_invokes: Vec<Ptr<Operation>> = Vec::new();
    for (k, &(op, m)) in tags.ops.iter().enumerate() {
        let Some(new) = clone_of(k, op, &tags.ops_pos) else {
            continue;
        };
        if m & OP_CALLS != 0 {
            let node = *hist_node.get_or_insert_with(|| {
                st.inline_hist_nodes.push((callee, parent));
                st.inline_hist_nodes.len() as u32 - 1
            });
            st.inline_hist.insert(new, node);
            st.calls.insert(new, st.calls[op].clone());
            // A promoted call (`devirt::promote`) cloned with its caller.
            if !st.icp_calls.is_empty()
                && let Some(r) = st.icp_calls.get(&op).cloned()
            {
                st.icp_calls.insert(new, r);
            }
            if let Some(&(lp, catch)) = st.invokes.get(op) {
                // Inlined under a catch invoke (`PLIRON_INLINE_EHCATCH`), the
                // body's own pads catch too: the unwinder's search phase stops
                // at this frame, the pad runs its cleanup, and its
                // `_Unwind_Resume`, now an invoke of the site's pad, lands in
                // the catch (LLVM's landingpad clause merging).
                let catch = catch || unwind.is_some_and(|u| u.1);
                st.invokes
                    .insert(ctx, new, (map.lookup_block(lp).unwrap(), catch));
            } else if let Some(u) = unwind {
                st.invokes.insert(ctx, new, u);
                fresh_invokes.push(new);
            }
        }
        if m & OP_INTRINSICS != 0 {
            let iname = &st.intrinsics[op];
            // Funclet EH (`cleanup_ret None` on Windows/wasm) rethrows via
            // `pliron.eh.rethrow; unreachable`. When inlined into an invoke
            // callsite, rethrowing would escape past the caller's landing pad
            // (`ScopeGuard` drops skipped in hashbrown/rayon under PLIRON_SEH=1);
            // branch straight to the caller's pad instead (matching `cleanup_ret
            // Some(bb)`).
            if iname == "pliron.eh.rethrow"
                && let Some((caller_lp, _)) = unwind
                && caller_lp.deref(ctx).get_num_arguments() == 0
            {
                let blk = new.deref(ctx).get_parent_block().unwrap();
                let mut tail = Vec::new();
                let mut seen = false;
                for bop in blk.deref(ctx).iter(ctx) {
                    if bop == new {
                        seen = true;
                    }
                    if seen {
                        tail.push(bop);
                    }
                }
                let br = BrOp::new(ctx, caller_lp, vec![]).get_operation();
                br.insert_before(ctx, new);
                for top in tail {
                    Operation::erase(top, ctx);
                }
                continue;
            }
            st.intrinsics.insert(new, iname.clone());
            if let Some(&h) = st.memop_hints.get(op) {
                st.memop_hints.insert(new, h);
            }
        }
        if m & OP_RMW != 0 {
            st.rmw.insert(new, st.rmw[op].clone());
        }
        if m & OP_EXPECT != 0 {
            st.expect.insert(new, st.expect[op]);
        }
        if m & OP_PROF_EDGES != 0 {
            st.prof_edges
                .insert(new, st.prof_edges[op].iter().map(|&c| scale(c)).collect());
        }
        if m & OP_VOLATILE != 0 {
            st.volatile.insert(new);
        }
        if m & OP_NONNULL != 0 {
            st.nonnull.insert(new);
        }
        if m & OP_INBOUNDS != 0 {
            st.inbounds.insert(new);
        }
        if m & OP_FROZEN_LOADS != 0 && part.is_none() {
            st.frozen_loads.insert(new, remap(st.frozen_loads[op]));
        }
        if m & OP_RETURN != 0 {
            let r = Operation::get_op::<ReturnOp>(new, ctx).unwrap();
            let rv: Vec<_> = r.retval(ctx).into_iter().collect();
            let br = BrOp::new(ctx, cont, rv).get_operation();
            br.insert_before(ctx, new);
            Operation::erase(new, ctx);
        }
    }
    // Call ops each clone block carries, in op order — the rescan
    // worklist iterates them instead of re-walking the clone. A call an
    // invoke split (`end_block_at_invoke`) moved into a tail block reports
    // that tail as its parent and is picked up by the tail's own scan.
    let clone_blocks: Vec<Ptr<BasicBlock>> =
        src.iter().map(|b| map.lookup_block(*b).unwrap()).collect();
    let mut clone_calls: Vec<Vec<Ptr<Operation>>> = vec![Vec::new(); src.len()];
    if part.is_none() {
        // `call_ops` is in `tags.src` order and `src` is `tags.src`: a
        // monotonic merge, no per-call hash lookup.
        let mut i = 0usize;
        for (k, &(sb, op)) in tags.call_ops.iter().enumerate() {
            while i < src.len() && src[i] != sb {
                i += 1;
            }
            if i < src.len()
                && let Some(new) = clone_of(k, op, &tags.call_pos)
            {
                clone_calls[i].push(new);
            }
        }
    } else {
        let pos: FxHashMap<Ptr<BasicBlock>, usize> =
            src.iter().enumerate().map(|(i, &b)| (b, i)).collect();
        for &(sb, op) in &tags.call_ops {
            if let Some(&i) = pos.get(&sb)
                && let Some(new) = map.lookup_op(op)
            {
                clone_calls[i].push(new);
            }
        }
    }
    if unwind.is_some() {
        resume_ends(ctx, st, &fresh_invokes, &locals, &clone_blocks, caller, cs);
    }
    if let Some(res) = res {
        let ty = res.get_type(ctx);
        BasicBlock::push_argument(cont, ctx, ty);
        let arg = cont.deref(ctx).get_argument(ctx, 0);
        res.replace_all_uses_with(ctx, &arg);
        // Every `ret` of the clone feeds `arg`: rustc's `nonnull` return
        // attribute holds for it (LLVM's inliner keeps return attributes
        // the same way). Opt-in: `PLIRON_RETNN=1`.
        if let Some(m) = st.funcs.get(cs).map(|f| f.ret_nonnull).filter(|&m| m != 0)
            && pliron_cfg::env_is("PLIRON_RETNN", "1")
        {
            // Only pointer leaves (a mismatch means the ABI and IR disagree).
            let ptrs = crate::types::leaf_is_ptr(ctx, ty);
            let m = (0..ptrs.len().min(64)).filter(|&k| ptrs[k] && m & (1 << k) != 0).fold(0u64, |a, k| a | 1 << k);
            if m != 0 {
                st.nnargs.insert(arg, m);
            }
        }
    }
    // Create the branch to the clone before `frozen_args` so its
    // predecessor map sees the callsite edge — the clone entry's sole pred
    // is what lets `store_src` walk back to the args-tuple stores.
    let entry = map.lookup_block(src[0]).unwrap();
    let br = BrOp::new(ctx, entry, args.clone()).get_operation();
    br.insert_before(ctx, call);
    if let Some(slow) = slow {
        // The call's own result has one use left to gain: the edge to
        // `cont` (its other uses read `cont`'s parameter now).
        call.unlink(ctx);
        call.insert_at_back(slow, ctx);
        let rv: Vec<Value> = res.into_iter().collect();
        BrOp::new(ctx, cont, rv).get_operation().insert_at_back(slow, ctx);
        // The blocks made here: not `cont`, which is the caller's own code.
        let news = clone_blocks
            .into_iter()
            .zip(clone_calls)
            .map(|(b, calls)| (b, Some(calls)))
            .chain(part_new.into_iter().map(|b| (b, None)))
            .collect();
        return (block, news);
    }
    frozen_args(ctx, st, cs, caller, src, &map, &args, block);
    nonnull_args(ctx, st, cs, src, &map, &args);
    st.calls.remove(call);
    Operation::erase(call, ctx);
    // An invoke ends its block (`call; br`): ops after it run only on the
    // normal-return path, but block-level dominance (domcheck, sroa-fwd,
    // ...) would credit them to the landing pad too. A body call that
    // became an invoke here sits mid-block — split after it, as lowering
    // does anyway (nu_command `copy_on_thread`: sroa-fwd forwarded a store
    // into cleanup code, 2026-10-22).
    let split_blocks: Vec<_> = fresh_invokes
        .into_iter()
        .filter_map(|n| end_block_at_invoke(ctx, st, n))
        .collect();
    let news = std::iter::once((cont, None))
        .chain(
            clone_blocks
                .into_iter()
                .zip(clone_calls)
                .map(|(b, calls)| (b, Some(calls))),
        )
        .chain(split_blocks.into_iter().map(|b| (b, None)))
        .collect();
    (block, news)
}

#[cfg(test)]
mod coldkeep_tests {
    use super::{is_drop_glue, wasm_cold_keep, wasm_leaf_ok};

    #[test]
    fn wasm_leaf_waiver_checks_warm_size_and_callers() {
        assert!(wasm_leaf_ok(true, 0, 159, 320, Some(3), 3));
        assert!(wasm_leaf_ok(true, 0, 188, 320, Some(1), 3));
        assert!(wasm_leaf_ok(true, 0, 299, 320, Some(2), 3));
        assert!(!wasm_leaf_ok(false, 0, 159, 320, Some(1), 3));
        assert!(!wasm_leaf_ok(true, 1, 159, 320, Some(1), 3));
        assert!(!wasm_leaf_ok(true, 0, 321, 320, Some(1), 3));
        assert!(!wasm_leaf_ok(true, 0, 159, 320, Some(5), 3));
        assert!(!wasm_leaf_ok(true, 0, 159, 320, Some(6), 3));
        assert!(!wasm_leaf_ok(true, 0, 159, 320, None, 3));
        assert!(wasm_leaf_ok(true, 0, 159, 320, None, 0));
    }

    #[test]
    fn keep_matches_hash_num_str_parse() {
        assert!(wasm_cold_keep(
            "_RNvXs3_NtNtCsew6TSQKploy_4core4hash3sipINtB5_6HasherNtB5_11Sip13RoundsE"
        ));
        assert!(wasm_cold_keep(
            "_RNvMsB_NtCsew6TSQKploy_4core3numm27from_ascii_bytes_radix_impl"
        ));
        assert!(wasm_cold_keep(
            "_RNvMs2_NtNtNtCsew6TSQKploy_4core3num3imp6bignumNtB5_8Big32x4010mul_digits"
        ));
        assert!(wasm_cold_keep(
            "_RNvNtNtCsew6TSQKploy_4core3str11validations19run_utf8_validation"
        ));
        assert!(wasm_cold_keep(
            "_RNvXNtNtCsew6TSQKploy_4core4char6decodeINtB2_11DecodeUtf16"
        ));
        assert!(wasm_cold_keep(
            "_RNvMs2_NtNtCslyoFghIStgp_3lib3ast5parseINtB5_7ParserIQNtB5_6ParserE4bumpB9_"
        ));
        assert!(wasm_cold_keep(
            "_RNvNtCslyoFghIStgp_3lib5debug11utf8_decode"
        ));
    }

    #[test]
    fn keep_rejects_fmt_num_alloc_math() {
        // `fmt::num` must NOT match via a bare `3num` substring.
        assert!(!wasm_cold_keep(
            "_RNvXsX_NtNtCsew6TSQKploy_4core3fmt3numyNtB7_5Debug3fmt"
        ));
        assert!(!wasm_cold_keep(
            "_RNvMsa_NtCsew6TSQKploy_4core3fmtNtB5_9Formatter9write_fmt"
        ));
        assert!(!wasm_cold_keep(
            "_RNvMs8_NtCseNTGQnV141q_5alloc7raw_vecNtB5_11RawVecInner11finish_grow"
        ));
        assert!(!wasm_cold_keep(
            "_RNvNtNtNtCsf5r1dCIKy5h_17compiler_builtins4math9libm_math6scalbn6scalbn"
        ));
    }

    #[test]
    fn warm_body_bound_spends_the_loop_bonus() {
        use super::warm_ops_bound;
        // The bonus budget on top of the base limit: a warm-leaf callee's
        // per-iteration body may spend it (num-bigint-dig's `mac_digit`,
        // 352 warm ops, past the 320 base but inside the bonus budget).
        assert_eq!(warm_ops_bound(320, 8), 960);
        assert!(352 <= warm_ops_bound(320, 8));
        assert!(352 > warm_ops_bound(320, 0));
        // `PLIRON_INLINE_LOOP=0` restores the old base-limit bound.
        assert_eq!(warm_ops_bound(320, 0), 320);
    }

    #[test]
    fn warm_loop_leafish_uses_warm_calls_and_warm_body() {
        use super::warm_loop_leafish;
        assert!(warm_loop_leafish(0, 773, 9, 512, 8, 2));
        assert!(warm_loop_leafish(2, 352, 4, 320, 8, 2));
        assert!(!warm_loop_leafish(3, 352, 9, 320, 8, 2));
        assert!(!warm_loop_leafish(0, 1537, 9, 512, 8, 2));
        assert!(!warm_loop_leafish(0, 773, 0, 512, 8, 2));
    }

    #[test]
    fn drop_glue_matches() {
        assert!(is_drop_glue(
            "_RINvNtCscyJ6arFbMDT_4core3ptr9drop_glueINtNtCscu5Z4uCmBC0_5alloc5boxed3BoxNtNtCs31JiNmLaWF1_12regex_syntax3ast8ClassSetEEB1e_"
        ));
        assert!(is_drop_glue("_RINvNtCscyJ6arFbMDT_4core3ptr13drop_in_placeNtNtCs31JiNmLaWF1_12regex_syntax3ast3AstEBH_"));
        assert!(!is_drop_glue(
            "_RNvMs7_NtCscu5Z4uCmBC0_5alloc5boxedINtB5_3BoxNtNtCs31JiNmLaWF1_12regex_syntax3ast8ClassSetE3newBL_"
        ));
    }

    #[test]
    fn freeframe_cap_zero_restores_old_ceiling() {
        use super::freeframe_cap;
        assert_eq!(freeframe_cap(None), 1600);
        assert_eq!(freeframe_cap(Some("0")), 3500);
        assert_eq!(freeframe_cap(Some("2000")), 2000);
        assert_eq!(freeframe_cap(Some("invalid")), 1600);
    }

    #[test]
    fn free_big_frame_only_blocks_dense_large_merges() {
        use super::free_big_frame_blocked;
        // A dense EH parser/combinator body past the non-loop frame cap is
        // blocked in default once mode, including the serde/toml shape.
        assert!(free_big_frame_blocked("1", 900, true, 3, 1601, false, 1600));
        assert!(free_big_frame_blocked("1", 900, false, 6, 1601, false, 1600));
        // Sparse warm-call bodies, small bodies, explicit once modes, and
        // merges still under the cap keep the old free-inline behavior.
        assert!(!free_big_frame_blocked("1", 900, true, 2, 1601, false, 1600));
        assert!(!free_big_frame_blocked("1", 500, true, 3, 1601, false, 1600));
        assert!(!free_big_frame_blocked("2", 900, true, 3, 1601, false, 1600));
        assert!(!free_big_frame_blocked("1", 900, true, 3, 1600, false, 1600));
        // Loop sites retain the wider frame budget.
        assert!(!free_big_frame_blocked("1", 900, true, 3, 1601, true, 1600));
        assert!(free_big_frame_blocked("1", 900, true, 3, 6001, true, 1600));
    }

    #[test]
    fn growth_mult_keeps_hash_one_under_cap() {
        // Default native growth budget = 4 * 320 = 1280 ops: leaves `hash_one`
        // (~930 ops) inside budget while capping multi-thousand-op cold bloat.
        assert_eq!(super::GROWTH_MULT, 4);
        assert!(320 * super::GROWTH_MULT >= 1000);
        assert!(320 * super::GROWTH_MULT <= 1600);
    }

    #[test]
    fn shaped_hint_keeps_leaves_and_loop_sites_generous() {
        use super::shaped_hint_parts;
        assert_eq!(shaped_hint_parts(4, 0, 0, false, false), 4);
        assert_eq!(shaped_hint_parts(4, 6, 600, true, true), 4);
        // Sparse warm calls in a large body are memory-loop work and keep
        // the full hint even when EH scaffolding is present.
        assert_eq!(shaped_hint_parts(4, 3, 828, true, false), 4);
        assert_eq!(shaped_hint_parts(4, 1, 349, true, false), 4);
        // Dense warm-call parser combinators drop to LLVM's hint band.
        assert_eq!(shaped_hint_parts(4, 6, 682, true, false), 2);
        assert_eq!(shaped_hint_parts(4, 14, 975, true, false), 2);
        assert_eq!(shaped_hint_parts(4, 6, 600, false, false), 2);
        assert_eq!(shaped_hint_parts(3, 6, 600, false, false), 2);
        assert_eq!(shaped_hint_parts(1, 0, 0, false, false), 1);
    }

    #[test]
    fn use_save_is_capped_per_arg_and_per_site() {
        use super::{capped_use_save, FOLD_USE, FOLD_USE_ARG_CAP, MEM_USE, MEM_USE_ARG_CAP};
        assert_eq!(
            capped_use_save([100].into_iter(), MEM_USE, MEM_USE_ARG_CAP, usize::MAX),
            4 * MEM_USE
        );
        assert_eq!(
            capped_use_save([100].into_iter(), FOLD_USE, FOLD_USE_ARG_CAP, usize::MAX),
            8 * FOLD_USE
        );
        assert_eq!(
            capped_use_save([4, 4, 4, 4].into_iter(), MEM_USE, MEM_USE_ARG_CAP, 160),
            160
        );
        assert_eq!(
            capped_use_save([1, 2].into_iter(), MEM_USE, MEM_USE_ARG_CAP, usize::MAX),
            3 * MEM_USE
        );
    }

    #[test]
    fn loop_combinator_predicate() {
        use super::combinator_shape_parts_with;
        // Off by default preserves existing in-loop exemption.
        assert!(!combinator_shape_parts_with(21, 965, false, true, false));
        assert!(!combinator_shape_parts_with(14, 582, false, true, false));
        // Enabled: catches num-bigint Mul::mul (21/965) and MulAssign (14/582)
        // inside loops, while leaving smaller loop helpers (<12 warm) and
        // sparse compute loops (>=160 ops/call) untouched.
        assert!(combinator_shape_parts_with(21, 965, false, true, true));
        assert!(combinator_shape_parts_with(14, 582, false, true, true));
        assert!(!combinator_shape_parts_with(6, 600, true, true, true));
        assert!(!combinator_shape_parts_with(12, 12 * 200, false, true, true));
    }

    #[test]
    fn single_live_rejects_stale_callers() {
        use super::single_is_live;
        assert!(single_is_live(true, Some(4), false));
        assert!(!single_is_live(true, Some(4), true));
        assert!(!single_is_live(true, Some(2), true));
        assert!(!single_is_live(true, Some(0), true));
        assert!(single_is_live(true, Some(1), true));
        assert!(!single_is_live(false, Some(1), true));
    }

    #[test]
    fn switch_arm_tally_takes_max_per_switch_and_sums_distinct() {
        use super::switch_arm_tally;
        let mut arms = rustc_hash::FxHashMap::default();
        assert_eq!(switch_arm_tally(3, &arms), 3);
        // Three mutually-exclusive arms of switch 0: take max (5), not sum (9).
        arms.insert((0, 0), 2);
        arms.insert((0, 1), 5);
        arms.insert((0, 2), 2);
        assert_eq!(switch_arm_tally(1, &arms), 6);
        // A second distinct switch 1 contributes its own max (4).
        arms.insert((1, 0), 4);
        arms.insert((1, 1), 3);
        assert_eq!(switch_arm_tally(1, &arms), 10);
    }

    #[test]
    fn sticky_comb_shape_survives_nwarm_drop_and_respects_loop() {
        use super::{is_comb_shaped, record_shape_bits, CInfo};
        use crate::state::State;
        use pliron::builtin::ops::ModuleOp;
        use pliron::context::Context;
        use pliron::identifier::Identifier;
        use pliron::op::Op;
        let mut ctx = Context::default();
        let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
        let mut st = State::default();
        let op = m.get_operation();
        // Token::clone before absorbing CowRcStr::clone: nwarm=10, nwarm_ops=290.
        record_shape_bits(&mut st.comb_shape, op, 10, 290, false);
        // After absorbing 11x CowRcStr::clone: nwarm=0, nwarm_ops=950.
        let post = CInfo {
            op,
            eh: false,
            n: 950,
            ncalls: 0,
            nwarm: 0,
            nwarm_ops: 950,
            dvirt: Vec::new(),
            conds: Vec::new(),
            mem: Vec::new(),
            fold: Vec::new(),
            fp: 0,
        };
        // Without stickiness, nwarm=0 blinds combinator_shape_parts.
        assert!(!is_comb_shaped(&st.comb_shape, &post, false, false));
        // With stickiness, non-loop shape stays on while loop exemption
        // (10 < LOOP_COMBINATOR_WARM=12) is preserved.
        assert!(is_comb_shaped(&st.comb_shape, &post, false, true));
        assert!(!is_comb_shaped(&st.comb_shape, &post, true, true));
        // A loop-combinator (num-bigint Mul::mul: nwarm=21, nwarm_ops=965)
        // stays shaped inside loops too when LOOPCOMB is active.
        let m2 = ModuleOp::new(&mut ctx, Identifier::try_from("m2").unwrap());
        let op2 = m2.get_operation();
        if super::loop_comb_on() {
            record_shape_bits(&mut st.comb_shape, op2, 21, 965, false);
            let post2 = CInfo { op: op2, ..post };
            assert!(is_comb_shaped(&st.comb_shape, &post2, true, true));
        }
    }

    #[test]
    fn param_uses_switch_arm_max_with_internal_diamond() {
        use super::param_uses;
        use crate::state::State;
        use pliron::context::Context;
        use pliron::irfmt::parsers::spaced;
        use pliron::linked_list::ContainsLinkedList;
        use pliron::operation::Operation;
        use pliron::parsable::parse_from_str;
        use pliron_llvm::ops::FuncOp;
        // Entry loads discriminant from %p (base = 1), switches across 3 arms:
        //   arm 0 (default): 1 store to %p
        //   arm 1 (case 0): internal if/else diamond storing to %p on each
        //     branch + 1 store after merge (3 stores total, all inside arm 1)
        //   arm 2 (case 1): 1 store to %p
        // Old (sum): base 1 + 1 + 3 + 1 = 6. New (max): base 1 + max(1, 3, 1) = 4.
        let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i32(llvm.ptr (0), builtin.integer i1) variadic = false> [] {
  ^entry(p: llvm.ptr (0), c: builtin.integer i1):
    tag = llvm.load p : builtin.integer i32;
    k1 = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;
    llvm.switch tag, ^arm0() [
      { <0: i32>: ^arm1() },
      { <1: i32>: ^arm2() }
    ]
  ^arm0():
    llvm.store *p <- k1;
    llvm.br ^exit()
  ^arm1():
    llvm.cond_br if c ^arm1_a() else ^arm1_b()
  ^arm1_a():
    llvm.store *p <- k1;
    llvm.br ^arm1_m()
  ^arm1_b():
    llvm.store *p <- k1;
    llvm.br ^arm1_m()
  ^arm1_m():
    llvm.store *p <- k1;
    llvm.br ^exit()
  ^arm2():
    llvm.store *p <- k1;
    llvm.br ^exit()
  ^exit():
    llvm.return k1
  }
}
"#;
        let mut ctx = Context::default();
        let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, src).unwrap();
        let fop = super::blocks(&ctx, m)
            .into_iter()
            .flat_map(|b| b.deref(&ctx).iter(&ctx))
            .find(|&o| Operation::is_op::<FuncOp>(o, &ctx))
            .unwrap();
        let st = State::default();
        let (mem_sum, _) = param_uses(&ctx, &st, fop, false);
        let (mem_max, _) = param_uses(&ctx, &st, fop, true);
        assert_eq!(mem_sum[0], 6);
        assert_eq!(mem_max[0], 4);
    }

    #[test]
    fn trampoline_cap_matches_call_once_and_thin_wrappers() {
        use super::{is_call_once_shim, trampoline_cap};
        let vtable = "_RNSNvYNCINvMs0_NtNtCs2NAkApWBvyP_8lol_html12selectors_vm8compiler9call_once6vtableBh_";
        let once = "_RNvYNCINvMs0_NtNtCs2NAkApWBvyP_8lol_html12selectors_vm8compiler9call_onceBf_";
        let neg = "_RNCINvMs0_NtNtCs2NAkApWBvyP_8lol_html12selectors_vm8compiler12compile_expr";
        assert!(is_call_once_shim(vtable));
        assert!(is_call_once_shim(once));
        assert!(!is_call_once_shim(neg));
        // Large address-taken callee into call_once shim or thin wrapper -> capped.
        assert!(trampoline_cap(vtable, 37, true, 777, 320));
        assert!(trampoline_cap(once, 37, true, 777, 320));
        assert!(trampoline_cap(neg, 3, true, 774, 320));
        // Small callee, non-taken callee, or fat non-shim caller -> untouched.
        assert!(!trampoline_cap(once, 37, true, 3, 320));
        assert!(!trampoline_cap(once, 37, false, 777, 320));
        assert!(!trampoline_cap(neg, 80, true, 774, 320));
    }

    #[test]
    fn callee_info_noscaffold_modes() {
        use super::callee_info;
        use crate::state::{FuncInfo, State};
        use cranelift_module::Linkage;
        use pliron::context::Context;
        use pliron::irfmt::parsers::spaced;
        use pliron::linked_list::ContainsLinkedList;
        use pliron::operation::Operation;
        use pliron::parsable::parse_from_str;
        use pliron_llvm::ops::{CallIntrinsicOp, FuncOp};

        let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
  ^entry(x: builtin.integer i32):
    k1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    p = llvm.alloca [builtin.integer i32 x k1] : llvm.ptr (0);
    ls = llvm.call_intrinsic @"llvm.lifetime.start" (k1, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.store *p <- x;
    llvm.br ^exit()
  ^exit():
    v = llvm.load p : builtin.integer i32;
    le = llvm.call_intrinsic @"llvm.lifetime.end" (k1, p) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.return v
  }
}
"#;
        let mut ctx = Context::default();
        let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, src).unwrap();
        let fop = super::blocks(&ctx, m)
            .into_iter()
            .flat_map(|b| b.deref(&ctx).iter(&ctx))
            .find(|&o| Operation::is_op::<FuncOp>(o, &ctx))
            .unwrap();
        let fty = Operation::get_op::<FuncOp>(fop, &ctx)
            .unwrap()
            .get_type(&ctx);
        let mut st = State::default();
        for b in super::blocks(&ctx, fop) {
            for o in b.deref(&ctx).iter(&ctx) {
                if let Some(ci) = Operation::get_op::<CallIntrinsicOp>(o, &ctx) {
                    let name = ci
                        .get_attr_llvm_intrinsic_name(&ctx)
                        .unwrap()
                        .as_ref()
                        .to_string();
                    st.intrinsics.insert(o, name);
                }
            }
        }
        st.funcs.insert(
            "f".to_string(),
            FuncInfo {
                op: fop,
                ty: fty.into(),
                linkage: Linkage::Local,
                exts: Default::default(),
                no_inline: false,
                always_inline: false,
                inline_hint: false,
                cold: false,
                nounwind: false,
                odr: false,
                sret_ty: None,
                frozen: Vec::new(),
                noalias: Vec::new(),
                nonnull: Vec::new(),
                ret_nonnull: 0,
                nparams: 1,
                tail_cc: false,
                target_features: 0,
            },
        );
        // Ops: k1, alloca, lifetime.start, store, br, load, lifetime.end, return (8 total).
        let c = |mode| {
            let ci = callee_info(&ctx, &st, "f", true, 320, 1, 1, false, mode, false, false, false).unwrap();
            (ci.n, ci.nwarm_ops)
        };
        assert_eq!(c(0), (8, 8));
        assert_eq!(c(1), (4, 4)); // excludes alloca + 2 lifetimes + br
        assert_eq!(c(2), (5, 5)); // excludes alloca + 2 lifetimes
        assert_eq!(c(3), (6, 6)); // excludes 2 lifetimes
        assert_eq!(c(4), (7, 7)); // excludes br
    }

    #[test]
    fn twopass_score_and_threshold_reanchor() {
        // Warm-only call weight drops phantom panic calls without raising limit.
        assert_eq!(super::twopass_score(100, 10, 2, true, 20), 140);
        assert_eq!(super::twopass_score(100, 10, 2, false, 20), 300);
        // Threshold scales proportionally from raw `limit=320` to `twopass_t=160`.
        assert_eq!(super::twopass_threshold(320, 0, 320, 160, false), 160);
        assert_eq!(super::twopass_threshold(960, 0, 320, 160, false), 480);
        // Dropping compensating `save` removes FOLD_USE/MEM_USE before scaling.
        assert_eq!(super::twopass_threshold(520, 200, 320, 160, true), 160);
        assert_eq!(super::twopass_threshold(520, 200, 320, 160, false), 260);
    }

    #[test]
    fn always_tf_inlines_wrapped_simd_leaves_past_cap() {
        use crate::state::{FuncInfo, State, tf};
        use pliron::builtin::op_interfaces::SymbolOpInterface;
        use pliron::context::Context;
        use pliron::irfmt::parsers::spaced;
        use pliron::linked_list::ContainsLinkedList;
        use pliron::operation::Operation;
        use pliron::parsable::parse_from_str;
        use pliron_llvm::ops::{CallOp, FuncOp};

        let make = || {
            let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @leaf: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
  ^entry(x: builtin.integer i32):
    k1 = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;
    y = llvm.add x, k1 <{nsw=false,nuw=false}> : builtin.integer i32;
    llvm.return y
  };
  llvm.func @wrap: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
  ^entry(x: builtin.integer i32):
    a = llvm.call @leaf (x) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    b = llvm.call @leaf (a) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    c = llvm.call @leaf (b) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    llvm.return c
  };
  llvm.func @caller: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
  ^entry(x: builtin.integer i32):
    a = llvm.call @wrap (x) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    b = llvm.call @wrap (a) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    c = llvm.call @wrap (b) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    llvm.return c
  };
  llvm.func @baseline: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
  ^entry(x: builtin.integer i32):
    a = llvm.call @leaf (x) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;
    llvm.return a
  }
}
"#;
            let mut ctx = Context::default();
            let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, src).unwrap();
            let mut st = State::default();
            let mut fops = std::collections::HashMap::new();
            for b in super::blocks(&ctx, m) {
                for o in b.deref(&ctx).iter(&ctx) {
                    if let Some(f) = Operation::get_op::<FuncOp>(o, &ctx) {
                        let name = f.get_symbol_name(&ctx).as_ref().to_string();
                        let ty = f.get_type(&ctx);
                        let (always, hint, ftf) = match name.as_str() {
                            // Real `core::core_arch` shape: `#[inline]` + `#[target_feature]`,
                            // NOT `#[inline(always)]`.
                            "leaf" => (false, true, tf::AVX2),
                            "wrap" => (true, false, 0),
                            "caller" => (false, false, tf::AVX2),
                            "baseline" => (false, false, 0),
                            _ => unreachable!(),
                        };
                        fops.insert(name.clone(), o);
                        st.funcs.insert(
                            name,
                            FuncInfo {
                                op: o,
                                ty: ty.into(),
                                linkage: cranelift_module::Linkage::Local,
                                exts: Default::default(),
                                no_inline: false,
                                always_inline: always,
                                inline_hint: hint,
                                cold: false,
                                nounwind: false,
                                odr: false,
                                sret_ty: None,
                                frozen: Vec::new(),
                                noalias: Vec::new(),
                                nonnull: Vec::new(),
                                ret_nonnull: 0,
                                nparams: 1,
                                tail_cc: false,
                                target_features: ftf,
                            },
                        );
                    }
                }
            }
            for k in st.funcs.keys() {
                st.ident_to_sym.insert(k.clone(), k.clone());
            }
            for &fop in fops.values() {
                for b in super::blocks(&ctx, fop) {
                    for o in b.deref(&ctx).iter(&ctx) {
                        if let Some(c) = Operation::get_op::<CallOp>(o, &ctx) {
                            let cname = c
                                .get_attr_llvm_call_callee(&ctx)
                                .unwrap()
                                .as_ref()
                                .to_string();
                            let fty = st.funcs[&cname].ty.clone();
                            st.calls.insert(
                                o,
                                crate::state::CallInfo {
                                    fn_ty: fty,
                                    exts: Default::default(),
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
                                    callee: Some(cname),
                                    noret: false,
                                },
                            );
                        }
                    }
                }
            }
            (ctx, st, fops)
        };
        let count_calls = |ctx: &Context, fop| {
            super::blocks(ctx, fop)
                .into_iter()
                .flat_map(|b| b.deref(ctx).iter(ctx))
                .filter(|&o| Operation::is_op::<CallOp>(o, ctx))
                .count()
        };
        let run_case = |enabled: bool| {
            let (mut ctx, mut st, fops) = make();
            let mut adj = None;
            super::TEST_ALWAYS_TF.with(|c| c.set(Some(enabled)));
            super::TEST_CALLER_MAX.with(|c| c.set(Some(10)));
            super::run(&mut ctx, &mut st, super::Mode::ALWAYS_ONLY, None, true, None, &mut adj);
            super::TEST_ALWAYS_TF.with(|c| c.set(None));
            super::TEST_CALLER_MAX.with(|c| c.set(None));
            (count_calls(&ctx, fops["caller"]), count_calls(&ctx, fops["baseline"]))
        };
        // With PLIRON_INLINE_ALWAYS_TF=0, caller hits cap=10 and leaves calls behind.
        assert!(run_case(false).0 > 0);
        // With PLIRON_INLINE_ALWAYS_TF=1, all wraps and AVX2 leaves inline into caller,
        // while baseline still refuses to inline the AVX2 leaf (soundness preserved).
        assert_eq!(run_case(true), (0, 1));
    }

    #[test]
    fn twopass_warmleaf_and_zw_warmops_rescue_scaffolded_loop_leaf() {
        use crate::state::{CallInfo, FuncInfo, State};
        use pliron::builtin::op_interfaces::SymbolOpInterface;
        use pliron::context::Context;
        use pliron::irfmt::parsers::spaced;
        use pliron::linked_list::ContainsLinkedList;
        use pliron::operation::Operation;
        use pliron::parsable::parse_from_str;
        use pliron_llvm::ops::{CallOp, FuncOp};

        // Model `FirstPass::pop` / `scan_containers` / `scan_code_fence`:
        // - Helper `@leaf` has 0 warm calls, 12 noreturn cold panic calls
        //   (so `ncalls = 12 > loop_calls`, `nwarm = 0`), ~250 warm ops
        //   plus 140 dead panic-block ops (`ci.n = 390 > limit = 320`,
        //   `ci.nwarm_ops = 250 <= 320`), and clean `lean_cost` ~185
        //   (with alloca/bitcast scaffolding inflated in raw `ci.n`).
        // - Called by 7 callers (1 in a loop `@loop_caller`, 6 non-loop `@c0..@c5`),
        //   so raw fan-in `390 * 7 = 2730 > 320 * 8 = 2560` fails Pass 1 `warm_leaf`,
        //   whereas clean lean fan-in `~185 * 7 = 1295 <= 2560` passes Pass 2
        //   `TWOPASS_WARMLEAF`, and `ci.nwarm_ops <= 320` waives the 12 dead panic
        //   calls under `TWOPASS_ZW_WARMOPS` so `rc ~ 185 <= rt = 510`.
        let mut body = String::new();
        body.push_str("    c0 = llvm.constant <builtin.integer <0: i32>> : builtin.integer i32;\n");
        body.push_str("    c1 = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;\n");
        let mut prev = "x".to_string();
        // ~195 real arithmetic ops (above `twopass_t = 170` without loop bonus,
        // below `rt = 510` with loop bonus, and under `limit = 320` warm ops).
        for i in 0..195 {
            let v = format!("v{i}");
            body.push_str(&format!(
                "    {v} = llvm.add {prev}, c1 <{{nsw=false,nuw=false}}> : builtin.integer i32;\n"
            ));
            prev = v;
        }
        // ~75 zero-cost `alloca` scaffolding ops inflating raw `ci.n`.
        for i in 0..75 {
            body.push_str(&format!(
                "    sc{i} = llvm.alloca [builtin.integer i32 x c1] : llvm.ptr (0);\n"
            ));
        }
        body.push_str(&format!(
            "    cond = llvm.icmp {prev} <EQ> c0 : builtin.integer i32;\n"
        ));
        body.push_str("    llvm.cond_br if cond ^p0() else ^chk1()\n");
        for i in 1..18 {
            body.push_str(&format!("  ^chk{i}():\n"));
            let next = if i == 17 {
                "^ret()".to_string()
            } else {
                format!("^chk{}()", i + 1)
            };
            body.push_str(&format!("    llvm.cond_br if cond ^p{i}() else {next}\n"));
        }
        // 18 reachable noreturn cold panic blocks (~18*6 = 108 dead panic-block ops),
        // pushing raw `ci.n` (~398) past `320` while keeping `ci.nwarm_ops <= 320`
        // and `ci.nwarm = 0`. Without `zw_warmops`, `195 + 18*20 = 555 > 510`.
        for i in 0..18 {
            body.push_str(&format!("  ^p{i}():\n"));
            for j in 0..4 {
                body.push_str(&format!(
                    "    pk{i}_{j} = llvm.constant <builtin.integer <{j}: i32>> : builtin.integer i32;\n"
                ));
            }
            body.push_str(&format!(
                "    _pc{i} = llvm.call @panic () : llvm.func <llvm.void() variadic = false>;\n"
            ));
            body.push_str("    llvm.unreachable\n");
        }
        body.push_str(&format!("  ^ret():\n    llvm.return {prev}\n"));

        let mut extra_callers = String::new();
        for i in 0..6 {
            extra_callers.push_str(&format!(
                "  llvm.func @c{i}: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {{\n\
                 ^entry(x: builtin.integer i32):\n\
                   r = llvm.call @leaf (x) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;\n\
                   llvm.return r\n\
                 }};\n"
            ));
        }

        let src = format!(
            "builtin.module @m {{\n\
             ^block_0_0():\n\
               llvm.func @panic: llvm.func <llvm.void() variadic = false> [];\n\
               llvm.func @leaf: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {{\n\
               ^entry(x: builtin.integer i32):\n\
             {body}\
               }};\n\
             {extra_callers}\
               llvm.func @loop_caller: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {{\n\
               ^entry(n: builtin.integer i32):\n\
                 z = llvm.constant <builtin.integer <0: i32>> : builtin.integer i32;\n\
                 one = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;\n\
                 llvm.br ^hdr(z, z)\n\
               ^hdr(i: builtin.integer i32, acc: builtin.integer i32):\n\
                 r = llvm.call @leaf (acc) : llvm.func <builtin.integer i32(builtin.integer i32) variadic = false>;\n\
                 ni = llvm.add i, one <{{nsw=false,nuw=false}}> : builtin.integer i32;\n\
                 more = llvm.icmp ni <ULT> n : builtin.integer i32;\n\
                 llvm.cond_br if more ^hdr(ni, r) else ^done(r)\n\
               ^done(res: builtin.integer i32):\n\
                 llvm.return res\n\
               }}\n\
             }}\n"
        );

        let run_case = |warmleaf: bool, zw_warmops: bool| -> usize {
            let mut ctx = Context::default();
            let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, &src).unwrap();
            let mut st = State::default();
            let mut fops = std::collections::HashMap::new();
            for b in super::blocks(&ctx, m) {
                for o in b.deref(&ctx).iter(&ctx) {
                    if let Some(f) = Operation::get_op::<FuncOp>(o, &ctx) {
                        let name = f.get_symbol_name(&ctx).as_ref().to_string();
                        let ty = f.get_type(&ctx);
                        fops.insert(name.clone(), o);
                        st.funcs.insert(
                            name.clone(),
                            FuncInfo {
                                op: o,
                                ty: ty.into(),
                                linkage: if name == "panic" {
                                    cranelift_module::Linkage::Import
                                } else {
                                    cranelift_module::Linkage::Local
                                },
                                exts: Default::default(),
                                no_inline: false,
                                always_inline: false,
                                inline_hint: false,
                                cold: name == "panic",
                                nounwind: false,
                                odr: false,
                                sret_ty: None,
                                frozen: Vec::new(),
                                noalias: Vec::new(),
                                nonnull: Vec::new(),
                                ret_nonnull: 0,
                                nparams: usize::from(name != "panic"),
                                tail_cc: false,
                                target_features: 0,
                            },
                        );
                    }
                }
            }
            for k in st.funcs.keys() {
                st.ident_to_sym.insert(k.clone(), k.clone());
            }
            for &fop in fops.values() {
                if !crate::has_body(&ctx, fop) {
                    continue;
                }
                for b in super::blocks(&ctx, fop) {
                    for o in b.deref(&ctx).iter(&ctx) {
                        if let Some(c) = Operation::get_op::<CallOp>(o, &ctx) {
                            let cname = c
                                .get_attr_llvm_call_callee(&ctx)
                                .unwrap()
                                .as_ref()
                                .to_string();
                            let fty = st.funcs[&cname].ty.clone();
                            st.calls.insert(
                                o,
                                CallInfo {
                                    fn_ty: fty,
                                    exts: Default::default(),
                                    foreign: cname == "panic",
                                    cc: None,
                                    tail: false,
                                    nocap: None,
                                    sret_nocap: false,
                                    arg_extent: None,
                                    arg_noalias: None,
                                    arg_byval_ro: None,
                                    arg_ro: None,
                                    bb: false,
                                    callee: Some(cname.clone()),
                                    noret: cname == "panic",
                                },
                            );
                        }
                    }
                }
            }
            let mut adj = None;
            super::TEST_TWOPASS_WARMLEAF.with(|c| c.set(Some(warmleaf)));
            super::TEST_TWOPASS_ZW_WARMOPS.with(|c| c.set(Some(zw_warmops)));
            super::run(
                &mut ctx,
                &mut st,
                super::Mode { small: false, small_limit: 0, hot: 0 },
                None,
                false,
                None,
                &mut adj,
            );
            super::TEST_TWOPASS_WARMLEAF.with(|c| c.set(None));
            super::TEST_TWOPASS_ZW_WARMOPS.with(|c| c.set(None));
            super::blocks(&ctx, fops["loop_caller"])
                .into_iter()
                .flat_map(|b| b.deref(&ctx).iter(&ctx))
                .filter(|&o| {
                    Operation::get_op::<CallOp>(o, &ctx)
                        .and_then(|c| c.get_attr_llvm_call_callee(&ctx))
                        .is_some_and(|s| s.as_ref().to_string() == "leaf")
                })
                .count()
        };
        // Both off: raw fan-in + dead panic-block ops block `@leaf` at the loop site.
        assert_eq!(run_case(false, false), 1);
        // Only warmleaf without zw_warmops: 12 dead panic calls still add +240 (`> rt`).
        assert_eq!(run_case(true, false), 1);
        // Both on: `@leaf` earns the loop bonus on its lean size and waives its 12
        // dead panic calls (`ci.nwarm == 0 && ci.nwarm_ops <= limit`), inlining cleanly.
        assert_eq!(run_case(true, true), 0);
    }
}
