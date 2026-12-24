//! Loop-invariant code motion on CLIF (LLVM LICM). Hoists speculatable
//! instructions and `notrap` loads the loop cannot clobber into the
//! preheader, and sinks stores of an invariant value to an invariant address
//! out to the loop's exit edges. Load/store reasoning reuses `loadfwd`'s
//! root-based locations and `isolated` roots (stack slots, non-escaping
//! `noalias` params); calls other than `nowrite` ones stop sinking. Register
//! promotion (`PromoteMem2Reg` in the loop) promotes a load+stored isolated
//! location to a block-param version threaded through the body: loaded in
//! the preheader, stores rewritten into the version, stored back on exits.
//! `PLIRON_LICM=0` disables it; `PLIRON_LICM_DEBUG` logs moves.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, FuncRef, Function, Inst, InstBuilder, InstructionData,
    MemFlagsData, Opcode, Type, Value, ValueDef, types,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::loadfwd::{self, Loc, Root, in_region};

const MAX_LOOPS: usize = 32;
const MAX_MOVES: usize = 96;

fn def_block(func: &Function, v: Value) -> Option<Block> {
    match func.dfg.resolved_value_def(v) {
        ValueDef::Result(i, _) => func.layout.inst_block(i),
        ValueDef::Param(b, _) => Some(b),
        _ => None,
    }
}

/// `deref`'s `(bytes, writable)` fact for root `v`, plus `v`'s byte offset
/// into the value the fact is keyed by. A scope name with no fact of its
/// own (an inlined callee's `noalias` operand, `&m.hasher` = `m + 16`)
/// peels to the function param it sits at a constant offset into. Only
/// entry-block params: their facts hold for the whole function, while a
/// clone param's `region_frozen` seed holds only inside its region.
fn deref_fact(
    func: &Function,
    ps: &VMap<Value>,
    deref: &FxHashMap<Value, (u64, bool)>,
    v: Value,
) -> Option<(u64, bool, i64)> {
    if let Some(&(bytes, w)) = deref.get(&v) {
        return Some((bytes, w, 0));
    }
    if !peel_on() {
        return None;
    }
    let (Root::V(b), k) = loadfwd::concrete(func, ps, v) else {
        return None;
    };
    let entry = func.layout.entry_block()?;
    if b == v || !matches!(func.dfg.value_def(b), ValueDef::Param(pb, _) if pb == entry) {
        return None;
    }
    deref.get(&b).map(|&(bytes, w)| (bytes, w, k))
}

#[cfg(test)]
thread_local!(static PEEL_TEST: std::cell::Cell<i8> = const { std::cell::Cell::new(0) });

thread_local!(static EXTLOAD_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) });
thread_local!(static EXTCAP_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) });

/// Override `PLIRON_LICM_EXTLOAD` on the current thread for `f` (tests).
pub fn with_extload_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            EXTLOAD_TEST.with(|c| c.set(self.0));
        }
    }
    let prev = EXTLOAD_TEST.with(|c| c.replace(Some(on)));
    let _g = Reset(prev);
    f()
}

/// Override `PLIRON_LICM_EXTCAP` on the current thread for `f` (tests).
pub fn with_extcap_for_test<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            EXTCAP_TEST.with(|c| c.set(self.0));
        }
    }
    let prev = EXTCAP_TEST.with(|c| c.replace(Some(on)));
    let _g = Reset(prev);
    f()
}

fn extload_on() -> bool {
    EXTLOAD_TEST
        .with(|c| c.get())
        .unwrap_or_else(|| pliron_cfg::env_is("PLIRON_LICM_EXTLOAD", "1"))
}

fn extcap_on() -> bool {
    EXTCAP_TEST
        .with(|c| c.get())
        .unwrap_or_else(|| pliron_cfg::env_is("PLIRON_LICM_EXTCAP", "1"))
}

fn peel_on() -> bool {
    #[cfg(test)]
    match PEEL_TEST.with(|c| c.get()) {
        1 => return true,
        2 => return false,
        _ => {}
    }
    // Read once: `deref_fact` asks per (writer, loc) pair, and
    // `pass_enabled` was 3.7% of licm on regex-automata's PikeVM bodies.
    static PEEL: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::pass_enabled("PLIRON_LICM_PEEL"));
    *PEEL
}

/// `[off, off + ty.bytes())` lies inside an object of `bytes` bytes.
fn covers(bytes: u64, off: i64, ty: Type) -> bool {
    off >= 0
        && off
            .checked_add(i64::from(ty.bytes()))
            .is_some_and(|end| end <= bytes as i64)
}

/// Speculatable: executing it unconditionally can't trap, touch memory, or
/// branch. Constants and frame addresses are free everywhere, so hoisting
/// them is pure churn — skipped. Symbol and function addresses are not
/// free (`adrp` + `add`, or a GOT load, on aarch64): they hoist like any
/// other invariant (pulldown-cmark's escape scan rebuilt its table address
/// every byte; `PLIRON_LICM_SYM=0` restores skipping them).
pub(crate) fn speculatable(func: &Function, i: Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    if func.dfg.inst_results(i).is_empty()
        || op.is_terminator()
        || op.can_trap()
        || op.can_load()
        || op.can_store()
        || op.is_call()
        || op.other_side_effects()
    {
        return false;
    }
    if matches!(op, Opcode::FuncAddr | Opcode::SymbolValue) {
        static SYM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        return *SYM.get_or_init(|| crate::pass_enabled("PLIRON_LICM_SYM"));
    }
    !matches!(
        op,
        Opcode::Iconst
            | Opcode::F32const
            | Opcode::F64const
            | Opcode::Vconst
            | Opcode::StackAddr
            | Opcode::GetStackPointer
    )
}

/// Whether address value `x` — a `Root::V` that stopped `concrete`'s
/// peel — can be proven to carry none of the
/// `noalias` entry param `rv`'s provenance, so a store through it
/// cannot touch `*rv` even when `rv` isn't sheltered (it has escapes
/// the loop can observe, so load results can hold planted provenance
/// and params/`select`/`call` results may hold it outright — all
/// conservatively derived). Constants and global/frame bases can't
/// carry `rv` at all; a *different* `noalias` entry param claims a
/// pointee the caller must keep disjoint (`&mut rv.field` alongside
/// `rv` is already UB on entry).
fn not_derived(
    func: &Function,
    x: Value,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    rv: Value,
) -> bool {
    let x = func.dfg.resolve_aliases(x);
    if x != rv && noalias.contains(&x) && !scoped_na.contains(&x) {
        return true;
    }
    let Some(i) = func.dfg.value_def(x).inst() else {
        return false;
    };
    match func.dfg.insts[i].opcode() {
        Opcode::Iconst
        | Opcode::SymbolValue
        | Opcode::FuncAddr
        | Opcode::GetStackPointer
        | Opcode::GetReturnAddress => true,
        _ => false,
    }
}

/// One loop's view of `loadfwd::provescapes`: `live` maps each
/// `noalias` entry param whose provenance has no escape the loop can
/// observe to its `ProvEsc` bit. Under shelter, an in-loop value
/// carries `rv`'s provenance exactly when `taint` says so — loaded
/// pointers can't be `rv`-based because nothing planted `rv` in
/// memory, and derived values are tracked — and a call that takes no
/// `rv`-based operand has no way to write `*rv` at all.
struct Shel<'a> {
    pe: &'a loadfwd::ProvEsc,
    live: FxHashMap<Value, u64>,
}

thread_local! {
    /// `PLIRON_LICM_SLOTPROV=1`: the running function's contained slots
    /// (`slotprov`), set for the span of `run`. The snapshot stays valid
    /// while licm mutates: it moves instructions and adds loads, and
    /// neither makes a new address value.
    static SLOTS: std::cell::RefCell<Option<crate::slotprov::SlotProv>> =
        const { std::cell::RefCell::new(None) };
}

/// Clears `SLOTS` when `run` returns or unwinds.
struct SlotsGuard;

impl Drop for SlotsGuard {
    fn drop(&mut self) {
        SLOTS.with(|s| s.borrow_mut().take());
    }
}

/// `a` and `b` root in different objects by `slotprov`'s account.
fn slots_apart(func: &Function, a: Root, b: Root) -> bool {
    SLOTS.with(|s| s.borrow().as_ref().is_some_and(|sp| sp.apart(func, a, b)))
}

/// `r` points into a contained slot: no call and no access through an
/// address outside the slot's class reaches it.
fn slot_contained(func: &Function, r: Root) -> bool {
    SLOTS.with(|s| s.borrow().as_ref().is_some_and(|sp| sp.slot_of(func, r).is_some()))
}

/// `addr_arms`'s bound provider: `pf`'s param edges plus a lazy `Ranges`
/// — built on the first bound query; many loops never need one.
struct ArmBnd<'a> {
    pf: &'a crate::proots::Facts,
    cfg: &'a ControlFlowGraph,
    dt: &'a DominatorTree,
    rs: std::cell::RefCell<Option<crate::ranges::Ranges>>,
    /// `clobbers_pre`'s `addr_arms` of a store, by (store, resolved
    /// address, block): the hoist scan tests every candidate location
    /// against every writer and recomputed the same arms each time. The
    /// arms read value definitions, `ps`, `pf` and `bound`, whose answers
    /// `Ranges` memoizes per (value, block); moving instructions changes
    /// none of them, so a recomputation would give the same arms. Cleared
    /// when a hoist rewrites an operand (`forget`), and off from store
    /// sinking on (`stop_memo`: sinking removes a store, promote rewrites
    /// uses).
    arms: std::cell::RefCell<FxHashMap<(Inst, Value, Option<Block>), std::rc::Rc<Vec<(Root, i64, i64)>>>>,
    memo: std::cell::Cell<bool>,
}

impl ArmBnd<'_> {
    /// `v`'s unsigned range at block `at`, or `None` when unbounded.
    fn bound(&self, func: &Function, v: Value, at: Option<Block>) -> Option<(u64, u64)> {
        let at = at?;
        let mut rs = self.rs.borrow_mut();
        let r = rs
            .get_or_insert_with(|| crate::ranges::Ranges::new(func, self.cfg))
            .at(func, self.dt, v, at);
        (!r.is_full()).then_some((r.ulo, r.uhi))
    }

    /// The lazy `Ranges` exists. Until then a skipped `clobbers` call could
    /// move its construction past a mutation (a hoist's edge split, a
    /// promotion) and change later bound answers; once built, `clobbers`
    /// has no side effect and a call whose answer cannot matter can be
    /// skipped without changing the output.
    fn settled(&self) -> bool {
        self.rs.borrow().is_some()
    }

    fn forget(&self) {
        self.arms.borrow_mut().clear();
    }

    fn stop_memo(&self) {
        self.memo.set(false);
        self.forget();
    }
}

/// Whether a write-ish instruction `w` can touch `loc`.
#[allow(clippy::too_many_arguments)]
fn clobbers(
    func: &Function,
    ps: &VMap<Value>,
    w: Inst,
    loc: Loc,
    iso: &FxHashSet<Root>,
    shel: Option<&Shel>,
    nw: &FxHashMap<FuncRef, bool>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    ac: &ArmBnd,
) -> bool {
    let pre = clobber_pre(func, ps, loc, deref, scoped_na);
    clobbers_pre(func, ps, w, pre, iso, shel, nw, deref, scoped_na, noalias, ac)
}

/// The writer-independent half of `clobbers` for `loc`: `None` when no
/// writer can touch it, else the concrete loc the writers are tested
/// against. A writer scan computes it once instead of once per writer.
fn clobber_pre(
    func: &Function,
    ps: &VMap<Value>,
    loc: Loc,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
) -> Option<Loc> {
    // A `noalias`+`readonly` (`deref` with `!writable`) pointee is
    // exclusively read through this root for the call's duration —
    // no store or call in the loop may write it (writing through the
    // root is UB; writing through any other pointer violates
    // `noalias`). Nothing can clobber the loc.
    // A peeled fact (`deref_fact`) only covers the param's own bytes. A
    // region-scoped seed (`scoped_na`: an inlined clone's `&T` operand)
    // is read-only only while the clone runs, not across the caller's
    // loop (licm_scoped_na).
    // A fact borrowed from an entry param through the peel is
    // function-wide even when `v` itself is scoped.
    if let Root::V(v) = loc.0
        && deref_fact(func, ps, deref, v).is_some_and(|(bytes, writable, k)| {
            !writable
                && if deref.contains_key(&v) {
                    !scoped_na.contains(&v)
                } else {
                    covers(bytes, k.wrapping_add(loc.1), loc.2)
                }
        })
    {
        return None;
    }
    // A scope name is an alias class, not an object: an operand-frozen
    // `&param.field` and a store through `param` share bytes. Key the
    // disjointness checks on the concrete object so `iso` can't hide the
    // overlap (licm_frozen_region).
    Some(match loc.0 {
        Root::V(v) => {
            let (r, k) = loadfwd::concrete(func, ps, v);
            (r, k.wrapping_add(loc.1), loc.2)
        }
        _ => loc,
    })
}

/// `clobbers` with `clobber_pre`'s answer for the loc.
#[allow(clippy::too_many_arguments)]
fn clobbers_pre(
    func: &Function,
    ps: &VMap<Value>,
    w: Inst,
    pre: Option<Loc>,
    iso: &FxHashSet<Root>,
    shel: Option<&Shel>,
    nw: &FxHashMap<FuncRef, bool>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    ac: &ArmBnd,
) -> bool {
    let Some(cloc) = pre else {
        return false;
    };
    let op = func.dfg.insts[w].opcode();
    if op.is_call() {
        // Sheltered root: the callee can only touch `*rv` through an
        // operand carrying `rv`'s provenance — it can't already hold
        // one, since nothing planted `rv` in memory (LLVM's
        // `noalias` + `captures(none)` → `MemSSA` non-clobber).
        if let Some(s) = shel
            && let Root::V(rv) = cloc.0
            && let Some(&bit) = s.live.get(&rv)
            && func.dfg.inst_args(w).iter().all(|&a| {
                s.pe
                    .taint
                    .get(&func.dfg.resolve_aliases(a))
                    .is_none_or(|&m| m & bit == 0)
            })
        {
            return false;
        }
        return !loadfwd::write_free(func, w, nw, false)
            && !iso.contains(&cloc.0)
            && !slot_contained(func, cloc.0);
    }
    match func.dfg.insts[w] {
        // Every `store`'s address resolves through `root`, flag or not: an
        // untracked store to an isolated root is impossible only because no
        // use of such an address escapes analysis — and this store IS a use.
        InstructionData::Store { args, offset, .. } => {
            let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
            let imm = i64::from(i32::from(offset));
            // Arm decomposition (`loadfwd::addr_arms`): a merged
            // (multi-source param / `select`) store address resolves
            // into its `(root, off-range)` arms — the `SmallVec`
            // spilled/inline union — and every arm must be provably
            // disjoint for the store not to clobber `cloc`. `concrete`
            // alone bails to the whole-address root on the merge, which
            // taints sibling fields against `z.data` stores
            // (blind-sig's montgomery header reloads).
            // Whole-address provenance fast-path: when nothing feeding
            // the store's address carries `rv`'s provenance, arg
            // `noalias` says the store can't touch `*rv` — the per-arm
            // split below only refines where a merged address IS
            // possibly `rv`-based (`taint` propagates through every
            // producer, so one lookup covers all operands).
            let addr_v = func.dfg.resolve_aliases(args[1]);
            let wc = shel.is_some_and(|s| {
                if let Root::V(rv) = cloc.0
                    && noalias.contains(&rv)
                    && !scoped_na.contains(&rv)
                    && let Some(&bit) = s.live.get(&rv)
                {
                    match s.pe.taint.get(&addr_v) {
                        Some(&m) => m & bit == 0,
                        None => func.dfg.value_def(addr_v).inst().is_some(),
                    }
                } else {
                    false
                }
            });
            if wc {
                return false;
            }
            let wb = func.layout.inst_block(w);
            let pf = ac.pf;
            let compute = || loadfwd::addr_arms(func, ps, pf, &mut |f, v| ac.bound(f, v, wb), args[1]);
            let arms = if ac.memo.get() {
                let key = (w, addr_v, wb);
                let hit = ac.arms.borrow().get(&key).cloned();
                match hit {
                    Some(a) => a,
                    None => {
                        let a = std::rc::Rc::new(compute());
                        ac.arms.borrow_mut().insert(key, a.clone());
                        a
                    }
                }
            } else {
                std::rc::Rc::new(compute())
            };
            let l = i128::from(cloc.1);
            let lhi = l + i128::from(cloc.2.bytes());
            let res = arms.iter().any(|&(r2, alo, ahi)| {
                // The arm's store covers bytes `[alo+imm, ahi+imm+ty)`,
                // intersected with the arm root's dereferenceable
                // extent: a store can't write outside its root's object
                // (LLVM's `inbounds`-GEP analog — past `dereferenceable`
                // bytes / the slot's size the write is UB), so `[elo,
                // ehi)` bounds the span and an empty remainder means the
                // arm can't write at all. `V`: `deref_fact`'s `[-k,
                // bytes-k)` relative to the root — `k` keeps interior
                // roots' writes into earlier fields legal; `bytes == 0`
                // is "no extent claim" (a nullable `noalias` param), not
                // a zero-size object. `S`: the slot's declared size.
                // A `!writable` fact still clamps: a store through a
                // `readonly` root is UB outright, so intersecting is the
                // conservative half of that fact.
                let (elo, ehi) = match r2 {
                    Root::V(x) => match deref_fact(func, ps, deref, x) {
                        Some((bytes, _, k)) if bytes > 0 => {
                            (-i128::from(k), i128::from(bytes) - i128::from(k))
                        }
                        _ => (i128::MIN, i128::MAX),
                    },
                    Root::S(ss) => (0, i128::from(func.sized_stack_slots[ss].size)),
                };
                let lo = (i128::from(alo) + i128::from(imm)).max(elo);
                let hi = (i128::from(ahi) + i128::from(imm) + i128::from(ty.bytes())).min(ehi);
                if lo >= hi {
                    false
                } else {
                    // A loc on a rustc-`noalias` entry param can be written
                    // only through addresses derived from that param (LLVM
                    // arg-`noalias`: accessing the pointee through a
                    // non-derived pointer during the call is UB).
                    // `provescapes` tracks that provenance precisely: for a
                    // `live` root — no escape the loop can observe — only a
                    // store through a still-`rv`-based address (`taint`)
                    // can clobber; loaded pointers and unrelated roots
                    // can't be `rv`-based (`&mut self` field loads hoist
                    // past stores through pointers loaded from it,
                    // `compress_inner`). Without shelter a store is still
                    // safe when `not_derived` proves its address `rv`-free.
                    // The entry-param `noalias` set only: a scoped claim
                    // holds inside its clone's region, not function-wide.
                    // Applies per arm: the heap-pointer arm of a merged
                    // address is `rv`-free even when a sibling arm is not.
                    let shel_ans = (|| {
                        let s = shel?;
                        let Root::V(rv) = cloc.0 else { return None };
                        if !noalias.contains(&rv) || scoped_na.contains(&rv) || r2 == cloc.0 {
                            return None;
                        }
                        if let Some(&bit) = s.live.get(&rv) {
                            return Some(match r2 {
                                Root::V(x) => {
                                    let x = func.dfg.resolve_aliases(x);
                                    match s.pe.taint.get(&x) {
                                        Some(&m) => m & bit != 0,
                                        // Untainted inst results are clean:
                                        // in-loop derivation is tracked and under
                                        // shelter no `rv` was planted in memory.
                                        // A param's provenance is caller-chosen —
                                        // it may be `rv`-based (`&mut s.field`
                                        // beside `&mut s`) — so absence from
                                        // `taint` proves nothing.
                                        None => func.dfg.value_def(x).inst().is_none(),
                                    }
                                }
                                _ => false,
                            });
                        }
                        if let Root::V(x) = r2 {
                            return Some(!not_derived(func, x, noalias, scoped_na, rv));
                        }
                        None
                    })();
                    let ans = if let Some(ans) = shel_ans {
                        ans
                    } else {
                        // `overlap_keeps`'s keep-rule with the arm's byte
                        // span in place of the exact offset.
                        !(match (cloc.0, r2) {
                            _ if r2 == cloc.0 => l >= hi || lo >= lhi,
                            (Root::S(_), Root::S(_)) => true,
                            _ => {
                                iso.contains(&cloc.0)
                                    || iso.contains(&r2)
                                    || slots_apart(func, cloc.0, r2)
                            }
                        })
                    };
                    ans
                }
            });
            res
        }
        _ if op.can_store()
            || op.other_side_effects()
            || matches!(op, Opcode::AtomicLoad | Opcode::Fence) =>
        {
            !iso.contains(&cloc.0) && !slot_contained(func, cloc.0)
        }
        _ => false,
    }
}

/// Whether a store of `w = (r2,o2,ty2)` provably leaves `loc` intact; mirrors
/// `loadfwd::kill`'s keep-rule.
fn overlap_keeps(
    func: &Function,
    w: (Root, i64, cranelift_codegen::ir::Type),
    loc: Loc,
    iso: &FxHashSet<Root>,
) -> bool {
    let (r, o, ty) = loc;
    let (r2, o2, ty2) = w;
    match (r, r2) {
        _ if r == r2 => {
            // i128: offsets near i64::MAX (fuzz seed 16980) must not wrap.
            let (o, o2) = (i128::from(o), i128::from(o2));
            o >= o2 + i128::from(ty2.bytes()) || o2 >= o + i128::from(ty.bytes())
        }
        (Root::S(_), Root::S(_)) => true,
        _ => iso.contains(&r) || iso.contains(&r2) || slots_apart(func, r, r2),
    }
}

/// Redirect `pinst`'s `slot`th branch destination (which must go to `dst`)
/// through a fresh block carrying the edge's arguments. Returns `nb`, or
/// `None` when the edge carries `try_call`-only `ret`/`exn` arguments that a
/// plain `jump` cannot take.
pub(crate) fn split_edge(func: &mut Function, pinst: Inst, slot: usize) -> Option<Block> {
    let dst;
    let args: Vec<BlockArg>;
    {
        let bc = func.dfg.insts[pinst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[slot];
        dst = bc.block(&func.dfg.value_lists);
        args = bc.args(&func.dfg.value_lists).collect();
    }
    if args.iter().any(|a| !matches!(a, BlockArg::Value(_))) {
        return None;
    }
    let nb = func.dfg.make_block();
    let pb = func.layout.inst_block(pinst).unwrap();
    func.layout.insert_block_after(nb, pb);
    FuncCursor::new(func).at_bottom(nb).ins().jump(dst, &args);
    let dfg = &mut func.dfg;
    let bc = &mut dfg.insts[pinst]
        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[slot];
    *bc = BlockCall::new(nb, core::iter::empty(), &mut dfg.value_lists);
    Some(nb)
}

/// Insts the loop may move out: speculatable or a `notrap` load no in-loop
/// write can clobber.
type Region = pliron::context::Ptr<pliron::basic_block::BasicBlock>;

/// `hoists_inner` plus a `PLIRON_OPT_BISECT` unit per accepted load
/// hoist (`licm-load`): one licm run moves many loads, and a bad one
/// needs to be told apart from the rest.
#[allow(clippy::too_many_arguments)]
// r[impl clif.bisect]
fn hoists(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    inv: &dyn Fn(&Function, Value) -> bool,
    writers: &[Inst],
    iso: &FxHashSet<Root>,
    shel: Option<&Shel>,
    nw: &FxHashMap<FuncRef, bool>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    scoped: &FxHashMap<Inst, Region>,
    breg: &FxHashMap<Block, Region>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    ofz: &FxHashMap<Value, Vec<(u64, Region)>>,
    gte: &FxHashSet<Inst>,
    ac: &ArmBnd,
    pb: Block,
    ext_on: bool,
    loop_regs: Option<&[Region]>,
    i: Inst,
) -> bool {
    hoists_inner(func, ps, na, noalias, inv, writers, iso, shel, nw, deref, scoped_na, scoped, breg, rpar, ofz, gte, ac, pb, ext_on, loop_regs, i)
        && (!func.dfg.insts[i].opcode().can_load() || pliron_cfg::bisect("licm-load"))
}

#[allow(clippy::too_many_arguments)]
fn hoists_inner(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    inv: &dyn Fn(&Function, Value) -> bool,
    writers: &[Inst],
    iso: &FxHashSet<Root>,
    shel: Option<&Shel>,
    nw: &FxHashMap<FuncRef, bool>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    scoped: &FxHashMap<Inst, Region>,
    breg: &FxHashMap<Block, Region>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    ofz: &FxHashMap<Value, Vec<(u64, Region)>>,
    gte: &FxHashSet<Inst>,
    ac: &ArmBnd,
    pb: Block,
    ext_on: bool,
    loop_regs: Option<&[Region]>,
    i: Inst,
) -> bool {
    let dbg = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::licm", tracing::Level::DEBUG)
        && (matches!(func.dfg.insts[i], InstructionData::Load { .. })
            || pliron_cfg::env_is("PLIRON_LICM_DBG", "1"));
    if dbg && let Some(&reg) = scoped.get(&i) {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::licm", "licm? {}: scoped region {reg:?} breg={:?}",
                func.dfg.display_inst(i),
                breg.get(&pb)
            )
        };
    }
    if !func.dfg.inst_args(i).iter().all(|&a| inv(func, a)) {
        if dbg {
            if pliron_cfg::tracing_on() {
                for &a in func.dfg.inst_args(i) {
                    if !inv(func, a) {
                        let r = loadfwd::psrc(ps, na, func, a);
                        tracing::debug!(target: "pliron::licm", "licm? {}: arg {a} (resolves {r}) not invariant def={:?} pb={pb:?}",
                            func.dfg.display_inst(i),
                            func.dfg.value_def(r))
                    }
                }
            };
        }
        return false;
    }
    if speculatable(func, i) {
        return true;
    }
    let InstructionData::Load {
        opcode,
        arg,
        offset,
        ..
    } = func.dfg.insts[i]
    else {
        return false;
    };
    // The load's accessed memory width, not its (possibly extended) result
    // type: egraph folds `uextend.i32(load.i8 notrap [env+k])` into
    // `uload8.i32 notrap [env+k]` before LICM runs (e.g. `winnow::token::take_till1`'s
    // six `RangeInclusive<u8>` bounds in a 12-byte closure env, where `+11` is
    // 1 byte wide and fits `[0, 12)` only at `I8` width).
    let ty = match opcode {
        Opcode::Load => func.dfg.value_type(func.dfg.first_result(i)),
        Opcode::Uload8 | Opcode::Sload8 if ext_on => types::I8,
        Opcode::Uload16 | Opcode::Sload16 if ext_on => types::I16,
        Opcode::Uload32 | Opcode::Sload32 if ext_on => types::I32,
        _ => return false,
    };
    if !loadfwd::notrap(func, i) {
        if dbg {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::licm", "licm? {}: trapping", func.dfg.display_inst(i))
            };
        }
        return false;
    }
    let (r, o) = loadfwd::root(func, ps, na, arg);
    if dbg {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::licm", "licm? {} {}: root {:?} off {o} iso={} deref={:?}",
                func.name,
                func.dfg.display_inst(i),
                r,
                iso.contains(&r),
                match r {
                    Root::V(v) => deref.get(&v).copied(),
                    _ => None,
                }
            )
        };
    }
    // The clobber scan and the `safe` check below want the concrete object
    // (`norm_root` peels a scope name to its stack slot), while `r` stays
    // the scope name — the `ofz` region check needs it.
    let (nr, no) = loadfwd::norm_root(func, ps, na, arg);
    let loc: Loc = (nr, no.wrapping_add(i64::from(i32::from(offset))), ty);
    // `notrap` only asserts the load can't trap where it sits — invalid
    // addresses are UB, so removal/reorder is fine — but hoisting speculates
    // it onto paths where the address may be garbage (a pointer loaded from
    // an enum payload is only valid on that variant's arm). Require the
    // root dereferenceable unconditionally: a stack slot, a symbol or stack
    // base, or a param rustc marked `dereferenceable` covering the access.
    // `PLIRON_LICM_GTE=1`: or the load runs on every entry to the loop
    // anyway (`guaranteed_loads`), so executing it once on the entry edge
    // adds no access the program would not make.
    let safe = gte.contains(&i)
        || match loc.0 {
        // `ss` is unconditionally dereferenceable only within its own
        // bounds — `ss + wild_offset` (a `notrap` load sits on a path
        // that never runs, so its address arithmetic can point outside
        // the frame entirely) is a speculative fault, not a stack
        // access. Seed 41: `load.i128` at `ss84 + 0x2518_0084_2820_8000`.
        Root::S(ss) => {
            loc.1 >= 0
                && loc
                    .1
                    .checked_add(i64::from(ty.bytes()))
                    .is_some_and(|end| end <= i64::from(func.sized_stack_slots[ss].size))
        }
        Root::V(v) => {
            // `loc.1`, not `o` — the peel offset alone ignores the
            // inst's `offset` imm, so `load p+K` would check `[0,
            // bytes)` while reading `[K, K+bytes)`: a `notrap` load on
            // a never-taken path can sit past the `dereferenceable`
            // bound and hoisting it speculates that read (same hazard
            // as the `Root::S` wild offset).
            let proven = deref_fact(func, ps, deref, v)
                .is_some_and(|(bytes, _, k)| covers(bytes, k.wrapping_add(loc.1), ty));
            proven
                || func.dfg.value_def(v).inst().is_some_and(|d| {
                    matches!(
                        func.dfg.insts[d].opcode(),
                        Opcode::SymbolValue | Opcode::FuncAddr | Opcode::GetStackPointer
                    )
                })
        }
    };
    // A load tagged region-frozen (`inline::frozen_args`) reads a `noalias
    // readonly` pointee for its inlined clone's duration — no writer inside
    // the region can clobber it, so the clobber scan is unnecessary when the
    // hoist stays in-region: the preheader is `pb`, or a fresh block split
    // on the `pb`→`h` edge (dominated by `pb`, hence in `pb`'s region).
    // Regions nest — `pb` may sit in a deeper clone than the tagged region;
    // walk `region_parent` to check containment.
    // The frozen immunities below cover stores through *other* pointers;
    // a loop store through the loc's own root that overlaps it is a real
    // write (stale region tag after CFG merging) or UB — never hoist past
    // it (loadfwd_frozen_same_root_store).
    // Every `true` below needs `nw_w == 0` and one of `safe`, a scoped tag
    // or an operand-frozen root: without those the scan's answer is unused.
    let scan_matters = safe
        || scoped.contains_key(&i)
        || matches!(r, Root::V(rv) if ofz.contains_key(&rv));
    if !scan_matters && !dbg && ac.settled() {
        return false;
    }
    // Pure, and read only on the two in-region paths: computed on demand
    // (a per-writer `norm_root` for every candidate load otherwise).
    let own_write_c = std::cell::OnceCell::new();
    let own_write = || *own_write_c.get_or_init(|| writers.iter().any(|&w| match func.dfg.insts[w] {
        InstructionData::Store { args, offset, .. } => {
            let ty2 = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
            let (r2, o2) = loadfwd::norm_root(func, ps, na, args[1]);
            let o2 = o2.wrapping_add(i64::from(i32::from(offset)));
            // i128: offsets near i64::MAX (fuzz seed 16980) must not wrap.
            let (l, o) = (i128::from(loc.1), i128::from(o2));
            r2 == loc.0 && !(l >= o + i128::from(ty2.bytes()) || o >= l + i128::from(ty.bytes()))
        }
        _ => false,
    }));
    // `own_write`'s exact same-root test is necessary but not
    // sufficient: a writer whose root resolves through a `select`,
    // alias, or call escapes it while still clobbering the loc
    // (blind-sig `div_rem`: the SmallVec `len` store's address is a
    // `select` over `ss61+40`-ish arms). The region-frozen tag only
    // covers the clone's own accesses — the full `clobbers` scan must
    // come back clean before an in-region hoist can skip it.
    // Only `nw_w == 0` decides; the count is for the debug line. Stop at
    // the first clobbering writer once `ac` is settled.
    let pre = clobber_pre(func, ps, loc, deref, scoped_na);
    let nw_w = if dbg || !ac.settled() {
        writers
            .iter()
            .filter(|&&w| clobbers_pre(func, ps, w, pre, iso, shel, nw, deref, scoped_na, noalias, ac))
            .count()
    } else {
        usize::from(
            writers
                .iter()
                .any(|&w| clobbers_pre(func, ps, w, pre, iso, shel, nw, deref, scoped_na, noalias, ac)),
        )
    };
    // `PLIRON_LICM_FROZEN_LOOP=1`: a frozen claim also skips the writers
    // the scan flags when the whole loop runs inside the claim's region
    // (every loop block carries a region label nested in it, and the
    // loop writes only through plain stores: `loop_regs`). Each of those
    // stores then runs while the callee's `&T` freeze holds, so none can
    // write the frozen bytes; a store through the loc's own root still
    // refuses (`own_write`). Partition's pivot key: lomuto's pivot is
    // `&v[0]`, the element swaps go through pointers into the same slice
    // (`v + 16 + 16k`), which the scan cannot tell apart from `v + 8`.
    // div_rem's tag (2026-11-06) had a loop with unlabelled blocks.
    let loop_frozen = |reg: Region| {
        loop_regs.is_some_and(|rs| rs.iter().all(|&r| loadfwd::in_region(r, reg, rpar)))
    };
    if (nw_w == 0 || scoped.get(&i).is_some_and(|&t| loop_frozen(t)))
        && let Some(&target) = scoped.get(&i)
        && !own_write()
    {
        let mut r = breg.get(&pb).copied();
        let mut chain = Vec::new();
        while let Some(x) = r {
            chain.push(x);
            if x == target {
                if dbg {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::licm", "licm?   scoped frozen, in-region hoist")
                    };
                }
                // The tag is the dereferenceability proof: `frozen_args`
                // only tags accesses bounded by the param's
                // `dereferenceable` bytes, and a `&T` pointee is live for
                // the whole clone — the hoist stays inside it.
                return true;
            }
            r = rpar.get(x).copied().filter(|&n| n != x);
        }
        if dbg {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::licm", "licm?   scoped miss chain={chain:?} target={target:?}")
            };
        }
    }
    // `region_frozen_op` records (operand-frozen roots) carry the same
    // guarantee as a scoped tag: `*root` is unwritten for the record
    // region's whole span. They reach where `frozen_loads` can't — the
    // tag is bound to the clone that scanned the load, but sibling clones
    // bind the same operand (partition's two `lt` calls), and CFG merging
    // can land the load in a block whose region is the sibling's. As long
    // as the load's block and the hoist target both sit inside the
    // record's region, the hoist can't observe a write.
    if let Root::V(rv) = r
        && let Some(rs) = ofz.get(&rv)
        && (nw_w == 0 || rs.iter().any(|&(_, reg)| loop_frozen(reg)))
        && let (Some(&pbreg), Some(&breg_)) = (
            breg.get(&pb),
            func.layout.inst_block(i).and_then(|b| breg.get(&b)),
        )
        && !own_write()
    {
        let off = o.wrapping_add(i64::from(i32::from(offset)));
        for &(bytes, reg) in rs {
            if (nw_w == 0 || loop_frozen(reg))
                && off >= 0
                && i128::from(off) + i128::from(ty.bytes()) <= i128::from(bytes)
                && in_region(pbreg, reg, rpar)
                && in_region(breg_, reg, rpar)
            {
                if dbg {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::licm", "licm?   operand-frozen, in-region hoist")
                    };
                }
                return true;
            }
        }
    }
    if dbg {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::licm", "licm?   safe={safe} writers_clobbering={nw_w}")
        };
        for &w in writers {
            if !clobbers(func, ps, w, loc, iso, shel, nw, deref, scoped_na, noalias, ac) {
                continue;
            }
            if let InstructionData::Store { args, offset, .. } = func.dfg.insts[w] {
                let (r2, o2) = loadfwd::root(func, ps, na, args[1]);
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::licm", "licm?     clob {} root {r2:?} off {}",
                        func.dfg.display_inst(w),
                        o2.wrapping_add(i64::from(i32::from(offset)))
                    )
                };
            } else if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::licm", "licm?     clob {} (non-store)",
                    func.dfg.display_inst(w)
                )
            };
        }
    }
    safe && nw_w == 0
}

fn may_exit_or_trap(func: &Function, i: Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    op.is_call()
        || op.is_return()
        || op.is_terminator()
        || op.other_side_effects()
        || (op.can_trap() && !loadfwd::notrap(func, i))
}

/// True if nothing in `b` strictly before `target` can unwind, exit, trap, or
/// observe side effects that prevent `target` from executing whenever `b` is
/// entered.
fn safe_at_block_head(func: &Function, b: Block, target: Inst) -> bool {
    for j in func.layout.block_insts(b) {
        if j == target {
            return true;
        }
        if may_exit_or_trap(func, j) {
            return false;
        }
    }
    false
}

/// Non-terminator instructions that execute every time the loop is entered,
/// before anything else can happen. Starting at the header, follow the
/// straight line of blocks a plain `jump` leads to inside the loop (never back
/// to the header) and collect instructions until the first instruction that can
/// keep the rest from running: a call (it may not return, or unwind), a return,
/// a trapping instruction other than a `notrap` memory access, an instruction
/// with other side effects, or a conditional terminator.
///
/// Hoisting such an instruction to the loop's entry edge is not speculation:
/// the entry edge runs only when the header runs next, so the instruction would
/// have executed on the first iteration before anything could stop it or call
/// out. Any instruction outside this set is speculatively hoisted when moved to
/// the preheader, so site-scoped facts (`!nonnull`, `inbounds` `derived`,
/// `vfacts` load ranges / `nuw` / `nsw`) must be demoted/dropped on it.
fn guaranteed_insts(func: &Function, h: Block, body: &FxHashSet<Block>) -> FxHashSet<Inst> {
    const MAX_CHAIN: usize = 64;
    let mut out = FxHashSet::default();
    let mut cur = h;
    for _ in 0..MAX_CHAIN {
        for i in func.layout.block_insts(cur) {
            let op = func.dfg.insts[i].opcode();
            if op.is_terminator() {
                break;
            }
            if may_exit_or_trap(func, i) {
                return out;
            }
            out.insert(i);
        }
        let Some(t) = func.layout.last_inst(cur) else {
            return out;
        };
        let InstructionData::Jump { destination, .. } = func.dfg.insts[t] else {
            return out;
        };
        let next = destination.block(&func.dfg.value_lists);
        if next == h || !body.contains(&next) {
            return out;
        }
        cur = next;
    }
    out
}

fn run_loop(
    func: &mut Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    iso: &FxHashSet<Root>,
    escapes: &FxHashMap<Root, Vec<Block>>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    nw: &FxHashMap<FuncRef, bool>,
    nounwind: &FxHashSet<FuncRef>,
    debug: bool,
    scoped: &FxHashMap<Inst, Region>,
    breg: &FxHashMap<Block, Region>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    ofz: &FxHashMap<Value, Vec<(u64, Region)>>,
    pe: Option<&loadfwd::ProvEsc>,
    gte_on: bool,
    press_off: bool,
    int_regs: Option<u32>,
    mut speculated: Option<&mut FxHashMap<Inst, (Block, bool)>>,
) -> usize {
    let h = la.loop_header(lp);
    // `shel`: the `noalias` entry params whose provenance can't escape
    // anywhere the loop observes — `provescapes`' escape blocks
    // intersected with the header's `reachers` (`promote`'s rule: an
    // escape that can't reach `h` only runs after a loop exit, so
    // nothing it stores can show up in an in-loop load). `None` without
    // `nashel`: the whole arm is off.
    let shel = pe.map(|pe| {
        let mut seen: u64 = 0;
        if !pe.esc.is_empty() {
            let mut reachers: FxHashSet<Block> = FxHashSet::default();
            let mut stack = vec![h];
            while let Some(b) = stack.pop() {
                for p in cfg.pred_iter(b) {
                    if reachers.insert(p.block) {
                        stack.push(p.block);
                    }
                }
            }
            reachers.insert(h);
            for (&b, &m) in &pe.esc {
                if reachers.contains(&b) {
                    seen |= m;
                }
            }
        }
        Shel {
            pe,
            live: pe
                .bit
                .iter()
                .filter(|&(_, &b)| b & seen == 0)
                .map(|(&v, &b)| (v, b))
                .collect(),
        }
    });
    let shel = shel.as_ref();
    if let Some(s) = shel {
        tracing::debug!(target: "pliron::licm", "licm shel {}: {h} live={:?}", func.name, s.live);
    }
    // `pf` powers `addr_arms`' per-source decomposition of merged
    // store addresses (`clobbers`). Computed on this iteration's fresh
    // `func`/`cfg`: edge splits made earlier this `run_loop` only add
    // params — a stale `detail` entry's arg still names the value
    // flowing in (the split block just forwards it), so keeping the
    // snapshot conservative is enough.
    let pf = crate::proots::facts_cfg(func, cfg);
    let ac = ArmBnd {
        pf: &pf,
        cfg,
        dt,
        rs: std::cell::RefCell::new(None),
        arms: std::cell::RefCell::new(FxHashMap::default()),
        memo: std::cell::Cell::new(true),
    };
    // Exactly one branch destination in from outside.
    let mut entry: Option<(Inst, usize)> = None;
    for p in cfg.pred_iter(h) {
        if la.is_in_loop(p.block, lp) {
            continue;
        }
        for (slot, bc) in func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            if bc.block(&func.dfg.value_lists) != h {
                continue;
            }
            if entry.is_some() {
                if debug {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::licm", "licm: skip {h:?} of {}: multi-entry", func.name)
                    };
                }
                return 0;
            }
            entry = Some((p.inst, slot));
        }
    }
    let Some((pinst, slot)) = entry else {
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::licm", "licm: skip {h:?} of {}: no entry", func.name)
            };
        }
        return 0;
    };
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    // Moving an inst to just before `pinst` is sound iff every operand
    // dominates `pinst` and `pinst`'s block dominates every loop block (so
    // hoisted results still dominate their uses). `pinst`'s block must
    // dominate the header (it does when the single edge found above is the
    // only external entry — but cfg is stale across loops after edge splits,
    // so check rather than assume) and the header must dominate the whole
    // body — not a given: LoopAnalysis admits irreducible bodies with
    // external entries bypassing it.
    let pb = func.layout.inst_block(pinst).unwrap();
    if !dt.try_dominates(pb, h, &func.layout) || !body.iter().all(|&b| dt.try_dominates(h, b, &func.layout))
    {
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::licm", "licm: skip {h:?} of {}: dom", func.name)
            };
        }
        return 0;
    }
    // When the entry edge's pred ends in a non-`jump` terminator, hoists
    // land in a fresh split-edge block before `ph_inst` instead of before
    // `pinst`. Values already moved there dominate the insertion point but
    // not `pinst`, so `inv` must accept them or dependent hoists (an iadd
    // whose const left, then the load using it) can never follow.
    let phb: std::cell::Cell<Option<Block>> = std::cell::Cell::new(None);
    // `PLIRON_LICM_PHB=1`: accept defs already hoisted into the split-edge
    // preheader `phb` this run — without it `inv` tests only against
    // `pinst`, which a value placed after it cannot dominate, so dependent
    // hoists (remat'd `iadd` → its `load` use) stall in the loop.
    let phb_on = pliron_cfg::env_is("PLIRON_LICM_PHB", "1");
    let inv = |func: &Function, v: Value| {
        // A loop-carried param that merely forwards a preheader value is
        // that value (`param_src`) — `partition`'s pivot is the case that
        // matters: the pointer is constant even though the SSA name isn't.
        let v = loadfwd::psrc(ps, na, func, v);
        let db = def_block(func, v);
        if body.contains(&db.unwrap_or(h)) {
            return false;
        }
        if phb_on
            && let Some(pb) = phb.get()
            && db == Some(pb)
        {
            return true;
        }
        match func.dfg.value_def(v) {
            ValueDef::Result(i, _) => dt.try_dominates(i, pinst, &func.layout),
            ValueDef::Param(b, _) => dt.try_dominates(b, pinst, &func.layout),
            _ => false,
        }
    };
    let gte_all = guaranteed_insts(func, h, &body);
    let empty_gte = FxHashSet::default();
    let gte = if gte_on { &gte_all } else { &empty_gte };
    if debug && !gte.is_empty() {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::licm", "licm gte {h:?} of {}: {} insts", func.name, gte.len())
        };
    }
    // The loop's memory-writing instructions, for load-hoist checks.
    let writers: Vec<Inst> = body
        .iter()
        .flat_map(|&b| func.layout.block_insts(b))
        .filter(|&i| {
            let op = func.dfg.insts[i].opcode();
            op.is_call()
                || op.can_store()
                || op.other_side_effects()
                || matches!(op, Opcode::AtomicLoad | Opcode::Fence)
        })
        .collect();

    // `PLIRON_LICM_FROZEN_LOOP=1`: the region of every loop block, when all
    // are labelled and the loop writes only through plain stores
    // (`hoists_inner`'s `loop_frozen`).
    let loop_regs: Option<Vec<Region>> = (pliron_cfg::env_is("PLIRON_LICM_FROZEN_LOOP", "1")
        && writers.iter().all(|&w| matches!(func.dfg.insts[w], InstructionData::Store { .. })))
    .then(|| body.iter().map(|b| breg.get(b).copied()).collect::<Option<Vec<_>>>())
    .flatten();
    if debug && pliron_cfg::env_is("PLIRON_LICM_FROZEN_LOOP", "1") {
        tracing::debug!(target: "pliron::licm", "licm frozen-loop {h}: regs={:?} unlabelled={:?} nonstore={}",
            loop_regs.as_ref().map(|r| r.iter().copied().collect::<FxHashSet<_>>()),
            body.iter().filter(|b| !breg.contains_key(b)).collect::<Vec<_>>(),
            writers.iter().filter(|&&w| !matches!(func.dfg.insts[w], InstructionData::Store { .. })).count());
    }
    // Insertion point: in `pblock` before its terminator when it ends in a
    // plain `jump h`; otherwise a fresh preheader block on the entry edge.
    let mut n = 0;
    let mut anchor: Option<Inst> = None; // insert before this inst
    if let InstructionData::Jump { .. } = func.dfg.insts[pinst] {
        anchor = Some(pinst);
    }
    let mut ph_inst: Option<Inst> = None; // nb's jump terminator

    // Constants are pure and rematerializable; leaving one in the body pins
    // its dependents there via the `inv` operand check below. They hoist
    // unconditionally (no `MAX_MOVES` share): an order-dependent cap left a
    // loop's real constants (e.g. SipHash's four magics) unhoisted behind
    // 96 junk iconsts.
    let consts: Vec<Inst> = body
        .iter()
        .flat_map(|&b| func.layout.block_insts(b))
        .filter(|&i| {
            matches!(
                func.dfg.insts[i].opcode(),
                Opcode::Iconst | Opcode::F32const | Opcode::F64const | Opcode::Vconst
            )
        })
        .collect();
    let mut cn = 0;
    for i in consts {
        if anchor.is_none() && ph_inst.is_none() {
            // No plain-jump entry edge to hoist to; `try_call`
            // edges can't take a normal trampoline.
            let Some(nb) = split_edge(func, pinst, slot) else {
                break;
            };
            ph_inst = func.layout.last_inst(nb);
            phb.set(Some(nb));
        }
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::licm", "licm: hoist {} in {:?} of {}",
                    func.dfg.display_inst(i),
                    h,
                    func.name
                )
            };
        }
        func.layout.remove_inst(i);
        func.layout.insert_inst(i, anchor.or(ph_inst).unwrap());
        cn += 1;
    }

    // Two rounds: results of moved instructions are themselves outside the
    // loop, so a second scan exposes dependents (e.g. `a+b` after `a`).
    //
    // `PLIRON_LICM_INNERPRESS=1`: in a loop with inner loops, a load used
    // only outside them stays put. Hoisted, it lives across the inner
    // loops for nothing: num-bigint-dig's `montgomery` hoisted six
    // SmallVec field selects out of its outer loop, and one of its two
    // inner multiply-accumulate loops then spilled its source pointer
    // every iteration.
    //
    // `=2` (the default): a `notrap` load hoists even live-across —
    // regalloc2 cannot rematerialize a load, so the worst case under
    // pressure is a reload per use, the same per-iteration cost the
    // unhoisted load pays today (montgomery's `m` fields: blind-sig
    // montgomery went from +336k to −64k instructions vs LLVM), and a
    // held register saves it outright. `=2` therefore keeps no gate at
    // all; the analysis below exists for `=1` alone.
    let ip_mode = if press_off { "0" } else { pliron_cfg::env_get("PLIRON_LICM_INNERPRESS").unwrap_or("0") };
    let inner_uses: Option<FxHashSet<Value>> = (ip_mode == "1")
        .then(|| {
            let lvl = la.loop_level(h).level();
            let mut used = FxHashSet::default();
            for &b in &body {
                if la.loop_level(b).level() > lvl {
                    for i in func.layout.block_insts(b) {
                        used.extend(func.dfg.inst_values(i).map(|v| func.dfg.resolve_aliases(v)));
                    }
                }
            }
            used
        })
        .filter(|u| !u.is_empty());
    // A result is live across an inner loop only when some use sits
    // inside one (`u`, already free) or in a block an inner loop can
    // reach without re-crossing `h` — the use forces liveness through
    // it. `inner_down` is that reachable set plus `h` (a use at the
    // header or as a backedge arg is live across the whole loop);
    // `used_down` is every value used there — inst operands, and edge
    // args flowing in, which are live on the incoming edge.
    // r[impl clif.licm.innerpress]
    let inner_down: Option<FxHashSet<Block>> = inner_uses.as_ref().map(|_| {
        let lvl = la.loop_level(h).level();
        let mut down = FxHashSet::default();
        let mut stack: Vec<Block> = body
            .iter()
            .copied()
            .filter(|&b| la.loop_level(b).level() > lvl)
            .collect();
        while let Some(b) = stack.pop() {
            if b == h || !body.contains(&b) || !down.insert(b) {
                continue;
            }
            for s in cfg.succ_iter(b) {
                stack.push(s);
            }
        }
        down
    });
    let used_down: Option<FxHashSet<Value>> = inner_down.as_ref().map(|down| {
        let mut ud: FxHashSet<Value> = FxHashSet::default();
        for &b in down.iter().chain(std::iter::once(&h)) {
            for i in func.layout.block_insts(b) {
                ud.extend(func.dfg.inst_values(i).map(|v| func.dfg.resolve_aliases(v)));
            }
            for p in cfg.pred_iter(b) {
                if !body.contains(&p.block) {
                    continue;
                }
                for bc in func.dfg.insts[p.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != b {
                        continue;
                    }
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            ud.insert(func.dfg.resolve_aliases(v));
                        }
                    }
                }
            }
        }
        ud
    });
    // Extending loads (`uload8`/`sload8` etc.) fold into x64 memory operands
    // (`cmp reg, [mem]`) when left in place, so hoisting them across calls or
    // inner loops (`flate2_deflate`, `hashbrown`) spills a loop pointer; restrict
    // native extending-load hoists to compact, call-free leaf scan loops.
    let ext_leaf = extload_on()
        && (press_off
            || (body
                .iter()
                .all(|&b| la.loop_level(b).level() == la.loop_level(h).level())
                && !writers.iter().any(|&w| func.dfg.insts[w].opcode().is_call())
                && body
                    .iter()
                    .map(|&b| func.layout.block_insts(b).count())
                    .sum::<usize>()
                    <= 64));
    let ext_cap: usize = if !press_off
        && extcap_on()
        && let Some(ir) = int_regs
    {
        ((ir as usize + 1) / 3).max(1)
    } else {
        usize::MAX
    };
    let mut ext_hoisted = 0usize;
    for _ in 0..2 {
        let mut moved = 0;
        for &b in &body {
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for i in insts {
                if n >= MAX_MOVES {
                    break;
                }
                if let Some(u) = &inner_uses
                    && func.dfg.insts[i].opcode().can_load()
                    && la.loop_level(b).level() == la.loop_level(h).level()
                    && func.dfg.inst_results(i).iter().all(|r| !u.contains(r))
                    // ...and only costs a register when a result would
                    // live across an inner loop: dead inside all of
                    // them (every use upstream), the hoist is free —
                    // montgomery's x/y `SmallVec` fields feed selects
                    // and bounds that all sit before the first inner
                    // multiply loop.
                    && func.dfg.inst_results(i).iter().any(|&r| {
                        used_down
                            .as_ref()
                            .is_some_and(|ud| ud.contains(&func.dfg.resolve_aliases(r)))
                    })
                {
                    continue;
                }
                if hoists(
                    func,
                    ps,
                    na,
                    noalias,
                    &inv,
                    &writers,
                    iso,
                    shel,
                    nw,
                    deref,
                    scoped_na,
                    scoped,
                    breg,
                    rpar,
                    ofz,
                    &gte,
                    &ac,
                    pb,
                    ext_leaf && ext_hoisted < ext_cap,
                    loop_regs.as_deref(),
                    i,
                ) {
                    if debug {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::licm", "licm: hoist {} in {:?} of {}",
                                func.dfg.display_inst(i),
                                h,
                                func.name
                            )
                        };
                    }
                    if anchor.is_none() && ph_inst.is_none() {
                        // No plain-jump entry edge to hoist to; `try_call`
                        // edges can't take a normal trampoline.
                        let Some(nb) = split_edge(func, pinst, slot) else {
                            continue;
                        };
                        ph_inst = func.layout.last_inst(nb);
                        phb.set(Some(nb));
                    }
                    // `inv` judged operands by their `psrc` resolution: a
                    // loop param every edge fills with the same preheader
                    // value counts as that value — but the param itself
                    // does not dominate `pinst`. Move with the resolved
                    // operand, which `inv` proved does.
                    let args: Vec<Value> = func
                        .dfg
                        .inst_args(i)
                        .iter()
                        .map(|&a| loadfwd::psrc(ps, na, func, a))
                        .collect();
                    for (a, r) in func.dfg.inst_args_mut(i).iter_mut().zip(args) {
                        if *a != r {
                            ac.forget();
                        }
                        *a = r;
                    }
                    if !gte_all.contains(&i)
                        && let Some(spec) = speculated.as_deref_mut()
                    {
                        let at_head = safe_at_block_head(func, b, i);
                        // Keep the earliest original block if nested loops
                        // hoist `i` more than once in the same pass.
                        spec.entry(i).or_insert((b, at_head));
                    }
                    func.layout.remove_inst(i);
                    func.layout.insert_inst(i, anchor.or(ph_inst).unwrap());
                    if matches!(
                        func.dfg.insts[i].opcode(),
                        Opcode::Uload8
                            | Opcode::Sload8
                            | Opcode::Uload16
                            | Opcode::Sload16
                            | Opcode::Uload32
                            | Opcode::Sload32
                    ) {
                        ext_hoisted += 1;
                    }
                    n += 1;
                    moved += 1;
                }
            }
        }
        if moved == 0 {
            break;
        }
    }

    ac.stop_memo();
    // Store sinking: exactly one store, invariant address and value, no calls,
    // all loads provably disjoint, and the store dominates every exit edge.
    let stores: Vec<Inst> = body
        .iter()
        .flat_map(|&b| func.layout.block_insts(b))
        .filter(|&i| func.dfg.insts[i].opcode().can_store())
        .collect();
    if stores.len() == 1 {
        let s = stores[0];
        let InstructionData::Store { args, offset, .. } = func.dfg.insts[s] else {
            return n + cn;
        };
        let (val, addr) = (func.dfg.resolve_aliases(args[0]), args[1]);
        let store_ty = func.dfg.value_type(val);
        let (sr, so) = loadfwd::norm_root(func, ps, na, addr);
        let sloc: Loc = (sr, so.wrapping_add(i64::from(i32::from(offset))), store_ty);
        let mut ok = loadfwd::notrap(func, s) && inv(func, val) && inv(func, addr);
        if ok {
            for &b in &body {
                for i in func.layout.block_insts(b) {
                    if i == s {
                        continue;
                    }
                    let op = func.dfg.insts[i].opcode();
                    if op.is_call() || op.other_side_effects() {
                        ok = false;
                        break;
                    }
                    if op.is_terminator()
                        && func.dfg.insts[i]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                            .is_empty()
                        && !matches!(op, Opcode::Trap)
                    {
                        // A `return`/`resume` exits the function without
                        // producing a branch exit edge — sinking would
                        // drop the write on that path.
                        ok = false;
                        break;
                    }
                    if let InstructionData::Load {
                        opcode,
                        arg,
                        offset,
                        ..
                    } = func.dfg.insts[i]
                    {
                        // The load's byte extent, not its (possibly
                        // extended) result type.
                        let ty = match opcode {
                            Opcode::Load => func.dfg.value_type(func.dfg.first_result(i)),
                            Opcode::Uload8 | Opcode::Sload8 => types::I8,
                            Opcode::Uload16 | Opcode::Sload16 => types::I16,
                            Opcode::Uload32 | Opcode::Sload32 => types::I32,
                            _ => {
                                ok = false;
                                break;
                            }
                        };
                        if !loadfwd::notrap(func, i) {
                            ok = false;
                            break;
                        }
                        let (r, o) = loadfwd::norm_root(func, ps, na, arg);
                        let lloc = (r, o.wrapping_add(i64::from(i32::from(offset))), ty);
                        if !overlap_keeps(func, sloc, lloc, iso) {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    break;
                }
            }
        }
        if ok {
            // Exit edges out of the loop; the store must dominate each.
            let mut exits: Vec<(Inst, usize)> = Vec::new();
            for &b in &body {
                let Some(t) = func.layout.last_inst(b) else {
                    ok = false;
                    break;
                };
                for (slot, bc) in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .enumerate()
                {
                    if !body.contains(&bc.block(&func.dfg.value_lists)) {
                        exits.push((t, slot));
                    }
                }
            }
            if exits.is_empty()
                || !exits.iter().all(|&(t, _)| dt.try_dominates(s, t, &func.layout))
                || !exits.iter().all(|&(t, slot)| {
                    func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[slot]
                        .args(&func.dfg.value_lists)
                        .all(|a| matches!(a, BlockArg::Value(_)))
                })
            {
                ok = false;
            }
            if ok {
                for (t, slot) in exits {
                    // Every exit was checked splittable; a silent skip here
                    // would sink on only some exits and lose the write.
                    let nb = split_edge(func, t, slot).expect("exit checked splittable");
                    let ni = func.dfg.clone_inst(s);
                    // `-g`: the copy is the same source operation.
                    func.set_srcloc(ni, func.srcloc(s));
                    // The cloned store's address/value are the invariant
                    // values already computed outside the loop.
                    let j = func.layout.last_inst(nb).unwrap();
                    func.layout.insert_inst(ni, j);
                    if debug {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::licm", "licm: sink {} past {:?} of {}",
                                func.dfg.display_inst(s),
                                h,
                                func.name
                            )
                        };
                    }
                    n += 1;
                }
                func.layout.remove_inst(s);
            }
        }
    }
    if crate::env_get("PLIRON_LICM_PROMOTE") == Some("0") {
        return n + cn;
    }
    cn + n
        + promote(
            func, ps, na, noalias, cfg, dt, la, lp, iso, shel, escapes, deref, scoped_na, nw, nounwind, ofz, &ac, debug,
        )
}

/// `PromoteMem2Reg` for one loop: a loop-invariant isolated location the
/// loop stores to (and maybe loads) becomes a register. Candidates are
/// `(root, offset)` groups on isolated roots; every overlapping access must
/// be a plain `load`/`store` of one type at one offset.
fn promote(
    func: &mut Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    iso: &FxHashSet<Root>,
    shel: Option<&Shel>,
    escapes: &FxHashMap<Root, Vec<Block>>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    nw: &FxHashMap<FuncRef, bool>,
    nounwind: &FxHashSet<FuncRef>,
    ofz: &FxHashMap<Value, Vec<(u64, Region)>>,
    ac: &ArmBnd,
    debug: bool,
) -> usize {
    let h = la.loop_header(lp);
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    let mut n = 0;
    // A root rejected function-wide stays promotable here when every escape
    // is strictly post-loop: an escape block that can't reach the header
    // only runs after a loop exit, and `promote_loc` flushes the register
    // back on every exit edge before that. `reachers` is the set of blocks
    // that can reach `h` — the body plus every ancestor (including an
    // enclosing loop's other blocks, which correctly stay disqualifying).
    let mut iso_l = iso.clone();
    if !escapes.is_empty() {
        let mut reachers: FxHashSet<Block> = FxHashSet::default();
        let mut stack = vec![h];
        while let Some(b) = stack.pop() {
            for p in cfg.pred_iter(b) {
                if reachers.insert(p.block) {
                    stack.push(p.block);
                }
            }
        }
        reachers.insert(h);
        for (r, bs) in escapes {
            if bs.iter().all(|b| !reachers.contains(b)) {
                iso_l.insert(*r);
            }
        }
    }
    let iso_l = &iso_l;
    // Candidacy adds `shel`'s live `noalias` roots: their locs promote
    // like an isolated root's. The `iso` handed to `promote_loc` stays
    // `iso_l` — a `taint`ed derived root (`v1+i`) must not inherit
    // `V(m)`'s immunities through `overlap_keeps` — and an access
    // through a derived address poisons every candidate it may be
    // based on, since it can read or write the pointee anywhere.
    let mut cand = iso_l.clone();
    if let Some(s) = shel {
        for &m in s.live.keys() {
            cand.insert(Root::V(m));
        }
    }
    let mut tainted: u64 = 0;

    // Group in-loop accesses by (root, offset) -> (ty, saw_store, uniform,
    // byte extent). The extent is the widest access seen: a group mixing an
    // i8 store and an i64 load overlaps every byte the load covers, so its
    // neighbors must all be poisoned even though the group itself is
    // non-uniform and unpromotable.
    let mut groups: FxHashMap<(Root, i64), (Type, bool, bool, i64)> = FxHashMap::default();
    // Set when the loop contains an operand-frozen access that can't be
    // normalized to a concrete slot: `Root::V` groups could overlap it,
    // `Root::S` groups can't (see the `ofz` note in the scan below).
    let mut ofz_access = false;
    // The loop holds a plain call that may unwind (see the candidate loop).
    let mut unwind_call = false;
    for &b in &body {
        for i in func.layout.block_insts(b) {
            // `(is_store, ty, width, addr)`: extending loads (`uload8` etc.)
            // and narrowing stores (`istore8` etc.) touch the same bytes but
            // can't be rewritten to version reads/writes, so they record a
            // non-`INVALID`-equatable ty that makes their group non-uniform
            // and unpromotable while still byte-poisoning neighbors.
            let (is_st, ty, w, addr) = match func.dfg.insts[i] {
                InstructionData::Load {
                    opcode,
                    arg,
                    offset,
                    ..
                } => {
                    let (ty, w) = match opcode {
                        Opcode::Load => {
                            let ty = func.dfg.value_type(func.dfg.first_result(i));
                            (ty, i64::from(ty.bytes()))
                        }
                        Opcode::Uload8 | Opcode::Sload8 => (types::INVALID, 1),
                        Opcode::Uload16 | Opcode::Sload16 => (types::INVALID, 2),
                        Opcode::Uload32 | Opcode::Sload32 => (types::INVALID, 4),
                        _ => return 0,
                    };
                    (false, ty, w, (arg, i32::from(offset)))
                }
                InstructionData::Store {
                    opcode,
                    args,
                    offset,
                    ..
                } => {
                    let (ty, w) = match opcode {
                        Opcode::Store => {
                            let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
                            (ty, i64::from(ty.bytes()))
                        }
                        Opcode::Istore8 => (types::INVALID, 1),
                        Opcode::Istore16 => (types::INVALID, 2),
                        Opcode::Istore32 => (types::INVALID, 4),
                        _ => return 0,
                    };
                    (true, ty, w, (args[1], i32::from(offset)))
                }
                InstructionData::Call { func_ref, .. } => {
                    unwind_call |= !nounwind.contains(&func_ref);
                    if let Some(s) = shel {
                        for &a in func.dfg.inst_args(i) {
                            if let Some(&m) = s.pe.taint.get(&func.dfg.resolve_aliases(a)) {
                                tainted |= m;
                            }
                        }
                    }
                    continue;
                }
                InstructionData::CallIndirect { .. } => {
                    unwind_call = true;
                    if let Some(s) = shel {
                        for &a in func.dfg.inst_args(i) {
                            if let Some(&m) = s.pe.taint.get(&func.dfg.resolve_aliases(a)) {
                                tainted |= m;
                            }
                        }
                    }
                    continue;
                }
                InstructionData::TryCall { .. } | InstructionData::TryCallIndirect { .. } => {
                    if let Some(s) = shel {
                        for &a in func.dfg.inst_args(i) {
                            if let Some(&m) = s.pe.taint.get(&func.dfg.resolve_aliases(a)) {
                                tainted |= m;
                            }
                        }
                    }
                    continue;
                }
                _ => {
                    let op = func.dfg.insts[i].opcode();
                    if op.can_load() || op.can_store() {
                        return 0;
                    }
                    continue;
                }
            };
            // `norm_root` unifies a scope-named pointer into a slot with
            // the slot's own accesses; a scope that doesn't resolve stays
            // `V` — may-alias as far as the group scan is concerned.
            let (r, o) = loadfwd::norm_root(func, ps, na, addr.0);
            let o = o.wrapping_add(i64::from(addr.1));
            // An access through a `live` candidate's derived address
            // (`v1+i` — `s.head[h]` in `compress_inner`, or a `scoped_na`
            // derived from `v1`) reaches its pointee at another offset or
            // root: no loc on `v1` may promote.
            if let Some(s) = shel
                && let Root::V(x) = r
                && let Some(&m) = s.pe.taint.get(&x)
            {
                let own = s.pe.bit.get(&x).copied().unwrap_or(0);
                tainted |= m & !own;
            }
            if !cand.contains(&r) {
                // An operand-frozen access is never a candidate: the scope
                // is re-entered each iteration, so its reads must see the
                // previous iteration's stores, which promotion would hold
                // back in a register until the exit (aho-corasick's
                // `ByteClassElements::next` re-read a stale cursor and
                // looped forever). `noalias` also makes the pointee
                // exclusive during the region, so it cannot alias a
                // `Root::S` group — but it may shadow an opaque `V` loc, so
                // this loop promotes only S-keyed groups once one appears.
                if let Root::V(v) = r
                    && ofz.contains_key(&v)
                {
                    if debug {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::licm", "licm: operand-frozen access {} in {h} — V-keyed promotion off",
                                func.dfg.display_inst(i)
                            )
                        };
                    }
                    ofz_access = true;
                }
                continue;
            }
            let g = groups.entry((r, o)).or_insert((ty, false, true, 0));
            g.2 &= g.0 == ty;
            g.1 |= is_st;
            g.3 = g.3.max(w);
        }
    }
    // An access that byte-overlaps a candidate at a different offset poisons
    // the whole root (partial writes would corrupt the register version).
    let ks: Vec<((Root, i64), (Type, bool, bool, i64))> =
        groups.iter().map(|(&k, &v)| (k, v)).collect();
    let mut bad: FxHashSet<Root> = FxHashSet::default();
    for i in 0..ks.len() {
        for j in 0..ks.len() {
            let ((r, o), (.., e)) = ks[i];
            let ((r2, o2), (.., e2)) = ks[j];
            if r == r2 && o != o2 && o < o2 + e2 && o2 < o + e {
                bad.insert(r);
            }
        }
    }
    if let Some(s) = shel {
        for (&v, &b) in &s.pe.bit {
            if tainted & b != 0 {
                bad.insert(Root::V(v));
            }
        }
    }
    for ((r, o), (ty, has_store, uniform, _)) in ks {
        if !uniform || !has_store || bad.contains(&r) || n >= MAX_MOVES {
            continue;
        }
        // A plain call that may unwind leaves the loop without passing an
        // exit edge's flush, and the caller (one that catches the panic)
        // reads caller memory: a `V` root must stay in memory. Stack slots
        // die with the frame; `try_call` unwind edges are exit edges and
        // get the flush.
        if unwind_call && matches!(r, Root::V(_)) {
            continue;
        }
        // An unresolved operand-frozen access may shadow a `V` loc;
        // stack slots are provably disjoint from the scope's pointee.
        if ofz_access && matches!(r, Root::V(_)) {
            continue;
        }
        if !ty.is_int() && !ty.is_float() {
            continue;
        }
        // Invariant address: the V root must be defined outside the loop.
        if let Root::V(v) = r
            && def_block(func, v).is_none_or(|b| body.contains(&b))
        {
            continue;
        }
        let Ok(off) = i32::try_from(o) else { continue };
        // Dereferenceable at entry: a stack slot only within its own
        // bounds (same wild-offset hazard as `hoists`); a `noalias`
        // root needs rustc's `dereferenceable`+writable info covering the
        // loc, or a `notrap` store to it in the header proving the write.
        if let Root::S(ss) = r
            && !(o >= 0
                && o.checked_add(i64::from(ty.bytes()))
                    .is_some_and(|end| end <= i64::from(func.sized_stack_slots[ss].size)))
        {
            continue;
        }
        if let Root::V(v) = r {
            let proven = deref.get(&v).is_some_and(|&(bytes, writable)| {
                writable
                    && o >= 0
                    && o.checked_add(i64::from(ty.bytes()))
                        .is_some_and(|end| end <= bytes as i64)
            });
            let ok = proven
                || func.layout.block_insts(h).any(|i| {
                    matches!(
                        func.dfg.insts[i],
                        InstructionData::Store { opcode: Opcode::Store, args, offset, .. }
                            if loadfwd::notrap(func, i)
                                && {
                                    let (r2, o2) =
                                        loadfwd::norm_root(func, ps, na, args[1]);
                                    (r2, o2.wrapping_add(i64::from(i32::from(offset)))) == (r, o)
                                }
                                && func.dfg.value_type(func.dfg.resolve_aliases(args[0])) == ty
                    )
                });
            if !ok {
                continue;
            }
        }
        n += promote_loc(
            func,
            ps,
            na,
            noalias,
            cfg,
            dt,
            la,
            lp,
            &body,
            h,
            (r, o, ty),
            off,
            iso_l,
            shel,
            nw,
            deref,
            scoped_na,
            &ac,
            debug,
        );
    }
    n
}

/// Thread a `ty` version through `body` as loop SSA for `loc`: a new param
/// on the header and every merge point, a preheader load `v0`, loads
/// aliased to the current version, stores updating it, and a `store` of the
/// out-version on every exit edge (and before each in-loop `return`).
fn promote_loc(
    func: &mut Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    noalias: &FxHashSet<Value>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    body: &FxHashSet<Block>,
    h: Block,
    loc: Loc,
    off: i32,
    iso: &FxHashSet<Root>,
    shel: Option<&Shel>,
    nw: &FxHashMap<FuncRef, bool>,
    deref: &FxHashMap<Value, (u64, bool)>,
    scoped_na: &FxHashSet<Value>,
    ac: &ArmBnd,
    debug: bool,
) -> usize {
    let ty = loc.2;
    let _ = (cfg, la, lp);
    // `PLIRON_LICM_PROMOTE_MAXEXITS` (`=0` off): decline promoting a location
    // when the loop has more than this many exit/return store-backs. Giant
    // state-machine loops (e.g. `PikeVM::search_imp`, 37 exits) otherwise
    // blow register pressure and flush every promoted slot onto cold exits.
    let max_exits: usize = crate::env_get("PLIRON_LICM_PROMOTE_MAXEXITS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // Scan every edge touching `body` first: per-dest incoming list and
    // exit edges, plus `return`-like terminators needing a store-back.
    let mut in_edges: FxHashMap<Block, Vec<(Block, Inst, usize)>> = FxHashMap::default();
    let mut out_edges: Vec<(Inst, usize)> = Vec::new();
    let mut rets: Vec<Inst> = Vec::new();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let dests =
            func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        if body.contains(&b) && dests.is_empty() {
            match func.dfg.insts[t].opcode() {
                Opcode::Return | Opcode::ReturnCall | Opcode::ReturnCallIndirect => rets.push(t),
                // `trap` never observes memory afterwards.
                Opcode::Trap => {}
                _ => return 0,
            }
            continue;
        }
        for (slot, bc) in dests.iter().enumerate() {
            let d = bc.block(&func.dfg.value_lists);
            if (body.contains(&d) || body.contains(&b))
                && bc
                    .args(&func.dfg.value_lists)
                    .any(|a| !matches!(a, BlockArg::Value(_)))
            {
                // A `try_call` edge we would have to split or extend; its
                // `ret`/`exn` args are only legal on `try_call` itself.
                return 0;
            }
            if body.contains(&d) {
                in_edges.entry(d).or_default().push((b, t, slot));
            } else if body.contains(&b) {
                out_edges.push((t, slot));
            }
        }
    }
    if max_exits != 0 && out_edges.len() + rets.len() > max_exits {
        return 0;
    }

    // Unique outside entry edge into the header.
    let mut entry: Option<(Block, Inst, usize)> = None;
    for &(pb, pi, s) in in_edges.get(&h).map_or(&[][..], Vec::as_slice) {
        if !body.contains(&pb) {
            if entry.is_some() {
                return 0;
            }
            entry = Some((pb, pi, s));
        }
    }
    let Some((pb, pinst, pslot)) = entry else {
        return 0;
    };

    // A `Root::V` address is used by the synthesized entry load and by the
    // store-back on every exit/return edge. "Defined outside the loop"
    // doesn't suffice: on irreducible CFGs the def may not dominate the
    // entry edge (same trap as hoisting). Everything the new accesses touch
    // is dominated by `pinst`, so requiring the def to dominate `pinst`
    // covers all of them.
    if let Root::V(v) = loc.0 {
        let ok = match func.dfg.resolved_value_def(v) {
            ValueDef::Result(i, _) => dt.try_dominates(i, pinst, &func.layout),
            ValueDef::Param(b, _) => dt.try_dominates(b, pb, &func.layout),
            _ => false,
        };
        if !ok {
            return 0;
        }
    }

    // The address reused for synthesized accesses: the invariant root
    // itself for V roots; a fresh `stack_addr` for slots (its type is taken
    // from an existing access's address).
    let addr_ty = (|| {
        for &b in body {
            for i in func.layout.block_insts(b) {
                if let InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    ..
                }
                | InstructionData::Store {
                    opcode: Opcode::Store,
                    args: [_, arg],
                    ..
                } = func.dfg.insts[i]
                {
                    return func.dfg.value_type(func.dfg.resolve_aliases(arg));
                }
            }
        }
        types::I64
    })();
    // Merge points needing a version param: the header plus blocks with
    // >=2 distinct version sources (in-loop preds and any outside edge).
    // Any other block must have exactly one in-loop pred and no outside
    // edges — an outside edge into a non-header body block would need a
    // version arg with no param slot to land in.
    let mut unique: FxHashMap<Block, Block> = FxHashMap::default();
    let mut merge: FxHashSet<Block> = FxHashSet::default();
    for &b in body {
        let es = in_edges.get(&b).map_or(&[][..], Vec::as_slice);
        let ins: FxHashSet<Block> = es
            .iter()
            .filter(|(p, ..)| body.contains(p))
            .map(|(p, ..)| *p)
            .collect();
        let outside = es.iter().any(|(p, ..)| !body.contains(p));
        if outside && b != h {
            // An outside edge into a non-header block means `loc`'s version
            // there isn't `v0` — bail rather than risk a stale write.
            return 0;
        }
        if b == h || ins.len() >= 2 {
            merge.insert(b);
        } else if ins.len() == 1 {
            unique.insert(b, ins.into_iter().next().unwrap());
        } else {
            return 0;
        }
    }

    // Single-pred blocks take their pred's out-version; resolve the chains
    // in dependency order and bail (before mutating) if any never resolve.
    let mut resolved: FxHashSet<Block> = merge.clone();
    let mut order: Vec<Block> = merge.iter().copied().collect();
    loop {
        let mut progress = false;
        unique.retain(|&b, &mut p| {
            if resolved.contains(&p) {
                resolved.insert(b);
                order.push(b);
                progress = true;
                false
            } else {
                true
            }
        });
        if unique.is_empty() {
            break;
        }
        if !progress {
            return 0;
        }
    }

    // Load results of `loc` must not leave `body`: they will alias in-body
    // version values.
    let mut lres: FxHashSet<Value> = FxHashSet::default();
    for &b in body {
        for i in func.layout.block_insts(b) {
            if let InstructionData::Load {
                opcode: Opcode::Load,
                arg,
                offset,
                ..
            } = func.dfg.insts[i]
                && func.dfg.value_type(func.dfg.first_result(i)) == ty
                && {
                    let (r, o) = loadfwd::norm_root(func, ps, na, arg);
                    (r, o.wrapping_add(i64::from(i32::from(offset)))) == (loc.0, loc.1)
                }
            {
                lres.insert(func.dfg.first_result(i));
            }
        }
    }
    if !lres.is_empty() {
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                let inb = body.contains(&b);
                for &a in func.dfg.inst_args(i) {
                    if !inb && lres.contains(&func.dfg.resolve_aliases(a)) {
                        return 0;
                    }
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if body.contains(&bc.block(&func.dfg.value_lists)) {
                        continue;
                    }
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a
                            && lres.contains(&func.dfg.resolve_aliases(v))
                        {
                            return 0;
                        }
                    }
                }
            }
        }
    }

    // A store of `loc` that still reaches the entry edge supplies the
    // seed directly: `v0 = load loc` would just read it back. Forwarding
    // keeps the version param congruent with an existing param carrying
    // the same local — an `iconst` init and the reload are equal at
    // runtime but not `phi_cong`, so without this `phimerge` leaves two
    // copies and regalloc pays a per-iteration spill on one.
    let mut seed: Option<Value> = None;
    let seed_pre = clobber_pre(func, ps, loc, deref, scoped_na);
    for i in func.layout.block_insts(pb) {
        if i == pinst {
            break;
        }
        match func.dfg.insts[i] {
            InstructionData::Store {
                opcode: Opcode::Store,
                args,
                offset,
                ..
            } if func.dfg.value_type(func.dfg.resolve_aliases(args[0])) == ty && {
                let (r, o) = loadfwd::norm_root(func, ps, na, args[1]);
                (r, o.wrapping_add(i64::from(i32::from(offset)))) == (loc.0, loc.1)
            } =>
            {
                seed = Some(func.dfg.resolve_aliases(args[0]));
            }
            // With no seed a clobber changes nothing (once `ac` is settled).
            _ if (seed.is_some() || !ac.settled())
                && clobbers_pre(func, ps, i, seed_pre, iso, shel, nw, deref, scoped_na, noalias, ac) =>
            {
                seed = None
            }
            _ => {}
        }
    }

    // `v0` = preheader value of `loc`, on the entry edge: the forwarded
    // store's value, else a load before `pinst` when it is a plain jump,
    // else on a fresh edge block whose jump is patched into `h`'s
    // in-edges.
    let v0: Value = if let Some(v) = seed {
        v
    } else if matches!(func.dfg.insts[pinst], InstructionData::Jump { .. }) {
        let a = match loc.0 {
            Root::V(v) => v,
            Root::S(ss) => FuncCursor::new(func)
                .at_inst(pinst)
                .ins()
                .stack_addr(addr_ty, ss, 0),
        };
        FuncCursor::new(func).at_inst(pinst).ins().load(
            ty,
            MemFlagsData::new().with_notrap(),
            a,
            off,
        )
    } else {
        let Some(nb) = split_edge(func, pinst, pslot) else {
            return 0;
        };
        let j = func.layout.last_inst(nb).unwrap();
        let a = match loc.0 {
            Root::V(v) => v,
            Root::S(ss) => FuncCursor::new(func)
                .at_inst(j)
                .ins()
                .stack_addr(addr_ty, ss, 0),
        };
        let v = FuncCursor::new(func).at_inst(j).ins().load(
            ty,
            MemFlagsData::new().with_notrap(),
            a,
            off,
        );
        let es = in_edges.get_mut(&h).unwrap();
        let k = es
            .iter()
            .position(|&(_, pi, s)| pi == pinst && s == pslot)
            .unwrap();
        es[k] = (nb, j, 0);
        v
    };

    // Mutate from here. Version params on merge blocks.
    let mut vin: FxHashMap<Block, Value> = FxHashMap::default();
    for &b in &merge {
        vin.insert(b, func.dfg.append_block_param(b, ty));
    }

    // Walk `body` in dependency order threading the version through loads
    // (aliased to `cur`) and stores (`cur` becomes the stored value).
    let mut vout: FxHashMap<Block, Value> = FxHashMap::default();
    for &b in &order {
        let mut cur = match vin.get(&b) {
            Some(&p) => p,
            None => in_edges[&b]
                .iter()
                .find(|(pb, ..)| body.contains(pb))
                .map(|(pb, ..)| vout[pb])
                .unwrap(),
        };
        for i in func.layout.block_insts(b).collect::<Vec<_>>() {
            match func.dfg.insts[i] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    offset,
                    ..
                } if func.dfg.value_type(func.dfg.first_result(i)) == ty && {
                    let (r, o) = loadfwd::norm_root(func, ps, na, arg);
                    (r, o.wrapping_add(i64::from(i32::from(offset)))) == (loc.0, loc.1)
                } =>
                {
                    let r = func.dfg.first_result(i);
                    func.layout.remove_inst(i);
                    func.dfg.clear_results(i);
                    func.dfg.change_to_alias(r, cur);
                }
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    offset,
                    ..
                } if func.dfg.value_type(func.dfg.resolve_aliases(args[0])) == ty && {
                    let (r, o) = loadfwd::norm_root(func, ps, na, args[1]);
                    (r, o.wrapping_add(i64::from(i32::from(offset)))) == (loc.0, loc.1)
                } =>
                {
                    cur = func.dfg.resolve_aliases(args[0]);
                    func.layout.remove_inst(i);
                }
                _ => {}
            }
        }
        vout.insert(b, cur);
    }

    // Edges into merge blocks carry the source's out-version (or `v0` on
    // the entry edge); exit edges split and store it back; an in-body
    // `return` stores its block's version just before it.
    for (d, es) in &in_edges {
        if !vin.contains_key(d) {
            continue;
        }
        for &(pb, pi, slot) in es {
            let v = if body.contains(&pb) { vout[&pb] } else { v0 };
            let dfg = &mut func.dfg;
            let bcs = dfg.insts[pi]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
            let bc = bcs[slot];
            let mut args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
            args.push(BlockArg::Value(v));
            let dest = bc.block(&dfg.value_lists);
            bcs[slot] = BlockCall::new(dest, args, &mut dfg.value_lists);
        }
    }
    let store_back = |func: &mut Function, at: Inst, v: Value| {
        let a = match loc.0 {
            Root::V(v) => v,
            Root::S(ss) => FuncCursor::new(func)
                .at_inst(at)
                .ins()
                .stack_addr(addr_ty, ss, 0),
        };
        FuncCursor::new(func)
            .at_inst(at)
            .ins()
            .store(MemFlagsData::new().with_notrap(), v, a, off);
    };
    for (t, slot) in out_edges {
        let sb = func.layout.inst_block(t).unwrap();
        let v = vout[&sb];
        // Scanned all-Value above; skipping a store-back would lose a write.
        let nb = split_edge(func, t, slot).expect("out-edge checked splittable");
        let j = func.layout.last_inst(nb).unwrap();
        store_back(func, j, v);
    }
    for t in rets {
        let sb = func.layout.inst_block(t).unwrap();
        let v = vout[&sb];
        store_back(func, t, v);
    }
    if debug {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::licm", "licm: promote {:?} in {:?} of {}", loc, h, func.name)
        };
    }
    1
}

/// Rules of `run` the caller turns on for its target. The general knobs
/// (`PLIRON_LICM_GTE=1`, `PLIRON_LICM_SLOTPROV=1`) turn a rule on
/// everywhere and `=0` turns it off everywhere; these flags turn it on
/// where the caller measured it (the `_WASM` knobs, wasm32 only).
#[derive(Clone, Copy, Default, Debug)]
pub struct LicmOpts {
    /// Skip `PLIRON_LICM_INNERPRESS`'s register-pressure cap
    /// (`PLIRON_LICM_NOPRESS_WASM=1`: TurboFan allocates registers on
    /// wasm, the native estimate does not apply).
    pub press_off: bool,
    /// Guaranteed-to-execute load hoisting (`PLIRON_LICM_GTE_WASM`).
    pub gte: bool,
    /// Variable-indexed slots stay objects of their own
    /// (`PLIRON_LICM_SLOTPROV_WASM`).
    pub slotprov: bool,
    /// Allocatable integer registers on the target (`Target::int_regs_alloc`),
    /// used by `PLIRON_LICM_EXTCAP` to cap extending-load hoists per loop.
    pub int_regs: Option<u32>,
}

impl From<bool> for LicmOpts {
    fn from(press_off: bool) -> Self {
        LicmOpts { press_off, ..Default::default() }
    }
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    deref: &FxHashMap<Value, (u64, bool)>,
    nw: &FxHashMap<FuncRef, bool>,
    cfrozen: &FxHashMap<FuncRef, u64>,
    nounwind: &FxHashSet<FuncRef>,
    scoped: &FxHashMap<Inst, pliron::context::Ptr<pliron::basic_block::BasicBlock>>,
    breg: &FxHashMap<Block, pliron::context::Ptr<pliron::basic_block::BasicBlock>>,
    rpar: &pliron::cols::ColMap<pliron::context::Ptr<pliron::basic_block::BasicBlock>, pliron::context::Ptr<pliron::basic_block::BasicBlock>>,
    ofz: &FxHashMap<Value, Vec<(u64, pliron::context::Ptr<pliron::basic_block::BasicBlock>)>>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    nashel: bool,
    // Target-dependent rules the caller decides (see `LicmOpts`); a plain
    // `bool` is `press_off` alone, which is what the tests pass.
    opts: impl Into<LicmOpts>,
) -> usize {
    run_spec(
        func, an, noalias, scoped_na, deref, nw, cfrozen, nounwind, scoped, breg, rpar, ofz, nocap,
        nashel, opts, None,
    )
}

/// Like [`run`], also recording every instruction speculatively hoisted out of
/// its original block as `inst -> (orig_block, safe_at_block_head)` so the
/// pipeline can drop/demote site-scoped facts (`!nonnull`, `inbounds`,
/// `vfacts` load ranges and no-wrap flags).
#[allow(clippy::too_many_arguments)]
pub fn run_spec(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    deref: &FxHashMap<Value, (u64, bool)>,
    nw: &FxHashMap<FuncRef, bool>,
    cfrozen: &FxHashMap<FuncRef, u64>,
    nounwind: &FxHashSet<FuncRef>,
    scoped: &FxHashMap<Inst, pliron::context::Ptr<pliron::basic_block::BasicBlock>>,
    breg: &FxHashMap<Block, pliron::context::Ptr<pliron::basic_block::BasicBlock>>,
    rpar: &pliron::cols::ColMap<pliron::context::Ptr<pliron::basic_block::BasicBlock>, pliron::context::Ptr<pliron::basic_block::BasicBlock>>,
    ofz: &FxHashMap<Value, Vec<(u64, pliron::context::Ptr<pliron::basic_block::BasicBlock>)>>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    nashel: bool,
    opts: impl Into<LicmOpts>,
    mut speculated: Option<&mut FxHashMap<Inst, (Block, bool)>>,
) -> usize {
    let opts: LicmOpts = opts.into();
    let press_off = opts.press_off;
    let mut la = LoopAnalysis::new();
    let gte_on = crate::env_is("PLIRON_LICM_GTE", "1")
        || (opts.gte && !crate::env_is("PLIRON_LICM_GTE", "0"));
    let (cfg, dt) = an.cfg_dt(func);
    la.compute(func, cfg, dt);
    let ps_owned = an.lf_inputs(func).2.clone();
    let ps = &ps_owned;
    // `PLIRON_LICM_FROZEN_LOOP=1`: an operand-frozen record also under the
    // value its key stands for now. Lowering keys a record by the clone's
    // caller-side operand; a later pass may make that operand an alias or
    // a single-source param of the value loads root at (quicksort's
    // second partition: the record names `v402`, the loads `v54 + 8`).
    // Equal values: the freeze is the same claim.
    let ofz_norm;
    let ofz = if pliron_cfg::env_is("PLIRON_LICM_FROZEN_LOOP", "1") && !ofz.is_empty() {
        let mut m = ofz.clone();
        for (&k, rs) in ofz {
            let Some(mut v) = func.dfg.try_resolve_aliases(k) else {
                continue;
            };
            for _ in 0..16 {
                match ps.get(&v).and_then(|&s| func.dfg.try_resolve_aliases(s)) {
                    Some(s) if s != v => v = s,
                    _ => break,
                }
            }
            if v != k {
                let e = m.entry(v).or_default();
                for r in rs {
                    if !e.contains(r) {
                        e.push(*r);
                    }
                }
            }
        }
        ofz_norm = m;
        &ofz_norm
    } else {
        ofz
    };
    let (iso, escapes, ncc) =
        loadfwd::isolated_escapes(func, noalias, ps, cfrozen, nocap, scoped_na);
    // `PLIRON_LICM_SLOTPROV=1` (opt-in): slots that escaped only by a
    // variable index (`buf[i]`) still name an object of their own.
    let _slots = SlotsGuard;
    let slotprov_on = crate::env_is("PLIRON_LICM_SLOTPROV", "1")
        || (opts.slotprov && !crate::env_is("PLIRON_LICM_SLOTPROV", "0"));
    if escapes.keys().any(|r| matches!(r, Root::S(_))) && slotprov_on {
        let uses = an.uses(func);
        let sp = crate::slotprov::compute(func, &uses);
        if let Some(sp) = &sp
            && pliron_cfg::tracing_on()
        {
            tracing::debug!(target: "pliron::licm", "licm slotprov {}: contained={:?}", func.name, sp.contained());
        }
        SLOTS.with(|s| *s.borrow_mut() = sp);
    }
    // `PLIRON_LICM_NASHEL`: function-local `captures(none)` for the
    // entry `noalias` params — which provenance escapes where, so each
    // loop can tell which roots it shelters (`Shel` in `run_loop`).
    let pe = if nashel && !noalias.is_empty() {
        let cands: FxHashSet<Value> = noalias
            .iter()
            .copied()
            .filter(|v| !scoped_na.contains(v))
            .collect();
        let (_cfg, pf, _ps) = an.lf_inputs(func);
        loadfwd::provescapes(func, &cands, pf, nocap)
    } else {
        None
    };
    // Operand-frozen values name their own scope roots (same merged set
    // loadfwd uses): peeling past one would lose the `ofz` claim before the
    // region check can apply it.
    let mut stop: FxHashSet<Value> = noalias.clone();
    stop.extend(ofz.keys().copied());
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::licm", tracing::Level::DEBUG);
    if debug {
        tracing::debug!(target: "pliron::licm", "licm iso {}: noalias={:?} scoped={:?} iso={:?} escapes={:?}", func.name, noalias, scoped_na, iso, escapes);
        if let Some(pe) = &pe {
            tracing::debug!(target: "pliron::licm", "licm pe {}: esc={:?}", func.name, pe.esc);
        }
    }
    // Innermost first: values hoisted out of an inner loop become candidates
    // for the enclosing loop on the same pass.
    let mut loops: Vec<Loop> = la.loops().collect();
    loops.sort_by_key(|&lp| {
        std::cmp::Reverse(
            func.layout
                .blocks()
                .filter(|&b| la.is_in_loop(b, lp))
                .map(|b| la.loop_level(b).level())
                .max()
                .unwrap_or(0),
        )
    });
    // `run_loop` already caps its own moves at MAX_MOVES; a shared budget
    // starves every later loop once one loop's rematerialized constants
    // consume it (e.g. `SplitWhitespace::next`: ~90 iconsts hoisted from an
    // early loop left zero moves for the hot char loop's loads). Keep a
    // looser function-level bound only as a compile-time guard.
    let mut n = 0;
    for lp in loops.into_iter().take(MAX_LOOPS) {
        // `la` is owned by this pass and stays valid across `run_loop`'s
        // edge splits/promotion (splits only lengthen paths, and fresh
        // blocks are in no loop), but `cfg`/`dt` no longer reflect the
        // CFG — e.g. a split edge leaves `pred_iter` without the new
        // block and without the pred's redirected edge, so an entry
        // scan can count one outside edge where several exist. Read the
        // fresh pair through `an` each iteration.
        // `PLIRON_LICM_NCC=1` (`nocap` non-empty): a root whose every
        // escape is a `nocapture` call operand has no lasting alias once
        // those calls return, so inside a loop holding none of them it is
        // as isolated as a root that never escapes (loadfwd's `ncc`).
        // regex's `next_state` hands `qnext` to the out-of-line
        // `follow_epsilons`, outside the loop that decodes a state into
        // `qnext`; that loop reloaded five of its fields per element.
        let iso_lp;
        let iso_l = if ncc.is_empty() {
            &iso
        } else {
            let mut s = iso.clone();
            for r in &ncc {
                if escapes
                    .get(r)
                    .is_none_or(|bs| bs.iter().all(|&b| !la.is_in_loop(b, lp)))
                {
                    s.insert(*r);
                }
            }
            iso_lp = s;
            &iso_lp
        };
        let n2 = {
            let (cfg, dt) = an.cfg_dt(func);
            run_loop(
                func, &ps, &stop, noalias, cfg, dt, &la, lp, iso_l, &escapes, deref, scoped_na, nw, nounwind, debug,
                scoped, breg, rpar, ofz, pe.as_ref(), gte_on, press_off, opts.int_regs,
                speculated.as_deref_mut(),
            )
        };
        n += n2;
        if n2 > 0 {
            an.invalidate(func);
        }
        if n >= MAX_MOVES * MAX_LOOPS {
            break;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::condcodes::IntCC;
    use cranelift_codegen::ir::{
        AbiParam, Function, InstBuilder, Signature, StackSlotData, StackSlotKind, UserFuncName,
    };
    use cranelift_codegen::isa::CallConv;

    /// `run` caches `cfg`/`dt`/`la` once, but `run_loop` splits edges: a pred
    /// redirected through a split block leaves the stale `pred_iter` seeing
    /// the old pred whose edge no longer reaches `h` and not seeing the new
    /// block at all, so the unique-entry scan undercounts and hoists to a
    /// block that doesn't dominate the header (pulldown-cmark's
    /// `Chars::advance_by` ICE'd stage2 on this).
    /// Shape: sibling loop `sb`'s exit edge enters outer header `h`; `h`
    /// also has the entry edge from `b0` and holds an iconst the header
    /// uses.
    #[test]
    fn entry_scan_counts_split_edge_preds() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let rest = func.dfg.make_block();
        let inh = func.dfg.make_block();
        let sb = func.dfg.make_block();
        let h = func.dfg.make_block();
        let hbody = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, rest, inh, sb, h, hbody, done] {
            func.layout.append_block(b);
        }
        let ss =
            func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        let hp = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let c0 = cur.ins().iconst(types::I8, 1);
        let forty_two = cur.ins().iconst(types::I64, 42);
        cur.ins().brif(c0, rest, &[], h, &[forty_two.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(rest);
        cur.ins().jump(inh, &[]);

        // Loop `sb`: the store makes `ss` a promote candidate; `sb`'s exit
        // edge to `h` gets split by `promote_loc`, leaving `h` entered from
        // both the `b0` edge and the fresh split block.
        let mut cur = FuncCursor::new(&mut func).at_bottom(inh);
        let a = cur.ins().stack_addr(types::I64, ss, 0);
        let seven = cur.ins().iconst(types::I64, 7);
        cur.ins().store(MemFlagsData::new(), seven, a, 0);
        cur.ins().jump(sb, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(sb);
        let c2 = cur.ins().iconst(types::I8, 0);
        let three = cur.ins().iconst(types::I64, 3);
        cur.ins().brif(c2, h, &[three.into()], inh, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let k = cur.ins().iconst(types::I64, 0);
        let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, hp, k);
        cur.ins().brif(r, hbody, &[], done, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(hbody);
        let one = cur.ins().iconst(types::I64, 1);
        cur.ins().jump(h, &[one.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            false,
            false,
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A header param `p` that every edge fills with the same preheader
    /// value resolves through `param_src` to that value, so `inv` accepts
    /// it — but the param does not dominate the preheader. Hoisting must
    /// move the resolved operand, not the param (memchr's
    /// `searcher_kind_two_way` ICE'd stage1 on this: an `iadd p, 48` moved
    /// out still naming `p`).
    #[test]
    fn hoist_rewrites_forwarded_param_operand() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let lbody = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, h, lbody, done] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let fv = cur.ins().iconst(types::I64, 5);
        cur.ins().jump(h, &[fv.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
        cur.ins().brif(r, lbody, &[], done, &[]);

        // `iadd p, k` in the body; `p` forwards `fv` on both edges into
        // `h`, so `psrc(p)` is `fv` and `inv(p)` holds — the hoisted inst
        // must use `fv`, not `p`. `s` needs no use: the verifier checks a
        // moved inst's operands regardless.
        let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
        let k = cur.ins().iconst(types::I64, 48);
        cur.ins().iadd(p, k);
        cur.ins().jump(h, &[fv.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            false,
            false,
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `load notrap` at `stack_addr ss + wild_offset` is not a stack
    /// access — the address arithmetic left the slot entirely — so it
    /// is not unconditionally dereferenceable and must not hoist out
    /// of the loop onto the unconditional preheader path (rustlantis
    /// seed 41 SIGSEGV: `load.i128` at `ss84 + 0x2518_0084_2820_8000`,
    /// a load that sat on a path the program never runs).
    /// In-bounds slot accesses still hoist.
    #[test]
    fn wild_offset_load_stays_in_loop() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let lbody = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, h, lbody, done] {
            func.layout.append_block(b);
        }
        let ss =
            func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 64, 4));
        let p = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let fv = cur.ins().iconst(types::I64, 5);
        let a = cur.ins().stack_addr(types::I64, ss, 0);
        let wild = cur
            .ins()
            .iconst(types::I64, 0x2518_0084_2820_8000u64 as i64);
        let eight = cur.ins().iconst(types::I64, 8);
        cur.ins().jump(h, &[fv.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
        cur.ins().brif(r, lbody, &[], done, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
        let wildp = cur.ins().iadd(a, wild);
        let w = cur
            .ins()
            .load(types::I128, MemFlagsData::new().with_notrap(), wildp, 0);
        let okp = cur.ins().iadd(a, eight);
        let ok = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), okp, 0);
        cur.ins().jump(h, &[fv.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            false,
            false,
        );
        let blk = |v: Value| {
            func.layout
                .inst_block(func.dfg.value_def(v).inst().unwrap())
                .unwrap()
        };
        assert_eq!(
            blk(w),
            lbody,
            "wild-offset load left the loop:\n{}",
            func.display()
        );
        assert_eq!(
            blk(ok),
            b0,
            "in-bounds load failed to hoist:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `load.i64 notrap p+8` against a `dereferenceable(8)` root reads
    /// bytes 8..16 — past the proven range. The bound must cover the
    /// access *including* the inst's `offset` imm; checking only the
    /// peel offset would speculate a read past the marked object onto
    /// the unconditional path (a `notrap` load on a never-taken path
    /// can carry any offset). In-bounds accesses still hoist.
    #[test]
    fn offset_past_deref_bound_stays_in_loop() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let lbody = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, h, lbody, done] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(h, types::I64);
        let q = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let fv = cur.ins().iconst(types::I64, 5);
        let ptr = cur.ins().iconst(types::I64, 0x1000);
        cur.ins().jump(h, &[fv.into(), ptr.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
        cur.ins().brif(r, lbody, &[], done, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
        let wild = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), q, 8);
        let ok = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), q, 0);
        cur.ins().jump(h, &[fv.into(), ptr.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        let mut deref = FxHashMap::default();
        deref.insert(ptr, (8, false));
        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &deref,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            false,
            false,
        );
        let blk = |v: Value| {
            func.layout
                .inst_block(func.dfg.value_def(v).inst().unwrap())
                .unwrap()
        };
        assert_eq!(
            blk(wild),
            lbody,
            "load past the dereferenceable bound left the loop:\n{}",
            func.display()
        );
        assert_eq!(
            blk(ok),
            b0,
            "in-bounds load failed to hoist:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A `noalias`+`readonly` pointee (`deref` with `!writable`) is only
    /// ever read through its root — no store or call in the loop can
    /// legally write it, so the clobber scan must not count writers
    /// against it. Without that, a `&T` param's field loads miss
    /// hoisting whenever the loop body contains any store at all
    /// (the typical case). A `writable` root's overlapping load still
    /// stays — its pointee may be written.
    #[test]
    fn readonly_root_load_hoists_past_store() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let lbody = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, h, lbody, done] {
            func.layout.append_block(b);
        }
        let p = func.dfg.append_block_param(h, types::I64);
        let rp = func.dfg.append_block_param(h, types::I64);
        let wp = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let fv = cur.ins().iconst(types::I64, 5);
        let ro = cur.ins().iconst(types::I64, 0x1000);
        let wr = cur.ins().iconst(types::I64, 0x2000);
        cur.ins().jump(h, &[fv.into(), ro.into(), wr.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
        cur.ins().brif(r, lbody, &[], done, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
        let x = cur.ins().iconst(types::I64, 7);
        cur.ins().store(MemFlagsData::new(), x, wp, 0);
        let a = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), rp, 0);
        let b = cur
            .ins()
            .load(types::I32, MemFlagsData::new().with_notrap(), wp, 4);
        cur.ins().store(MemFlagsData::new(), b, wp, 8);
        cur.ins().jump(h, &[a.into(), ro.into(), wr.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        cur.ins().return_(&[fv]);

        let mut deref = FxHashMap::default();
        deref.insert(ro, (16, false));
        deref.insert(wr, (16, true));
        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &deref,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            false,
            false,
        );
        let blk = |v: Value| {
            func.layout
                .inst_block(func.dfg.value_def(v).inst().unwrap())
                .unwrap()
        };
        assert_eq!(
            blk(a),
            b0,
            "readonly-root load missed the hoist past an unrelated store:\n{}",
            func.display()
        );
        assert_eq!(
            blk(b),
            lbody,
            "writable-root load left a loop that writes it:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// A scope-name root with no `deref` fact of its own — an inlined
    /// `hash_one`'s `&RandomState` operand `q = m + 16` — borrows the
    /// entry param's `dereferenceable`+readonly fact: `load q+0` hoists
    /// past an unrelated store (hmget's SipHash `k0` reload), while
    /// `load q+16` (bytes 32..40 of a 32-byte pointee) stays.
    /// `PLIRON_LICM_PEEL=0` keeps both in the loop.
    #[test]
    fn scope_name_load_borrows_param_deref() {
        let build = || {
            let mut sig = Signature::new(CallConv::Fast);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let h = func.dfg.make_block();
            let lbody = func.dfg.make_block();
            let done = func.dfg.make_block();
            for b in [b0, h, lbody, done] {
                func.layout.append_block(b);
            }
            let m = func.dfg.append_block_param(b0, types::I64);
            let w = func.dfg.append_block_param(b0, types::I64);
            let p = func.dfg.append_block_param(h, types::I64);

            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let k = cur.ins().iconst(types::I64, 16);
            let q = cur.ins().iadd(m, k);
            let fv = cur.ins().iconst(types::I64, 5);
            cur.ins().jump(h, &[fv.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one = cur.ins().iconst(types::I64, 1);
            let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
            cur.ins().brif(r, lbody, &[], done, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
            let x = cur.ins().iconst(types::I64, 7);
            cur.ins().store(MemFlagsData::new(), x, w, 0);
            let a = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), q, 0);
            let c = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), q, 16);
            let s = cur.ins().iadd(a, c);
            cur.ins().jump(h, &[s.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(done);
            cur.ins().return_(&[fv]);

            let mut deref = FxHashMap::default();
            deref.insert(m, (32, false));
            deref.insert(w, (16, true));
            let na: FxHashSet<Value> = [q].into_iter().collect();
            run(
                &mut func,
                &mut crate::pipeline::Analysis::default(),
                &na,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
            false,
                false,
            );
            let flags =
                cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
            if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
                panic!("licm produced invalid IR: {e}\n{}", func.display());
            }
            let blk = |v: Value| {
                func.layout
                    .inst_block(func.dfg.value_def(v).inst().unwrap())
                    .unwrap()
            };
            (blk(a) == b0, blk(c) == lbody, func.display().to_string())
        };
        PEEL_TEST.with(|f| f.set(2));
        let (hoisted, stayed, ir) = build();
        assert!(!hoisted && stayed, "peel off: scope-name load moved:\n{ir}");
        PEEL_TEST.with(|f| f.set(1));
        let (hoisted, stayed, ir) = build();
        PEEL_TEST.with(|f| f.set(0));
        assert!(hoisted, "peel on: in-bounds scope-name load stayed in the loop:\n{ir}");
        assert!(stayed, "peel on: load past the param's bytes left the loop:\n{ir}");
    }

    /// A writable `noalias` entry param (`&mut self`) can be written only
    /// through addresses derived from it, so a store through a pointer
    /// *loaded* from one of its fields (e.g. `self.dict`) cannot clobber
    /// the param's other fields: `load m+40` hoists past `store x, q`
    /// where `q = load m+8` — `m` is isolated, so no loaded pointer is
    /// `m`-based. A store through `iadd m, 28` overlaps `load m+24`
    /// without matching its loc — too wild for promotion, so the load
    /// stays (a store at the load's exact offset would promote instead).
    /// Models `miniz_oxide::compress_inner`'s field reloads.
    #[test]
    fn mut_noalias_root_hoists_past_nonderived_store() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let lbody = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, h, lbody, done] {
            func.layout.append_block(b);
        }
        let m = func.dfg.append_block_param(b0, types::I64);
        let p = func.dfg.append_block_param(h, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let fv = cur.ins().iconst(types::I64, 5);
        let q = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), m, 8);
        let k28 = cur.ins().iconst(types::I64, 28);
        let mp28 = cur.ins().iadd(m, k28);
        cur.ins().jump(h, &[fv.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let one = cur.ins().iconst(types::I64, 1);
        let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
        cur.ins().brif(r, lbody, &[], done, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
        let x = cur.ins().iconst(types::I64, 7);
        cur.ins().store(MemFlagsData::new(), x, q, 0);
        cur.ins().store(MemFlagsData::new(), x, mp28, 0);
        let a = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), m, 24);
        let b = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), m, 40);
        let s = cur.ins().iadd(a, b);
        cur.ins().jump(h, &[s.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        cur.ins().return_(&[fv]);

        let mut deref = FxHashMap::default();
        deref.insert(m, (64, true));
        let na: FxHashSet<Value> = [m].into_iter().collect();
        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &na,
            &FxHashSet::default(),
            &deref,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            true,
            false,
        );
        let blk = |v: Value| {
            func.layout
                .inst_block(func.dfg.value_def(v).inst().unwrap())
                .unwrap()
        };
        assert_eq!(
            blk(a),
            lbody,
            "store through the derived pointer must still clobber:\n{}",
            func.display()
        );
        assert_eq!(
            blk(b),
            b0,
            "load-derived store wrongly blocked the noalias field load:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// The same `noalias` param, but the store goes through `sel` — a
    /// `select` that can produce the param itself or another entry param
    /// (a caller can hand in an `m`-based pointer, e.g. `&mut s.field`):
    /// its offset within `*m` is unknown, so it can hit `load m+40` and
    /// the load must stay in the loop. When `m`'s pointer escapes into
    /// memory (`store p, m` before the loop), even a load-derived store
    /// is suspect and `load m+40` stays too.
    #[test]
    fn mut_noalias_maybe_derived_store_stays() {
        let build = |plant: bool| {
            let mut sig = Signature::new(CallConv::Fast);
            for _ in 0..3 {
                sig.params.push(AbiParam::new(types::I64));
            }
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let h = func.dfg.make_block();
            let lbody = func.dfg.make_block();
            let done = func.dfg.make_block();
            for b in [b0, h, lbody, done] {
                func.layout.append_block(b);
            }
            let m = func.dfg.append_block_param(b0, types::I64);
            let other = func.dfg.append_block_param(b0, types::I64);
            let sink = func.dfg.append_block_param(b0, types::I64);
            let p = func.dfg.append_block_param(h, types::I64);

            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let fv = cur.ins().iconst(types::I64, 5);
            let q = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), m, 8);
            let cnd = cur.ins().icmp(IntCC::UnsignedGreaterThan, m, other);
            let sel = cur.ins().select(cnd, m, other);
            if plant {
                // `m` escapes into memory: a `q`-style load may now yield
                // an `m`-based pointer, so nothing is provably clean.
                cur.ins().store(MemFlagsData::new(), m, sink, 0);
            }
            cur.ins().jump(h, &[fv.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one = cur.ins().iconst(types::I64, 1);
            let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
            cur.ins().brif(r, lbody, &[], done, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
            let x = cur.ins().iconst(types::I64, 7);
            cur.ins().store(MemFlagsData::new(), x, q, 0);
            let b = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), m, 40);
            cur.ins().store(MemFlagsData::new(), x, sel, 0);
            cur.ins().jump(h, &[b.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(done);
            cur.ins().return_(&[fv]);

            let mut deref = FxHashMap::default();
            deref.insert(m, (64, true));
            let na: FxHashSet<Value> = [m].into_iter().collect();
            run(
                &mut func,
                &mut crate::pipeline::Analysis::default(),
                &na,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
            true,
                false,
            );
            func.layout
                .inst_block(func.dfg.value_def(b).inst().unwrap())
                .unwrap()
                == lbody
        };
        // `sel` can be `other`, possibly `m`-based at any offset: clobber.
        assert!(build(false), "maybe-derived store must block the hoist");
        // With `m` escaped, `q` itself is suspect: `b` still stays.
        assert!(build(true), "escaped noalias root must not shelter loads");
    }

    /// `compress_inner`'s `s.head[h]` shape: `iadd(m, i)` — a variable
    /// index into `*m` — keeps `m`'s provenance, so a store through it
    /// still clobbers `*m` locs, but it is NOT an escape: it plants
    /// nothing, so `m` stays sheltered and a store through a pointer
    /// loaded from `*m` can't clobber the fields. A `load`-only use of
    /// the derived address leaves `load m+40` free to hoist; turning it
    /// into a store keeps the load in the loop.
    #[test]
    fn mut_noalias_indexed_addr_taints_but_does_not_escape() {
        let build = |indexed_store: bool| {
            let mut sig = Signature::new(CallConv::Fast);
            for _ in 0..2 {
                sig.params.push(AbiParam::new(types::I64));
            }
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let h = func.dfg.make_block();
            let lbody = func.dfg.make_block();
            let done = func.dfg.make_block();
            for b in [b0, h, lbody, done] {
                func.layout.append_block(b);
            }
            let m = func.dfg.append_block_param(b0, types::I64);
            let i = func.dfg.append_block_param(b0, types::I64);
            let p = func.dfg.append_block_param(h, types::I64);

            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let fv = cur.ins().iconst(types::I64, 5);
            let q = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), m, 8);
            // `mi = m + i`: variable field index — `m`-based but only
            // ever an address, never planted.
            let mi = cur.ins().iadd(m, i);
            cur.ins().jump(h, &[fv.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one = cur.ins().iconst(types::I64, 1);
            let r = cur.ins().icmp(IntCC::UnsignedGreaterThan, p, one);
            cur.ins().brif(r, lbody, &[], done, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(lbody);
            let x = cur.ins().iconst(types::I64, 7);
            cur.ins().store(MemFlagsData::new(), x, q, 0);
            if indexed_store {
                cur.ins().store(MemFlagsData::new(), x, mi, 0);
            } else {
                let _t = cur
                    .ins()
                    .load(types::I64, MemFlagsData::new().with_notrap(), mi, 0);
            }
            let b = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), m, 40);
            cur.ins().jump(h, &[b.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(done);
            cur.ins().return_(&[fv]);

            let mut deref = FxHashMap::default();
            deref.insert(m, (64, true));
            let na: FxHashSet<Value> = [m].into_iter().collect();
            run(
                &mut func,
                &mut crate::pipeline::Analysis::default(),
                &na,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
            true,
                false,
            );
            func.layout
                .inst_block(func.dfg.value_def(b).inst().unwrap())
                .unwrap()
                == lbody
        };
        // `mi` exists but is only read through: `m` is sheltered, the
        // `q`-store can't be `m`-based, and `b` hoists out.
        assert!(
            !build(false),
            "load-derived store wrongly kept the noalias field load in the loop"
        );
        // `store x, [mi]` writes `*m` at an unknown offset: `b` stays.
        assert!(
            build(true),
            "store through the derived address must still clobber"
        );
    }

    /// `z.len`-style reload past `z.data` stores: the store's merged-param
    /// address (`{inline v0+8, loaded heap ptr}` arms — `SmallVec`'s
    /// spilled/inline union) taints every sibling field as one whole-address
    /// root. `addr_arms` decomposes it: the `v0`-arm clears on bounded byte
    /// disjointness (index `& 3` caps stores below the `+40` field), the
    /// loaded-pointer arm clears on provenance — so the field load hoists.
    #[test]
    fn merged_param_store_arms_clear_sibling_field() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let out = func.dfg.make_block();
        for b in [b0, h, out] {
            func.layout.append_block(b);
        }
        let v0 = func.dfg.append_block_param(b0, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let c0 = cur.ins().iconst(types::I8, 0);
        let zero = cur.ins().iconst(types::I64, 0);
        let inline = cur.ins().iadd_imm(v0, 8);
        let len_addr = cur.ins().iadd_imm(v0, 40);
        let heap = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 16);
        // `vp`'s single edge-arg — the select — decomposes to the
        // `{v0+8, loaded}` pair, exactly the param-merge arms.
        let sel = cur.ins().select(c0, inline, heap);
        cur.ins().jump(h, &[sel.into(), zero.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let vp = cur.func.dfg.append_block_param(h, types::I64);
        let vi = cur.func.dfg.append_block_param(h, types::I64);
        let len = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), len_addr, 0);
        let _ = len;
        let idx = cur.ins().band_imm(vi, 3);
        let addr = cur.ins().iadd(vp, idx);
        let seven = cur.ins().iconst(types::I64, 7);
        cur.ins().store(MemFlagsData::new().with_notrap(), seven, addr, 0);
        let next = cur.ins().iadd_imm(vi, 8);
        let cnd = cur.ins().icmp_imm(IntCC::UnsignedLessThan, next, 64);
        cur.ins().brif(cnd, h, &[vp.into(), next.into()], out, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(out);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        let mut noalias = FxHashSet::default();
        noalias.insert(v0);
        let mut deref = FxHashMap::default();
        deref.insert(v0, (48, true));
        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &noalias,
            &FxHashSet::default(),
            &deref,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            true,
            false,
        );
        let loads_in_loop = func
            .layout
            .block_insts(h)
            .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Load { .. }))
            .count();
        assert_eq!(loads_in_loop, 0, "field load should hoist past merged-ptr stores");
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// `merged_param_store_arms_clear_sibling_field` without the `band`
    /// index bound: the `v0` arm is near-wild `[8, 512)` and only the
    /// arm root's `deref` extent bounds it. In a 40-byte object the arm
    /// clamps to `[8,40)` — disjoint from the `+40` load (outside the
    /// object, `gte`-safe), which hoists. In a 48-byte object `+40` is
    /// writable tail — the clamp must not shave the object's last bytes,
    /// so the load stays; `0` bytes is "no extent claim", no clamp.
    #[test]
    fn merged_param_store_arms_clamp_to_deref_extent() {
        let build = |extent: u64| {
            let mut sig = Signature::new(CallConv::Fast);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let h = func.dfg.make_block();
            let out = func.dfg.make_block();
            for b in [b0, h, out] {
                func.layout.append_block(b);
            }
            let v0 = func.dfg.append_block_param(b0, types::I64);

            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let c0 = cur.ins().iconst(types::I8, 0);
            let zero = cur.ins().iconst(types::I64, 0);
            let three = cur.ins().iconst(types::I64, 3);
            let inline = cur.ins().iadd_imm(v0, 8);
            let len_addr = cur.ins().iadd_imm(v0, 40);
            let heap = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 16);
            let sel = cur.ins().select(c0, inline, heap);
            cur.ins().jump(h, &[sel.into(), zero.into(), three.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let vp = cur.func.dfg.append_block_param(h, types::I64);
            let vi = cur.func.dfg.append_block_param(h, types::I64);
            let v3 = cur.func.dfg.append_block_param(h, types::I64);
            let len = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), len_addr, 0);
            let _ = len;
            let idx = cur.ins().ishl(vi, v3);
            let addr = cur.ins().iadd(vp, idx);
            let seven = cur.ins().iconst(types::I64, 7);
            cur.ins().store(MemFlagsData::new().with_notrap(), seven, addr, 0);
            let next = cur.ins().iadd_imm(vi, 8);
            let cnd = cur.ins().icmp_imm(IntCC::UnsignedLessThan, next, 64);
            cur.ins().brif(cnd, h, &[vp.into(), next.into(), v3.into()], out, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(out);
            let z = cur.ins().iconst(types::I64, 0);
            cur.ins().return_(&[z]);

            let mut noalias = FxHashSet::default();
            noalias.insert(v0);
            let mut deref = FxHashMap::default();
            deref.insert(v0, (extent, true));
            run(
                &mut func,
                &mut crate::pipeline::Analysis::default(),
                &noalias,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                true,
                LicmOpts {
                    gte: true,
                    ..Default::default()
                },
            );
            let n = func
                .layout
                .block_insts(h)
                .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Load { .. }))
                .count();
            let flags =
                cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
            if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
                panic!("licm produced invalid IR: {e}\n{}", func.display());
            }
            n
        };
        assert_eq!(
            build(40),
            0,
            "arm clamped to the 40-byte extent should clear the +40 load"
        );
        assert_eq!(
            build(48),
            1,
            "the object's last 8 bytes are still writable: +40 stays clobbered"
        );
        assert_eq!(
            build(0),
            1,
            "bytes == 0 is no extent claim: the wild arm keeps the load"
        );
    }

    /// Montgomery's merged store address: the heap arm's root is the
    /// load result `heap = load(v0+8)` — a pointer loaded out of `v0`'s
    /// own object. Under shelter (no `v0` provenance planted in memory
    /// the loop observes) that arm is provably not `v0`-based, so the
    /// store can write memory reachable from `*v0` but never the
    /// `v0`-rooted header fields themselves: `load v0+0` / `load v0+40`
    /// hoist. When a `v0`-derived value IS planted in memory ahead of
    /// the loop, the loaded heap pointer could be a replanted
    /// `v0`-derived copy — every arm is suspect and the loads stay.
    /// (The escape must be a plain memory store: `provescapes` treats
    /// operand-0 stores as the planting site.)
    #[test]
    fn merged_store_loaded_ptr_arm_clears_when_sheltered() {
        let build = |plant: bool| {
            let mut sig = Signature::new(CallConv::Fast);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let h = func.dfg.make_block();
            let out = func.dfg.make_block();
            for b in [b0, h, out] {
                func.layout.append_block(b);
            }
            let v0 = func.dfg.append_block_param(b0, types::I64);

            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let c0 = cur.ins().iconst(types::I8, 0);
            let zero = cur.ins().iconst(types::I64, 0);
            let inline = cur.ins().iadd_imm(v0, 8);
            if plant {
                // A `v0`-derived pointer externalizes into memory the
                // heap load can observe: shelter is gone, and the heap
                // pointer below can genuinely be the replanted copy.
                cur.ins().store(MemFlagsData::new().with_notrap(), inline, v0, 8);
            }
            let heap = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 8);
            let sel = cur.ins().select(c0, inline, heap);
            cur.ins().jump(h, &[sel.into(), zero.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let vp = cur.func.dfg.append_block_param(h, types::I64);
            let vi = cur.func.dfg.append_block_param(h, types::I64);
            let cap = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 0);
            let len = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 40);
            let idx = cur.ins().band_imm(vi, 3);
            let idx8 = cur.ins().ishl_imm(idx, 3);
            let addr = cur.ins().iadd(vp, idx8);
            let seven = cur.ins().iconst(types::I64, 7);
            cur.ins().store(MemFlagsData::new().with_notrap(), seven, addr, 0);
            let s = cur.ins().iadd(cap, len);
            let next = cur.ins().iadd(vi, s);
            let cnd = cur.ins().icmp_imm(IntCC::UnsignedLessThan, next, 64);
            cur.ins().brif(cnd, h, &[vp.into(), next.into()], out, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(out);
            let z = cur.ins().iconst(types::I64, 0);
            cur.ins().return_(&[z]);

            let mut noalias = FxHashSet::default();
            noalias.insert(v0);
            let mut deref = FxHashMap::default();
            deref.insert(v0, (48, true));
            run(
                &mut func,
                &mut crate::pipeline::Analysis::default(),
                &noalias,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                true,
                false,
            );
            let n = func
                .layout
                .block_insts(h)
                .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Load { .. }))
                .count();
            let flags =
                cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
            if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
                panic!("licm produced invalid IR: {e}\n{}", func.display());
            }
            n
        };
        assert_eq!(
            build(false),
            0,
            "sheltered: the loaded-ptr arm is provably not v0-based, header loads hoist"
        );
        assert_eq!(
            build(true),
            2,
            "a planted v0-derived pointer breaks shelter: the heap arm is suspect again"
        );
    }

    /// The same merged store, but the heap alternative of the merge is a
    /// second entry param, not a load result: a caller can hand in a
    /// `v0`-based pointer (`&mut s.field` beside `&mut s`) with no
    /// in-function derivation `taint` could track, so even under shelter
    /// the param arm is suspect and the header loads stay.
    #[test]
    fn merged_store_entry_param_arm_stays() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let out = func.dfg.make_block();
        for b in [b0, h, out] {
            func.layout.append_block(b);
        }
        let v0 = func.dfg.append_block_param(b0, types::I64);
        let w = func.dfg.append_block_param(b0, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let c0 = cur.ins().iconst(types::I8, 0);
        let zero = cur.ins().iconst(types::I64, 0);
        let inline = cur.ins().iadd_imm(v0, 8);
        let sel = cur.ins().select(c0, inline, w);
        cur.ins().jump(h, &[sel.into(), zero.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let vp = cur.func.dfg.append_block_param(h, types::I64);
        let vi = cur.func.dfg.append_block_param(h, types::I64);
        let cap = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 0);
        let len = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), v0, 40);
        let idx = cur.ins().band_imm(vi, 3);
        let idx8 = cur.ins().ishl_imm(idx, 3);
        let addr = cur.ins().iadd(vp, idx8);
        let seven = cur.ins().iconst(types::I64, 7);
        cur.ins().store(MemFlagsData::new().with_notrap(), seven, addr, 0);
        let s = cur.ins().iadd(cap, len);
        let next = cur.ins().iadd(vi, s);
        let cnd = cur.ins().icmp_imm(IntCC::UnsignedLessThan, next, 64);
        cur.ins().brif(cnd, h, &[vp.into(), next.into()], out, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(out);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().return_(&[z]);

        let mut noalias = FxHashSet::default();
        noalias.insert(v0);
        let mut deref = FxHashMap::default();
        deref.insert(v0, (48, true));
        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            &noalias,
            &FxHashSet::default(),
            &deref,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            true,
            false,
        );
        let loads_in_loop = func
            .layout
            .block_insts(h)
            .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Load { .. }))
            .count();
        assert_eq!(
            loads_in_loop, 2,
            "an entry-param arm stays suspect even under shelter:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    /// Under `PLIRON_LICM_INNERPRESS=2` a `notrap` load hoists free
    /// whether or not its result lives across an inner loop: regalloc2
    /// cannot rematerialize a load, so the spill it risks is a reload
    /// per use, what the unhoisted load already pays (`=1` keeps
    /// refusing the crossing case — montgomery's `x`/`y` `SmallVec`
    /// fields feed selects and bounds before the first inner multiply
    /// loop; `z`/`m` fields and the flag cross one).
    #[test]
    fn innerpress_free_when_not_live_across_inner() {
        let build = |crossing: bool| {
            let mut sig = Signature::new(CallConv::Fast);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let b0 = func.dfg.make_block();
            let h = func.dfg.make_block();
            let before = func.dfg.make_block();
            let alt = func.dfg.make_block();
            let inner = func.dfg.make_block();
            let post = func.dfg.make_block();
            let latch = func.dfg.make_block();
            let done = func.dfg.make_block();
            for b in [b0, h, before, alt, inner, post, latch, done] {
                func.layout.append_block(b);
            }
            let v0 = func.dfg.append_block_param(b0, types::I64);
            let v1 = func.dfg.append_block_param(b0, types::I64);

            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            let c0 = cur.ins().iconst(types::I64, 0);
            cur.ins().jump(h, &[c0.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let iv = cur.func.dfg.append_block_param(h, types::I64);
            let c10 = cur.ins().iconst(types::I64, 10);
            let cond = cur.ins().icmp(IntCC::UnsignedLessThan, iv, c10);
            cur.ins().brif(cond, before, &[], done, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(before);
            let a = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), v0, 8);
            let b = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), v1, 16);
            // `a` and `b` both get an upstream use; `b` gets a second
            // one past the inner loop when `crossing`.
            let r1 = cur.ins().icmp(IntCC::UnsignedLessThan, a, c10);
            let r2 = cur.ins().icmp(IntCC::UnsignedLessThan, b, c10);
            let r = cur.ins().band(r1, r2);
            cur.ins().brif(r, inner, &[c0.into()], alt, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(alt);
            cur.ins().jump(inner, &[c0.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(inner);
            let j = cur.func.dfg.append_block_param(inner, types::I64);
            let j1 = cur.ins().iadd_imm(j, 1);
            let cj = cur.ins().icmp_imm(IntCC::UnsignedLessThan, j1, 3);
            cur.ins().brif(cj, inner, &[j1.into()], post, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(post);
            let _d = if crossing {
                cur.ins().iadd(b, j1)
            } else {
                cur.ins().iadd(j1, j1)
            };
            cur.ins().jump(latch, &[]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(latch);
            let iv1 = cur.ins().iadd_imm(iv, 1);
            cur.ins().jump(h, &[iv1.into()]);

            let mut cur = FuncCursor::new(&mut func).at_bottom(done);
            cur.ins().return_(&[]);

            let mut deref = FxHashMap::default();
            deref.insert(v0, (64, true));
            deref.insert(v1, (64, true));
            let na: FxHashSet<Value> = [v0, v1].into_iter().collect();
            let mut an = crate::pipeline::Analysis::default();
            run(
                &mut func,
                &mut an,
                &na,
                &FxHashSet::default(),
                &deref,
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                true,
                false,
            );
            let block_of = |func: &Function, v: Value| {
                func.layout
                    .inst_block(func.dfg.value_def(v).inst().unwrap())
                    .unwrap()
            };
            (block_of(&func, a) == b0, block_of(&func, b) == b0)
        };
        assert_eq!(
            build(false),
            (true, true),
            "upstream-only loads hoist free"
        );
        assert_eq!(
            build(true),
            (true, true),
            "under `=2` a `notrap` load live across the inner loop hoists \
             free too — the worst case under pressure is a reload per use, \
             the same cost the unhoisted load pays (`=1` keeps refusing)"
        );
    }

    /// A sheltered `noalias` root passed to a `nocap` call inside the loop
    /// does not escape (`provescapes` keeps it in `shel.live`), so the callee
    /// can still read and write `*v0` during the call. `promote` must NOT
    /// promote `(V(v0), off)` into an SSA register across that call (rayon
    /// `WalkTreePrefix` / `walk_tree_prefix_degree5`).
    #[test]
    fn sheltered_noalias_nocap_call_does_not_promote() {
        use cranelift_codegen::ir::{ExtFuncData, ExternalName};
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

        let mut csig = Signature::new(CallConv::Fast);
        csig.params.push(AbiParam::new(types::I64));
        let csig_ref = func.import_signature(csig);
        let callee = func.import_function(ExtFuncData {
            name: ExternalName::testcase("callee"),
            signature: csig_ref,
            colocated: false,
            patchable: false,
        });

        let b0 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let done = func.dfg.make_block();
        for b in [b0, h, done] {
            func.layout.append_block(b);
        }
        let v0 = func.dfg.append_block_param(b0, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let c0 = cur.ins().iconst(types::I64, 0);
        cur.ins().jump(h, &[c0.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(h);
        let iv = cur.func.dfg.append_block_param(h, types::I64);
        cur.ins()
            .store(MemFlagsData::new().with_notrap(), iv, v0, 0);
        let call_i = cur.ins().call(callee, &[v0]);
        let _x = cur
            .ins()
            .load(types::I64, MemFlagsData::new().with_notrap(), v0, 0);
        let iv1 = cur.ins().iadd_imm_s(iv, 1);
        let cond = cur.ins().icmp_imm_s(IntCC::UnsignedLessThan, iv1, 10);
        cur.ins().brif(cond, h, &[iv1.into()], done, &[]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(done);
        cur.ins().return_(&[]);

        let na: FxHashSet<Value> = [v0].into_iter().collect();
        let mut deref = FxHashMap::default();
        deref.insert(v0, (64, true));
        let mut nounwind = FxHashSet::default();
        nounwind.insert(callee);
        let mut nocap = FxHashMap::default();
        nocap.insert((call_i, 0u32), 0u64);

        let mut an = crate::pipeline::Analysis::default();
        run(
            &mut func,
            &mut an,
            &na,
            &FxHashSet::default(),
            &deref,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &nounwind,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &nocap,
            true,
            false,
        );
        let stores_in_loop = func
            .layout
            .block_insts(h)
            .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Store { .. }))
            .count();
        assert_eq!(
            stores_in_loop, 1,
            "store to sheltered noalias root passed to nocap call must stay in loop:\n{}",
            func.display()
        );
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("licm produced invalid IR: {e}\n{}", func.display());
        }
    }

    #[test]
    fn promote_respects_maxexits_cap() {
        use cranelift_codegen::ir::{StackSlotData, StackSlotKind};
        let build = || -> Function {
            let mut sig = Signature::new(CallConv::Fast);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            let ss = func.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            let entry = func.dfg.make_block();
            let h = func.dfg.make_block();
            let b1 = func.dfg.make_block();
            let b2 = func.dfg.make_block();
            let b3 = func.dfg.make_block();
            let b4 = func.dfg.make_block();
            let exit = func.dfg.make_block();
            for b in [entry, h, b1, b2, b3, b4, exit] {
                func.layout.append_block(b);
            }
            let n = func.dfg.append_block_param(entry, types::I64);
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let p0 = cur.ins().stack_addr(types::I64, ss, 0);
            cur.ins().store(MemFlagsData::new().with_notrap(), n, p0, 0);
            cur.ins().jump(h, &[n.into()]);

            let c = func.dfg.append_block_param(h, types::I64);
            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let p = cur.ins().stack_addr(types::I64, ss, 0);
            let v = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), p, 0);
            let nv = cur.ins().iadd_imm_s(v, 1);
            cur.ins().store(MemFlagsData::new().with_notrap(), nv, p, 0);
            let t0 = cur.ins().icmp_imm_u(IntCC::Equal, c, 0);
            cur.ins().brif(t0, exit, &[], b1, &[]);
            for (blk, nxt, k) in [(b1, b2, 1), (b2, b3, 2), (b3, b4, 3), (b4, h, 4)] {
                let mut cur = FuncCursor::new(&mut func).at_bottom(blk);
                let tk = cur.ins().icmp_imm_u(IntCC::Equal, c, k);
                if nxt == h {
                    let nc = cur.ins().iadd_imm_s(c, -1);
                    cur.ins().brif(tk, exit, &[], h, &[nc.into()]);
                } else {
                    cur.ins().brif(tk, exit, &[], nxt, &[]);
                }
            }
            let mut cur = FuncCursor::new(&mut func).at_bottom(exit);
            let pe = cur.ins().stack_addr(types::I64, ss, 0);
            let res = cur.ins().load(types::I64, MemFlagsData::new().with_notrap(), pe, 0);
            cur.ins().return_(&[res]);
            func
        };

        let child = "PLIRON_LICM_MAXEXITS_CHILD";
        if std::env::var_os(child).is_some() {
            let mut func = build();
            let h = func.layout.blocks().nth(1).unwrap();
            let mut an = crate::pipeline::Analysis::default();
            let nocap = FxHashMap::default();
            run(
                &mut func,
                &mut an,
                &FxHashSet::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &FxHashSet::default(),
                &FxHashMap::default(),
                &FxHashMap::default(),
                &pliron::cols::ColMap::default(),
                &FxHashMap::default(),
                &nocap,
                true,
                false,
            );
            let stores = func
                .layout
                .block_insts(h)
                .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Store { .. }))
                .count();
            println!("LOOP_STORES={stores}");
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let run_mode = |cap: &str| -> usize {
            let out = std::process::Command::new(&exe)
                .args(["--exact", "licm::tests::promote_respects_maxexits_cap", "--nocapture"])
                .env(child, "1")
                .env("PLIRON_LICM_PROMOTE_MAXEXITS", cap)
                .output()
                .unwrap();
            assert!(out.status.success(), "cap={cap}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|l| l.strip_prefix("LOOP_STORES="))
                .unwrap()
                .parse()
                .unwrap()
        };
        assert_eq!(run_mode("0"), 0, "cap=0 must promote the 5-exit loop");
        assert_eq!(run_mode("4"), 1, "cap=4 must decline the 5-exit loop");
    }
}
