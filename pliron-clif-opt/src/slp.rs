//! SLP-lite: pack lane-wise scalar inst trees whose results are stored to
//! adjacent addresses into vector ops — the `Vec4 {x, y, z, w}` shape that
//! glam-style code produces and LLVM SLP-vectorizes (`ldr q; fadd.4s; str q`).
//!
//! Seeds from N stores to `base + i*esz` (N = 8 or 16 bytes of lanes) whose
//! stored values are isomorphic insts; operands pack recursively if they are
//! adjacent loads, shared scalars (`splat`), equal constants, or recursively
//! isomorphic. Emits one vector store + vector tree at the position of the
//! first member store, with the scalar members removed.
//!
//! Ordering safety: no load/store/call/terminator may sit between the group's
//! first and last store, and no side-effecting inst may sit between the
//! earliest packed load and the emit point. Each stored lane value may only
//! be used by the group stores (otherwise the pack would need extractlanes).
//!
//! `PLIRON_SLP=0` disables it; `PLIRON_XPACK_DEBUG` logs conversions.
//!
//! xpack: pairs of isomorphic scalar insts — most often adjacent iterations
//! of an unrolled loop body — merge into one 2-lane vector op (`sqrtsd` ×2 →
//! `sqrtpd`). Operand columns pack like the store-seeded path (splat,
//! adjacent loads, isomorphic ops) plus a `splat`+`insertlane` gather leaf.
//! Lane results with uses the pack can't serve get an `extractlane`; uses
//! that sit *before* the merged op's emit point are sunk after it (pure
//! insts move freely, stores only across provably disjoint memory, and dead
//! overwritten stores drop out). `PLIRON_XPACK=0` disables this half.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{
    Block, BlockArg, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, StackSlot,
    Type, Value, ValueDef,
};
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

/// `v.index() -> insts that use v` (alias-resolved at build) over the
/// pipeline's shared `uses::Uses` CSR snapshot (`Analysis::uses`) — one
/// function walk serves every use-index consumer per IR version.
/// `dead` tombstones insts this pass removed since the snapshot, so
/// stale entries read as unused. `extra`/`covers`/`snap` extend the
/// snapshot incrementally across xpack applies: an apply only appends
/// new insts, drops dead ones, and re-aliases operands, so recording
/// the appended insts' uses plus a stale-resolution redirect keeps the
/// index live instead of paying a whole-function rebuild per pack.
struct Uses<'d> {
    shared: std::rc::Rc<crate::uses::Uses>,
    dead: &'d std::cell::RefCell<FxHashSet<Inst>>,
    /// Uses recorded on insts minted since `shared` was built (inst
    /// index >= `snap`), keyed by operand resolution at apply time.
    extra: FxHashMap<u32, Vec<Inst>>,
    /// `covers[q]` = resolutions whose recorded sites now resolve to
    /// `q`: an operand re-aliased after the snapshot left its uses
    /// under the old resolution. Chains are chased transitively by
    /// `iter`.
    covers: FxHashMap<u32, Vec<u32>>,
    /// `dfg.num_insts()` when `shared` was fetched — insts at or above
    /// this index postdate the snapshot.
    snap: usize,
}

impl Uses<'_> {
    /// Insts using `v`, in layout order, minus tombstoned members.
    /// `v` is a resolved value index; sites recorded under resolutions
    /// that later re-aliased to `v` are included via `covers`.
    fn iter(&self, v: usize) -> impl Iterator<Item = Inst> + '_ {
        let dead = self.dead.borrow();
        let mut out: Vec<Inst> = Vec::new();
        // Resolution classes covered by `v`, chased transitively: a
        // re-aliased operand's sites live under its snapshot class, and
        // that class can itself be covered by a later apply.
        let mut todo = vec![v as u32];
        let mut i = 0;
        while i < todo.len() {
            let s = todo[i];
            i += 1;
            out.extend(self.shared.sites_idx(s as usize).iter().map(|&(_, i)| i));
            if let Some(e) = self.extra.get(&s) {
                out.extend(e.iter().copied());
            }
            if let Some(cs) = self.covers.get(&s) {
                for &c in cs {
                    if !todo.contains(&c) {
                        todo.push(c);
                    }
                }
            }
        }
        out.retain(|i| !dead.contains(i));
        out.into_iter()
    }

    /// Tombstone `i` — it stays in the snapshot but reads as unused.
    fn remove(&self, i: Inst) {
        self.dead.borrow_mut().insert(i);
    }

    /// Fold one apply's edits into the index: uses on insts minted
    /// since `snap`, plus `(old_res, new_res)` redirect entries for
    /// operands that re-aliased (`old_res` resolved before the apply,
    /// so its snapshot class joins `new_res`'s coverage).
    fn note_apply(&mut self, func: &Function, re_alias: &[(u32, u32)]) {
        let n = func.dfg.num_insts();
        for i in self.snap..n {
            let i = Inst::from_u32(i as u32);
            if func.layout.inst_block(i).is_none() {
                continue;
            }
            for v in func.dfg.inst_values(i) {
                let k = func.dfg.resolve_aliases(v).index() as u32;
                self.extra.entry(k).or_default().push(i);
            }
        }
        self.snap = n;
        for &(old, new) in re_alias {
            if old == new {
                continue;
            }
            self.covers.entry(new).or_default().push(old);
        }
    }
}

/// Max recursion depth when packing operand trees.
const MAX_DEPTH: usize = 16;

/// `PLIRON_SLP_WIDEN2` (default on since 2026-12-26, `=0` off): pack 32-byte
/// (2-vector) contiguous store groups (`16x i16`, `8x i32`, `4x i64`) whose
/// operand trees widen a 128-bit narrow vector (`uextend`/`sextend` from
/// `i8x16`/`i16x8`/`i32x4`, including `popcnt.i8x16`) into one narrow vector
/// tree + `uwiden_low`/`uwiden_high` (or `swiden_*`) feeding two 128-bit
/// vector stores.
fn slp_widen2_on() -> bool {
    pliron_cfg::env_is("PLIRON_SLP_WIDEN2", "1")
}

/// `PLIRON_SLP_FPROMOTE` (opt-in): pack 4 adjacent `fpromote.f32(load.f16)`
/// lanes into `load.f16x4` + `fvpromote_f16.f32x4` (`fcvtl.4s, .4h` on
/// AArch64 NEON). Targets mixed-precision `f16 -> f32` matmul inner loops
/// (`matmul_entry_lhs_f16`).
fn slp_fpromote_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SLP_FPROMOTE", "1"));
    *ON
}

/// `PLIRON_SLP_W256` (opt-in): allow store-seeded SLP to emit native 256-bit
/// `f32x8` trees (`load`/`splat`/`vconst`/`fadd`/`fsub`/`fmul`/`fdiv`/`fma`/
/// `store`) on x86-64 targets with `X64_WIDE_VECTOR_BITS >= 256` (AVX2).
/// Targets `matmul_entry_lhs_f32` (`4× fma.f32x4` -> `2× fma.f32x8`).
fn slp_w256_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SLP_W256", "1"));
    *ON
}

/// Shift opcodes whose vector form takes `(vec, scalar_shift_amt)`.
fn is_shift(op: Opcode) -> bool {
    matches!(op, Opcode::Ishl | Opcode::Ushr | Opcode::Sshr)
}

/// Lane-wise opcodes that map to a vector form of the same opcode.
pub(crate) fn vecable(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Fadd
            | Opcode::Fsub
            | Opcode::Fmul
            | Opcode::Fdiv
            | Opcode::Fmin
            | Opcode::Fmax
            | Opcode::Fma
            | Opcode::Iadd
            | Opcode::Isub
            | Opcode::Imul
            | Opcode::Band
            | Opcode::Bor
            | Opcode::Bxor
            | Opcode::Umin
            | Opcode::Umax
            | Opcode::Smin
            | Opcode::Smax
            | Opcode::Fneg
            | Opcode::Fabs
            | Opcode::Ineg
            | Opcode::Bnot
            | Opcode::Sqrt
    )
}

/// Instructions that can observe or mutate memory / have other side effects
/// and therefore cannot be crossed by a merged access.
fn side_effecting(func: &Function, i: Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    op.is_terminator()
        || op.is_call()
        || op.is_branch()
        || op.can_load()
        || op.can_store()
        || op.other_side_effects()
        || op.can_trap()
}

/// Instructions that can write memory or have unobservable-ordering effects:
/// a merged vector load cannot be moved across them.
fn writer(func: &Function, i: Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    op.is_terminator() || op.is_call() || op.can_store() || op.other_side_effects() || op.can_trap()
}

/// A packable operand column: how to produce the vector for N lane values.
enum Pack {
    /// All lanes share one scalar value.
    Splat(Value),
    /// All lanes are compile-time constants packed into one `vconst` literal.
    VConst(Vec<u8>),
    /// Scalar shift amount shared across all lanes (arg 1 of `Ishl`/`Ushr`/`Sshr`).
    Scalar(Value),
    /// Constant scalar shift amount (re-materialized at emit point).
    ConstScalar(Type, i64),
    /// Lanes are adjacent `load`s from `base + off + i*esz`.
    Load {
        base: Value,
        off: i64,
        flags: MemFlagsData,
    },
    /// 8 stride-4 unsigned byte loads zero-extended to `i16x8` (e.g. RGBA
    /// channel deinterleave `uextend.i16(load.i8 base + pixel_off + 4*k + chan)`):
    /// emitted as 2× `load.i32x4` + optional `ushr` + `band 0xff` + `snarrow`.
    /// When `load_at` is `Some(at)`, the two vector loads are anchored at `at`
    /// (the original scalar loads' site) so intervening stores between the loads
    /// and the channel's stores don't block unpacking later channels (G/B/A).
    Stride4U8ToU16 {
        base: Value,
        off: i64,
        chan: u8,
        flags: MemFlagsData,
        load_at: Option<Inst>,
    },
    /// 8 adjacent f32 lanes converted exactly like Rust's scalar
    /// `as u16` sequence (`fcvt_to_uint_sat.i32`, clamp to `0..=0xffff`,
    /// `ireduce.i16`): emitted as two `f32x4` conversion halves and one
    /// unsigned narrow. This is the shape tiny-skia's scalar
    /// `f32x16::save_to_u16x16` produces.
    FcvtU32x4ToU16x8 {
        base: Value,
        off: i64,
        flags: MemFlagsData,
    },
    /// 8 lanes selecting one byte of independent scalar `i32` pixel words
    /// and zero-extending it to `u16`: gather the words into two `i32x4`s
    /// once, then shift/mask/narrow in vector form. This is the join-block
    /// form of tiny-skia's RGBA tail unpack, where the words are block params
    /// and the memory-only stride-4 pack cannot see their provenance.
    U32ByteToU16x8 { vals: Vec<Value>, chan: u8 },
    /// `PLIRON_SLP_BYTES`: 4 `f32` lanes, lane `k` the unsigned conversion of
    /// byte `k` of one `i32` word (an RGBA pixel loaded whole, its channels
    /// taken apart by shifts, masks and truncations): `scalar_to_vector`,
    /// two `uwiden_low`s and one vector `fcvt_from_uint`.
    WordBytesF32 { word: Value },
    /// `PLIRON_SLP_FPROMOTE`: 4 adjacent `fpromote.f32(load.f16)` lanes emitted
    /// as `load.f16x4` + `fvpromote_f16.f32x4` (`fcvtl.4s, .4h`).
    FpromoteF16 {
        base: Value,
        off: i64,
        flags: MemFlagsData,
    },
    /// Lanes are isomorphic insts of `op`. `row` indexes the xpack member
    /// table so extracts can find each pair's emitted vector.
    Op {
        op: Opcode,
        args: Vec<Pack>,
        row: usize,
    },
    /// Unrelated scalars joined by `splat` + `insertlane` (xpack only).
    Gather(Vec<Value>),
    /// Reuse the vector emitted for an identical earlier column (xpack
    /// only); the index is the `row` of that column's `Op` node.
    Dup(usize),
    /// Column values are `extractlane(v, 0)`/`extractlane(v, 1)` of one
    /// earlier vector — reuse `v` directly so sequential packs fuse instead
    /// of round-tripping through scalars (xpack only).
    Vec(Value),
    /// A pair of adjacent `store`s merged into one vector store; `data`
    /// packs the two stored scalars. Pack-root only (xpack only).
    Store2 {
        data: Box<Pack>,
        base: Value,
        off: i64,
        flags: MemFlagsData,
    },
    /// `PLIRON_SLP_ACC_SEL`: reference to the loop-carried vector accumulator
    /// header param `pv` (matches `[p_0, ..., p_{N-1}]` in `acc_plan`).
    AccParam,
    /// `PLIRON_SLP_ACC_SEL`: `select(cond, t, f)` -> `bitselect(cond_mask, t, f)`.
    /// `cond` produces a lane-width integer mask (`vt.as_int()`).
    Select {
        cond: Box<Pack>,
        t: Box<Pack>,
        f: Box<Pack>,
    },
    /// `PLIRON_SLP_ACC_SEL`: same-width lane-wise `bitcast` (`f64<->i64`, `f32<->i32`).
    Bitcast {
        src_vt: Type,
        flags: MemFlagsData,
        inner: Box<Pack>,
    },
    /// `PLIRON_SLP_ACC_SEL`: integer lane compare producing a mask of type `vt`.
    Icmp {
        cond: cranelift_codegen::ir::condcodes::IntCC,
        op_vt: Type,
        a: Box<Pack>,
        b: Box<Pack>,
    },
    /// `PLIRON_SLP_ACC_SEL`: floating-point lane compare producing a mask of type `vt`.
    Fcmp {
        cond: cranelift_codegen::ir::condcodes::FloatCC,
        op_vt: Type,
        a: Box<Pack>,
        b: Box<Pack>,
    },
    /// `PLIRON_SLP_ACC_SEL`: extend one scalar `val` (`uextend`/`sextend`) to
    /// `vt.lane_type()` and splat across all lanes.
    ExtSplat {
        val: Value,
        signed: bool,
    },
    /// `PLIRON_SLP_ACC_SEL`: memoized DAG node definition (emitted once, reused via `Ref`).
    Def(usize, Box<Pack>),
    /// `PLIRON_SLP_ACC_SEL`: reuse of an earlier `Def(id, ..)` in emission order.
    Ref(usize),
}

/// Sentinel for insts outside the scanned block.
const NO_POS: usize = usize::MAX;

/// Dense inst → index-in-block map for the current scan, reused across
/// blocks via a generation tag: `load` costs O(block insts) instead of
/// re-growing a `SecondaryMap` to the function's whole inst space per
/// block — that was O(blocks × num_insts) traffic on megafunctions.
/// Queried inside `col`/`sinkable` hot loops where a hash map costs
/// ~10x an array index.
struct PosMap {
    /// `stamp[i] == cur` marks `val[i]` valid for the current scan.
    stamp: Vec<u32>,
    val: Vec<u32>,
    cur: u32,
}

/// Dense inst membership set for consumed insts — same generation
/// trick, scoped independently (xpack's `taken` outlives the per-round
/// `pos` reloads).
struct TakenMap {
    stamp: Vec<u32>,
    cur: u32,
}

impl PosMap {
    fn new(func: &Function) -> Self {
        let n = func.dfg.num_insts();
        Self {
            stamp: vec![0; n],
            val: vec![0; n],
            cur: 0,
        }
    }

    /// Fresh frame: `insts` are the current block's insts in layout
    /// order.
    fn load(&mut self, insts: &[Inst]) {
        self.cur = self.cur.wrapping_add(1);
        if self.cur == 0 {
            self.stamp.fill(0);
        }
        for (k, &i) in insts.iter().enumerate() {
            self.set(i, k);
        }
    }

    fn set(&mut self, i: Inst, k: usize) {
        let x = i.index();
        if x >= self.stamp.len() {
            self.stamp.resize(x + 1, 0);
            self.val.resize(x + 1, 0);
        }
        self.stamp[x] = self.cur;
        self.val[x] = k as u32;
    }

    fn get(&self, i: Inst) -> Option<usize> {
        let x = i.index();
        (self.stamp.get(x) == Some(&self.cur)).then(|| self.val[x] as usize)
    }
}

impl TakenMap {
    fn new(func: &Function) -> Self {
        Self {
            stamp: vec![0; func.dfg.num_insts()],
            cur: 0,
        }
    }

    /// Retire every marked inst.
    fn reset(&mut self) {
        self.cur = self.cur.wrapping_add(1);
        if self.cur == 0 {
            self.stamp.fill(0);
        }
    }

    fn is(&self, i: Inst) -> bool {
        self.stamp.get(i.index()) == Some(&self.cur)
    }

    fn set(&mut self, i: Inst) {
        let x = i.index();
        if x >= self.stamp.len() {
            self.stamp.resize(x + 1, 0);
        }
        self.stamp[x] = self.cur;
    }
}

fn pos_get(pos: &PosMap, i: Inst) -> Option<usize> {
    pos.get(i)
}

#[track_caller]
fn pos_at(pos: &PosMap, i: Inst) -> usize {
    let p = pos.get(i).unwrap_or(NO_POS);
    assert_ne!(p, NO_POS, "inst {i:?} is not in the scanned block");
    p
}

struct Ctx<'a> {
    func: &'a Function,
    domtree: &'a DominatorTree,
    /// Layout-order index of insts in the current block.
    pos: &'a PosMap,
    /// Insts of the current block in layout order.
    insts: &'a [Inst],
    block: Block,
    /// Emit point: position of the group's first member store.
    emit: usize,
    /// Earliest position among all packed loads (writer-span check).
    min_load: usize,
    /// Whole-function uses: `v -> set of using insts`.
    uses: &'a Uses<'a>,
    /// Members of the current store group (allowed inside the store span).
    members: FxHashSet<Inst>,
    /// Every packed load: `(inst, pos, linear address, elem bytes)` — the
    /// ordering check against member stores runs on these once `pack`
    /// has collected them. Loads anywhere in the block may join a pack
    /// now (the merged load is emitted at `emit` and moves earlier than
    /// loads that sat inside the store span), so their positions must be
    /// validated against the members they may overlap.
    tloads: Vec<(Inst, usize, Lin, i64)>,
    /// Every inst the pack consumed (loads and ops). The dead-tree
    /// check shrinks this set to insts whose uses stay inside
    /// `members ∪ dead` — those are the scalar lanes that stop being
    /// observable once the member stores go away.
    tree: FxHashSet<Inst>,
    /// Lazy `(param_src, isolated_roots)` + `noalias` for proving non-escaping
    /// stack slots disjoint from pointer parameters in `analyze`.
    na: &'a FxHashSet<Value>,
    ps_iso: &'a mut Option<(VMap<Value>, FxHashSet<crate::loadfwd::Root>)>,
    /// `PLIRON_SLP_WIDEN2`: lazily computed per-slot derived value sets for
    /// non-escaping stack slots (`Some(set)` = slot never escapes; `None` =
    /// slot may escape). Covers slots whose address flows through a loop-
    /// carried pointer param (like a flush loop reading `[u16; 16]`), which
    /// `loadfwd::isolated` treats conservatively.
    slot_derived: FxHashMap<StackSlot, Option<FxHashSet<Value>>>,
    /// `PLIRON_SLP_ACC_SEL`: loop-carried accumulator params `[p_0, ..., p_{N-1}]`
    /// matched only as `Pack::AccParam` (never captured as scalar leaves).
    acc_params: Option<&'a [Value]>,
    /// True when 64-bit vector `icmp` is cheap (AArch64 or x86-64 with SSE4.2+).
    cmp64: bool,
    /// True when `fpromote.f32(load.f16)` vectorization (`fvpromote_f16`) is allowed.
    allow_fpromote_f16: bool,
    /// `PLIRON_SLP_W256`: true when building a native 256-bit `f32x8` tree on AVX2 x86-64.
    w256_f32: bool,
    /// Set when `Pack::AccParam` matched at least once while packing.
    used_acc_param: bool,
    /// Linear DAG memo `(column_vals, vt, id)` for `acc_sel` so shared loads /
    /// bitcasts / ops pack and emit once.
    memo: Option<Vec<(SmallVec<[Value; 4]>, Type, usize)>>,
}

impl Ctx<'_> {
    /// `v` is defined by an inst in this block; returns `(inst, pos)`.
    /// Position anywhere in the block qualifies — pure ops re-emit at
    /// `emit` and loads are covered by the member-store ordering check —
    /// unlike the old `pos < emit` rule that only matched straight-line
    /// `load; op; store` sequences.
    fn inst_in_block(&self, v: Value) -> Option<(Inst, usize)> {
        let ValueDef::Result(inst, 0) = self.func.dfg.try_resolved_value_def(v)? else {
            return None;
        };
        pos_get(self.pos, inst).map(|p| (inst, p))
    }

    /// `v` is available at instruction position `at` in `self.block`.
    fn avail_at(&self, v: Value, at: usize) -> bool {
        if self.acc_params.is_some_and(|ps| ps.contains(&v)) {
            return false;
        }
        // PLIRON: pending candidates can outlive insts the scan itself
        // deleted — a tombstoned def is simply unavailable.
        let Some(def) = self.func.dfg.try_value_def(v) else {
            return false;
        };
        match def {
            ValueDef::Param(b, _) => self.domtree.block_dominates(b, self.block),
            ValueDef::Result(inst, _) => match self.func.layout.inst_block(inst) {
                None => false,
                Some(b) if b == self.block => pos_get(self.pos, inst).is_some_and(|p| p < at),
                Some(_) => self
                    .domtree
                    .try_dominates(inst, self.insts[at], &self.func.layout),
            },
            ValueDef::Union(..) => false,
        }
    }

    /// `v` is available at the emit point.
    fn avail(&self, v: Value) -> bool {
        self.avail_at(v, self.emit)
    }

    /// Try to pack the N lane values of one operand position (or the
    /// top-level stored values).
    fn pack(&mut self, vals: &[Value], depth: usize) -> Option<Pack> {
        let max_depth = if self.acc_params.is_some() {
            32
        } else {
            MAX_DEPTH
        };
        if depth > max_depth {
            return None;
        }
        let vals: Vec<Value> = vals
            .iter()
            .map(|&v| self.func.dfg.resolve_aliases(v))
            .collect();
        if let Some(ps) = self.acc_params
            && vals.as_slice() == ps
        {
            self.used_acc_param = true;
            return Some(Pack::AccParam);
        }
        // All lanes identical → splat (any dominating scalar def); checked
        // ahead of `pack_vconst` so uniform `splat(const)` stays visible to
        // `splink` and avoids a `.rodata` literal load for `splat(0)`.
        if vals.iter().all(|&v| v == vals[0]) && self.avail(vals[0]) {
            return Some(Pack::Splat(vals[0]));
        }
        // All lanes compile-time constants → single `vconst` (handles separate
        // `iconst` defs per lane, non-dominating consts, and per-lane tables).
        if let Some(bytes) = pack_vconst_with(self.func, &vals, self.w256_f32) {
            return Some(Pack::VConst(bytes));
        }
        let vt_opt = {
            let t0 = self.func.dfg.value_type(vals[0]);
            (vals.iter().all(|&v| self.func.dfg.value_type(v) == t0))
                .then(|| t0.by(vals.len() as u32))
                .flatten()
        };
        if let (Some(memo), Some(vt)) = (&self.memo, vt_opt)
            && let Some(&(_, _, id)) = memo
                .iter()
                .find(|(k, t, _)| *t == vt && k.as_slice() == vals.as_slice())
        {
            return Some(Pack::Ref(id));
        }
        // Failed packs must not leak `tloads`/`tree`/`memo` entries — a stale
        // load would be treated as re-emitted when it isn't.
        let snap = (
            self.tloads.len(),
            self.tree.clone(),
            self.min_load,
            self.used_acc_param,
            self.memo.as_ref().map_or(0, Vec::len),
        );
        let reset = |s: &mut Self| {
            s.tloads.truncate(snap.0);
            s.tree = snap.1.clone();
            s.min_load = snap.2;
            s.used_acc_param = snap.3;
            if let Some(m) = s.memo.as_mut() {
                m.truncate(snap.4);
            }
        };
        let r = if self.w256_f32 {
            self.pack_loads(&vals).or_else(|| {
                reset(self);
                self.pack_ops(&vals, depth)
            })
        } else {
            self.pack_loads(&vals)
                .or_else(|| {
                    reset(self);
                    self.pack_stride4_u8_to_u16(&vals)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_u32byte_to_u16x8(&vals)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_fcvt_u32x4_to_u16x8(&vals)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_word_bytes_f32(&vals)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_fpromote_f16(&vals)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_bitcast(&vals, depth)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_select(&vals, depth)
                })
                .or_else(|| {
                    reset(self);
                    self.pack_ops(&vals, depth)
                })
        };
        if let Some(pk) = r {
            if let (Some(memo), Some(vt)) = (&mut self.memo, vt_opt)
                && memo.len() < 64
            {
                let id = memo.len();
                memo.push((SmallVec::from_slice(&vals), vt, id));
                return Some(Pack::Def(id, Box::new(pk)));
            }
            return Some(pk);
        }
        reset(self);
        // Gather arbitrary dominating scalars into a vector leaf when deeper
        // inside an arithmetic tree (e.g. stride-4 pixel channel extracts
        // feeding multi-op `u16x8` blending in `source_over_rgba`). Profitability
        // (`ops >= gathers * 3`) is checked in `analyze`.
        if depth >= 1
            && vals.len() <= 8
            && vals.iter().all(|&v| self.avail(v))
        {
            return Some(Pack::Gather(vals));
        }
        None
    }

    /// Validate that a direct `load` in a dominating block can be re-read
    /// as part of a merged vector load at the emission point. Requires:
    /// no writer after the load in its own block, no store/call/trap in
    /// intermediate dominator blocks, and a linear single-predecessor
    /// chain from the load block to the emission block (so no side path
    /// can interpose a store).
    fn cross_block_load_safe(&self, load_inst: Inst, load_block: Block) -> bool {
        // In the load's own block: no store/call may follow the load.
        // Terminators (jump/brif) are control flow, not memory writes.
        let mut seen_load = false;
        for i in self.func.layout.block_insts(load_block) {
            if i == load_inst {
                seen_load = true;
                continue;
            }
            if !seen_load {
                continue;
            }
            let op = self.func.dfg.insts[i].opcode();
            if op.is_call() || op.can_store() || op.other_side_effects() || op.can_trap() {
                return false;
            }
        }
        // Walk the idom chain from the emission block to the load block,
        // collecting intermediate blocks. They must be store/call/trap-free.
        let mut chain: Vec<Block> = Vec::new();
        let mut cur = self.domtree.idom(self.block);
        // `PLIRON_SLP_ACC`: a `notrap` load in between writes nothing (the
        // lanes of a bounds-checked pair are loaded block by block).
        let ntload = acc_on();
        while let Some(b) = cur {
            if b == load_block {
                break;
            }
            for i in self.func.layout.block_insts(b) {
                let op = self.func.dfg.insts[i].opcode();
                if ntload
                    && let InstructionData::Load { flags, .. } = self.func.dfg.insts[i]
                    && self.func.dfg.mem_flags[flags].notrap()
                    && !op.can_store()
                {
                    continue;
                }
                if op.is_call() || op.can_store() || op.other_side_effects() || op.can_trap() {
                    return false;
                }
            }
            chain.push(b);
            cur = self.domtree.idom(b);
        }
        if cur != Some(load_block) {
            return false;
        }
        // Linear chain check: the emission block and every intermediate
        // block must each have exactly one predecessor. This prevents a
        // side path from merging in a store the scalar loads didn't see.
        chain.push(self.block);
        let mut pred_counts: FxHashMap<Block, usize> = FxHashMap::default();
        for &b in &chain {
            pred_counts.insert(b, 0);
        }
        for scan_block in self.func.layout.blocks() {
            if let Some(term) = self.func.layout.last_inst(scan_block) {
                for bc in self.func.dfg.insts[term].branch_destination(
                    &self.func.dfg.jump_tables,
                    &self.func.dfg.exception_tables,
                ) {
                    if let Some(count) = pred_counts.get_mut(&bc.block(&self.func.dfg.value_lists)) {
                        *count += 1;
                    }
                }
            }
        }
        chain
            .iter()
            .all(|b| pred_counts.get(b).copied().unwrap_or(0) == 1)
    }

    /// Peel one lane value to an underlying `load` in this block: either a
    /// direct `load.T` or a little-endian subword extract `ireduce.T(load.W)`
    /// / `ireduce.T(ushr(load.W, iconst (8*k)))` produced by `loadfwd`
    /// narrowing a wider struct/array copy.
    ///
    /// When the lane is defined in a dominating block rather than the current
    /// one, only a direct `load.T` qualifies (no ireduce peeling), the path
    /// must pass `cross_block_load_safe`, and position 0 is used as a
    /// sentinel so the writer-span check covers the full emission block.
    fn load_lane(
        &self,
        v: Value,
    ) -> Option<(Inst, usize, Value, i64, MemFlagsData, Type, SmallVec<[Inst; 3]>)> {
        if self.inst_in_block(v).is_none() {
            return self.load_lane_cross(v);
        }
        let (inst, ipos) = self.inst_in_block(v)?;
        let ty = self.func.dfg.value_type(v);
        if let InstructionData::Load {
            opcode: Opcode::Load,
            arg,
            offset,
            flags: f,
        } = self.func.dfg.insts[inst]
        {
            let fl = self.func.dfg.mem_flags[f];
            if !fl.notrap() {
                return None;
            }
            let mut extra = SmallVec::new();
            extra.push(inst);
            return Some((inst, ipos, arg, i64::from(offset), fl, ty, extra));
        }
        // Subword extract from a wider integer load: `ireduce(load)` or
        // `ireduce(ushr(load, iconst (8*k)))`.
        if let InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg: red_arg,
        } = self.func.dfg.insts[inst]
        {
            let mut extra = SmallVec::new();
            extra.push(inst);
            let mut cur = self.func.dfg.resolve_aliases(red_arg);
            let mut byte_shift = 0i64;
            if let Some((sh_inst, _)) = self.inst_in_block(cur)
                && let InstructionData::Binary {
                    opcode: Opcode::Ushr,
                    args: [src, amt],
                } = self.func.dfg.insts[sh_inst]
            {
                let k = iconst_val(self.func, amt)?;
                if k < 0 || k % 8 != 0 {
                    return None;
                }
                byte_shift = k / 8;
                extra.push(sh_inst);
                cur = self.func.dfg.resolve_aliases(src);
            }
            let (ld_inst, ld_pos) = self.inst_in_block(cur)?;
            let InstructionData::Load {
                opcode: Opcode::Load,
                arg,
                offset,
                flags: f,
            } = self.func.dfg.insts[ld_inst]
            else {
                return None;
            };
            let fl = self.func.dfg.mem_flags[f];
            if !fl.notrap()
                || fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big)
            {
                return None;
            }
            let wty = self.func.dfg.value_type(cur);
            if !wty.is_int()
                || wty.is_vector()
                || byte_shift + i64::from(ty.bytes()) > i64::from(wty.bytes())
            {
                return None;
            }
            extra.push(ld_inst);
            return Some((
                ld_inst,
                ld_pos,
                arg,
                i64::from(offset) + byte_shift,
                fl,
                ty,
                extra,
            ));
        }
        None
    }

    /// Cross-block fallback for `load_lane`: the lane value is a direct
    /// `load.T` in a dominating block. Position 0 is a sentinel making the
    /// writer-span check cover the full emission block.
    fn load_lane_cross(
        &self,
        v: Value,
    ) -> Option<(Inst, usize, Value, i64, MemFlagsData, Type, SmallVec<[Inst; 3]>)> {
        let def = self.func.dfg.try_resolved_value_def(v)?;
        let ValueDef::Result(inst, 0) = def else {
            return None;
        };
        let load_block = self.func.layout.inst_block(inst)?;
        if load_block == self.block {
            return None; // same-block path already failed
        }
        if !self.domtree.block_dominates(load_block, self.block) {
            return None;
        }
        let ty = self.func.dfg.value_type(v);
        if let InstructionData::Load {
            opcode: Opcode::Load,
            arg,
            offset,
            flags: f,
        } = self.func.dfg.insts[inst]
        {
            let fl = self.func.dfg.mem_flags[f];
            if !fl.notrap() {
                return None;
            }
            if !self.cross_block_load_safe(inst, load_block) {
                return None;
            }
            let mut extra = SmallVec::new();
            extra.push(inst);
            // Position 0: the load is in a dominating block, logically
            // before every emission-block instruction.
            return Some((inst, 0, arg, i64::from(offset), fl, ty, extra));
        }
        None
    }

    /// All lanes are `load` insts (or subword extracts from wide loads) of
    /// the same element type/flags at consecutive addresses `lin + i*esz`
    /// in one block. Lane 0's raw address value plus its own immediate
    /// becomes the merged access — the linear constant is already baked into it.
    fn pack_loads(&mut self, vals: &[Value]) -> Option<Pack> {
        let n = vals.len();
        let mut first = None;
        let mut esz = 0i64;
        let mut flags = None;
        for (i, &v) in vals.iter().enumerate() {
            let (inst, ipos, arg, imm_off, fl, ty, extra) = self.load_lane(v)?;
            let e = i64::from(ty.bytes());
            match (esz, flags) {
                (0, None) => {
                    esz = e;
                    flags = Some(fl);
                }
                _ if esz == e && flags == Some(fl) => {}
                _ => return None,
            }
            let (key, koff) = lin(self.func, arg)?;
            let off = koff + imm_off;
            match first {
                None => first = Some((arg, imm_off, key.clone(), off)),
                Some((_, _, ref k0, o0)) if *k0 == key && off == o0 + i as i64 * esz => {}
                _ => return None,
            }
            self.tloads.push((inst, ipos, (key, off), e));
            self.tree.extend(extra);
            self.min_load = self.min_load.min(ipos);
        }
        // The merged vector access must be 8 or 16 bytes (or 32 bytes for `f32x8` under `PLIRON_SLP_W256`).
        let bytes = esz * n as i64;
        if bytes != 8 && bytes != 16 && !(self.w256_f32 && bytes == 32 && esz == 4) {
            return None;
        }
        let (arg, imm, _, _) = first?;
        i32::try_from(imm).ok()?;
        // Lane 0's address value is re-emitted at `emit`.
        if !self.avail(arg) {
            return None;
        }
        Some(Pack::Load {
            base: arg,
            off: imm,
            flags: flags?,
        })
    }

    /// Peel one `i16` lane value to an underlying unsigned 8-bit load in this
    /// block: `uload8.i16`, `uextend.i16(load_lane -> i8)`, or
    /// `ireduce.i16(band(ushr(load.i32/i64, 8*k), 0xff))` / `ireduce.i16(ushr(load.i32, 24))`.
    fn u8_to_u16_load_lane(
        &self,
        v: Value,
    ) -> Option<(Inst, usize, Value, i64, MemFlagsData, SmallVec<[Inst; 4]>)> {
        if self.func.dfg.value_type(v) != cranelift_codegen::ir::types::I16 {
            return None;
        }
        // Same-block fast path; cross-block fallback for loads in
        // dominating blocks (jumpthread/unroll split pixel loads from
        // the channel-pack emission block, e.g. tiny-skia load_8888).
        let (inst, ipos) = match self.inst_in_block(v) {
            Some(r) => r,
            None => {
                let ValueDef::Result(oi, 0) = self.func.dfg.try_resolved_value_def(v)? else {
                    return None;
                };
                let ob = self.func.layout.inst_block(oi)?;
                if ob == self.block || !self.domtree.block_dominates(ob, self.block) {
                    return None;
                }
                // The outer inst (uextend/ireduce chain or uload8) must
                // itself be a load or pure-unop chain rooted at a load
                // that passes cross_block_load_safe. Use position 0 as
                // sentinel so the writer-span check covers the full
                // emission block, matching load_lane_cross.
                if !self.cross_block_load_safe(oi, ob) {
                    return None;
                }
                (oi, 0)
            }
        };
        match self.func.dfg.insts[inst] {
            InstructionData::Load {
                opcode: Opcode::Uload8,
                arg,
                offset,
                flags: f,
            } => {
                let fl = self.func.dfg.mem_flags[f];
                if !fl.notrap()
                    || fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big)
                {
                    return None;
                }
                let mut extra = SmallVec::new();
                extra.push(inst);
                Some((inst, ipos, arg, i64::from(offset), fl, extra))
            }
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } => {
                let (ld, lpos, base, imm, fl, ty, ld_extra) = self.load_lane(arg)?;
                if ty != cranelift_codegen::ir::types::I8
                    || fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big)
                {
                    return None;
                }
                let mut extra = SmallVec::new();
                extra.push(inst);
                extra.extend(ld_extra);
                Some((ld, lpos, base, imm, fl, extra))
            }
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } => {
                let mut extra = SmallVec::new();
                extra.push(inst);
                let cur0 = self.func.dfg.resolve_aliases(arg);
                // The lowering's zero-extension of a byte usually reaches
                // i32/i64 first (`uload8.i32`), with the final reduction to
                // the u16 lane here. Treat that as the same byte load as the
                // direct `uload8.i16` form above.
                if let Some((ld, lpos)) = self.inst_in_block(cur0)
                    && let InstructionData::Load {
                        opcode: Opcode::Uload8,
                        arg: base,
                        offset,
                        flags: f,
                    } = self.func.dfg.insts[ld]
                {
                    let fl = self.func.dfg.mem_flags[f];
                    if !fl.notrap()
                        || fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big)
                    {
                        return None;
                    }
                    extra.push(ld);
                    return Some((ld, lpos, base, i64::from(offset), fl, extra));
                }
                let mut cur = cur0;
                let mut masked = false;
                if let Some((bi, _)) = self.inst_in_block(cur)
                    && let InstructionData::Binary {
                        opcode: Opcode::Band,
                        args: [a, b],
                    } = self.func.dfg.insts[bi]
                {
                    if iconst_val(self.func, b) == Some(0xff) {
                        cur = self.func.dfg.resolve_aliases(a);
                        masked = true;
                        extra.push(bi);
                    } else if iconst_val(self.func, a) == Some(0xff) {
                        cur = self.func.dfg.resolve_aliases(b);
                        masked = true;
                        extra.push(bi);
                    }
                }
                let mut byte_shift = 0i64;
                if let Some((si, _)) = self.inst_in_block(cur)
                    && let InstructionData::Binary {
                        opcode: Opcode::Ushr,
                        args: [src, amt],
                    } = self.func.dfg.insts[si]
                {
                    let k = iconst_val(self.func, amt)?;
                    if k < 0 || k % 8 != 0 {
                        return None;
                    }
                    byte_shift = k / 8;
                    extra.push(si);
                    cur = self.func.dfg.resolve_aliases(src);
                }
                let (ld, lpos) = self.inst_in_block(cur)?;
                let InstructionData::Load {
                    opcode: Opcode::Load,
                    arg: base,
                    offset,
                    flags: f,
                } = self.func.dfg.insts[ld]
                else {
                    return None;
                };
                let fl = self.func.dfg.mem_flags[f];
                let wty = self.func.dfg.value_type(cur);
                if !fl.notrap()
                    || fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big)
                    || !wty.is_int()
                    || wty.is_vector()
                    || byte_shift >= i64::from(wty.bytes())
                {
                    return None;
                }
                // Without an explicit `& 0xff`, only shifting out all upper
                // bytes (e.g. `ushr(load.i32, 24)`) guarantees a single byte.
                if !masked && byte_shift + 1 != i64::from(wty.bytes()) {
                    return None;
                }
                extra.push(ld);
                Some((ld, lpos, base, i64::from(offset) + byte_shift, fl, extra))
            }
            _ => None,
        }
    }

    /// True if reading `[lo_off, lo_off + 32)` at linear key `key` is provably
    /// in-bounds without faulting: either inside a sized stack slot, or both
    /// boundary bytes `lo_off` and `lo_off + 31` are accessed by `notrap` loads
    /// on the same linear key in this block (e.g. 4-channel RGBA unpacking).
    fn range32_in_bounds(&self, key: &[(LinBase, i64)], lo_off: i64) -> bool {
        if let Some(ss) = lin_slot_exact(self.func, key)
            && lo_off >= 0
            && lo_off
                .checked_add(32)
                .is_some_and(|hi| hi <= i64::from(self.func.sized_stack_slots[ss].size))
        {
            return true;
        }
        let mut covers_lo = false;
        let mut covers_hi = false;
        let hi_byte = match lo_off.checked_add(31) {
            Some(h) => h,
            None => return false,
        };
        for &i in self.insts {
            let (arg, offset, fl, sz) = match self.func.dfg.insts[i] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    offset,
                    flags,
                } => {
                    let sz = i64::from(
                        self.func
                            .dfg
                            .value_type(self.func.dfg.inst_results(i)[0])
                            .bytes(),
                    );
                    (arg, offset, self.func.dfg.mem_flags[flags], sz)
                }
                InstructionData::Load {
                    opcode: Opcode::Uload8 | Opcode::Sload8,
                    arg,
                    offset,
                    flags,
                } => (arg, offset, self.func.dfg.mem_flags[flags], 1),
                InstructionData::Load {
                    opcode: Opcode::Uload16 | Opcode::Sload16,
                    arg,
                    offset,
                    flags,
                } => (arg, offset, self.func.dfg.mem_flags[flags], 2),
                InstructionData::Load {
                    opcode: Opcode::Uload32 | Opcode::Sload32,
                    arg,
                    offset,
                    flags,
                } => (arg, offset, self.func.dfg.mem_flags[flags], 4),
                _ => continue,
            };
            if !fl.notrap() {
                continue;
            }
            let Some((k, ko)) = lin(self.func, arg) else {
                continue;
            };
            if k.as_slice() != key {
                continue;
            }
            let o = ko + i64::from(offset);
            if o <= lo_off && lo_off < o + sz {
                covers_lo = true;
            }
            if o <= hi_byte && hi_byte < o + sz {
                covers_hi = true;
            }
            if covers_lo && covers_hi {
                return true;
            }
        }
        false
    }

    /// Peel one `u16` lane that selects byte `chan` from a scalar `i32`
    /// word: `uextend.i16(ireduce.i8(ushr? word, 8*chan))`. Unlike
    /// `u8_to_u16_load_lane`, the word need not be a load; this handles
    /// memcpy/copy-control-flow join values. Returns the word and the pure
    /// scalar insts consumed by the lane.
    fn u32_byte_to_u16_lane(&self, v: Value) -> Option<(Value, u8, SmallVec<[Inst; 4]>)> {
        use cranelift_codegen::ir::types;
        if self.func.dfg.value_type(v) != types::I16 {
            return None;
        }
        let (ext, _) = self.inst_in_block(v)?;
        let InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg: redv,
        } = self.func.dfg.insts[ext]
        else {
            return None;
        };
        if self.func.dfg.value_type(redv) != types::I8 {
            return None;
        }
        let (red, _) = self.inst_in_block(redv)?;
        let InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg: cur0,
        } = self.func.dfg.insts[red]
        else {
            return None;
        };
        let mut extra = SmallVec::new();
        extra.push(ext);
        extra.push(red);
        let mut cur = self.func.dfg.resolve_aliases(cur0);
        let mut chan = 0u8;
        if let Some((shi, _)) = self.inst_in_block(cur)
            && let InstructionData::Binary {
                opcode: Opcode::Ushr,
                args: [src, amt],
            } = self.func.dfg.insts[shi]
        {
            let k = iconst_val(self.func, amt)?;
            if k < 0 || k % 8 != 0 {
                return None;
            }
            let byte = k / 8;
            if byte > 3 {
                return None;
            }
            chan = byte as u8;
            extra.push(shi);
            cur = self.func.dfg.resolve_aliases(src);
        }
        if self.func.dfg.value_type(cur) != types::I32 || !self.avail(cur) {
            return None;
        }
        Some((cur, chan, extra))
    }

    /// Pack 8 independent scalar pixel words selecting the same byte channel.
    /// The shared gathered pixel vectors are CSEd across the four RGBA
    /// channel packs, while each channel pays only shift/mask/narrow.
    fn pack_u32byte_to_u16x8(&mut self, vals: &[Value]) -> Option<Pack> {
        if vals.len() != 8 {
            return None;
        }
        let mut chan = None;
        let mut pixels = Vec::with_capacity(8);
        for &v in vals {
            let (pixel, c, extra) = self.u32_byte_to_u16_lane(v)?;
            match chan {
                None => chan = Some(c),
                Some(c0) if c0 == c => {}
                _ => return None,
            }
            pixels.push(pixel);
            self.tree.extend(extra);
        }
        Some(Pack::U32ByteToU16x8 {
            vals: pixels,
            chan: chan?,
        })
    }

    /// Peel one `i16` lane of Rust's scalar float-to-`u16` conversion
    /// sequence down to its underlying `f32` load:
    /// `ireduce.i16(umin(umax(fcvt_to_uint_sat.i32(load.f32), 0), 0xffff))`.
    /// Returns the same load tuple shape as `load_lane`, plus every consumed
    /// scalar inst in `extra` so the dead-tree check can remove them.
    /// Byte `b` of `v`, followed through `ireduce`, `uextend`, shifts by
    /// whole bytes, and `band`/`bor` with constants whose byte `b` is all
    /// ones or zero: `Some(None)` a known zero byte, `Some(Some((w, k)))`
    /// byte `k` of the leaf `w`.
    fn byte_src(&self, v: Value, b: u32, depth: usize) -> Option<Option<(Value, u32)>> {
        let budget = std::cell::Cell::new(64u32);
        self.byte_src_in(v, b, depth, &budget)
    }

    fn byte_src_in(
        &self,
        v: Value,
        b: u32,
        depth: usize,
        budget: &std::cell::Cell<u32>,
    ) -> Option<Option<(Value, u32)>> {
        let v = self.func.dfg.resolve_aliases(v);
        let ty = self.func.dfg.value_type(v);
        if !ty.is_int() || ty.is_vector() || b >= ty.bytes() {
            return Some(None);
        }
        let leaf = Some(Some((v, b)));
        if depth > 24 || budget.get() == 0 {
            return leaf;
        }
        budget.set(budget.get() - 1);
        let Some(ValueDef::Result(i, 0)) = self.func.dfg.try_value_def(v) else {
            return leaf;
        };
        match self.func.dfg.insts[i] {
            InstructionData::Unary { opcode: Opcode::Ireduce, arg } => self.byte_src_in(arg, b, depth + 1, budget),
            InstructionData::Unary { opcode: Opcode::Uextend, arg } => {
                if b >= self.func.dfg.value_type(arg).bytes() {
                    Some(None)
                } else {
                    self.byte_src_in(arg, b, depth + 1, budget)
                }
            }
            InstructionData::Binary { opcode: op @ (Opcode::Ushr | Opcode::Ishl), args: [x, k] } => {
                let k = iconst_val(self.func, k)?;
                if k < 0 || k % 8 != 0 || k >= i64::from(ty.bits()) {
                    return leaf;
                }
                let m = (k / 8) as u32;
                if op == Opcode::Ushr {
                    if b + m >= ty.bytes() { Some(None) } else { self.byte_src_in(x, b + m, depth + 1, budget) }
                } else if b < m {
                    Some(None)
                } else {
                    self.byte_src_in(x, b - m, depth + 1, budget)
                }
            }
            InstructionData::Binary { opcode: op @ (Opcode::Band | Opcode::Bor), args: [x, y] } => {
                let (x, c) = if let Some(c) = const_int(self.func, y, 4) {
                    (x, Some(c))
                } else if let Some(c) = const_int(self.func, x, 4) {
                    (y, Some(c))
                } else {
                    (x, None)
                };
                match (op, c) {
                    (Opcode::Band, Some(c)) => match (c >> (8 * b)) & 0xff {
                        0xff => self.byte_src_in(x, b, depth + 1, budget),
                        0 => Some(None),
                        _ => leaf,
                    },
                    (Opcode::Bor, Some(c)) => match (c >> (8 * b)) & 0xff {
                        0 => self.byte_src_in(x, b, depth + 1, budget),
                        _ => leaf,
                    },
                    (Opcode::Bor, None) => {
                        let ys = self.func.dfg.inst_args(i)[1];
                        match (self.byte_src_in(x, b, depth + 1, budget)?, self.byte_src_in(ys, b, depth + 1, budget)?) {
                            (None, r) | (r, None) => Some(r),
                            _ => leaf,
                        }
                    }
                    _ => leaf,
                }
            }
            _ => leaf,
        }
    }

    /// `PLIRON_SLP_BYTES`: a column of `fcvt_from_uint.f32(x_k)` where
    /// `x_k` is byte `k` of one `i32` word (its other bytes known zero).
    fn pack_word_bytes_f32(&mut self, vals: &[Value]) -> Option<Pack> {
        use cranelift_codegen::ir::types;
        if !slp_bytes_on() || vals.len() != 4 {
            return None;
        }
        let mut word = None;
        let mut insts = SmallVec::<[Inst; 4]>::new();
        for (k, &v) in vals.iter().enumerate() {
            if self.func.dfg.value_type(v) != types::F32 {
                return None;
            }
            let (ci, _) = self.inst_in_block(v)?;
            let InstructionData::Unary { opcode: Opcode::FcvtFromUint, arg } = self.func.dfg.insts[ci] else {
                return None;
            };
            let aty = self.func.dfg.value_type(arg);
            if !aty.is_int() || aty.is_vector() || aty.bytes() > 4 {
                return None;
            }
            let Some((w, kb)) = self.byte_src(arg, 0, 0)? else { return None };
            if kb != k as u32 || self.func.dfg.value_type(w) != types::I32 {
                return None;
            }
            for b in 1..aty.bytes() {
                if self.byte_src(arg, b, 0)?.is_some() {
                    return None;
                }
            }
            match word {
                None => word = Some(w),
                Some(w0) if w0 == w => {}
                _ => return None,
            }
            insts.push(ci);
        }
        let word = word?;
        if !self.avail(word) {
            return None;
        }
        self.tree.extend(insts);
        Some(Pack::WordBytesF32 { word })
    }

    fn fcvt_u32_to_u16_lane(
        &self,
        v: Value,
    ) -> Option<(Inst, usize, Value, i64, MemFlagsData, SmallVec<[Inst; 8]>)> {
        use cranelift_codegen::ir::types;
        if self.func.dfg.value_type(v) != types::I16 {
            return None;
        }
        let (red, _) = self.inst_in_block(v)?;
        let InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg: minv,
        } = self.func.dfg.insts[red]
        else {
            return None;
        };
        let (mini, _) = self.inst_in_block(minv)?;
        let InstructionData::Binary {
            opcode: Opcode::Umin,
            args: [ma, mb],
        } = self.func.dfg.insts[mini]
        else {
            return None;
        };
        let maxv = if iconst_val(self.func, ma) == Some(0xffff) {
            mb
        } else if iconst_val(self.func, mb) == Some(0xffff) {
            ma
        } else {
            return None;
        };
        let (maxi, _) = self.inst_in_block(maxv)?;
        let InstructionData::Binary {
            opcode: Opcode::Umax,
            args: [za, zb],
        } = self.func.dfg.insts[maxi]
        else {
            return None;
        };
        let cvtv = if iconst_val(self.func, za) == Some(0) {
            zb
        } else if iconst_val(self.func, zb) == Some(0) {
            za
        } else {
            return None;
        };
        let (cvti, _) = self.inst_in_block(cvtv)?;
        let InstructionData::Unary {
            opcode: Opcode::FcvtToUintSat,
            arg: src,
        } = self.func.dfg.insts[cvti]
        else {
            return None;
        };
        if self.func.dfg.value_type(cvtv) != types::I32 {
            return None;
        }
        let (ld, lpos, base, imm, fl, ty, ld_extra) = self.load_lane(src)?;
        if ty != types::F32 {
            return None;
        }
        let mut extra = SmallVec::new();
        extra.push(red);
        extra.push(mini);
        extra.push(maxi);
        extra.push(cvti);
        extra.extend(ld_extra);
        Some((ld, lpos, base, imm, fl, extra))
    }

    /// Pack 8 adjacent `f32 -> u16` scalar conversions into two `f32x4`
    /// conversion halves and one unsigned narrow. This avoids the wide-vector
    /// type problem entirely: every emitted vector is 128 bits.
    fn pack_fcvt_u32x4_to_u16x8(&mut self, vals: &[Value]) -> Option<Pack> {
        if vals.len() != 8 {
            return None;
        }
        let mut first = None;
        let mut flags = None;
        for (i, &v) in vals.iter().enumerate() {
            let (inst, ipos, arg, imm_off, fl, extra) = self.fcvt_u32_to_u16_lane(v)?;
            match flags {
                None => flags = Some(fl),
                Some(f0) if f0 == fl => {}
                _ => return None,
            }
            let (key, koff) = lin(self.func, arg)?;
            let off = koff + imm_off;
            match first {
                None => first = Some((arg, imm_off, key.clone(), off)),
                Some((_, _, ref k0, o0)) if *k0 == key && off == o0 + i as i64 * 4 => {}
                _ => return None,
            }
            self.tloads.push((inst, ipos, (key, off), 4));
            self.tree.extend(extra);
            self.min_load = self.min_load.min(ipos);
        }
        let (arg, imm, _, _) = first?;
        i32::try_from(imm).ok()?;
        i32::try_from(imm.checked_add(16)?).ok()?;
        if !self.avail(arg) {
            return None;
        }
        Some(Pack::FcvtU32x4ToU16x8 {
            base: arg,
            off: imm,
            flags: flags?,
        })
    }

    /// `PLIRON_SLP_FPROMOTE`: pack 4 adjacent `fpromote.f32(load.f16)` lanes
    /// into a single `load.f16x4` + `fvpromote_f16.f32x4`.
    fn pack_fpromote_f16(&mut self, vals: &[Value]) -> Option<Pack> {
        use cranelift_codegen::ir::types;
        if !self.allow_fpromote_f16 || !slp_fpromote_on() || vals.len() != 4 {
            return None;
        }
        let mut fp_insts = SmallVec::<[Inst; 4]>::new();
        let mut args = SmallVec::<[Value; 4]>::new();
        for &v in vals {
            if self.func.dfg.value_type(v) != types::F32 {
                return None;
            }
            let (inst, _) = self.inst_in_block(v)?;
            let InstructionData::Unary {
                opcode: Opcode::Fpromote,
                arg,
            } = self.func.dfg.insts[inst]
            else {
                return None;
            };
            let arg = self.func.dfg.resolve_aliases(arg);
            if self.func.dfg.value_type(arg) != types::F16 {
                return None;
            }
            fp_insts.push(inst);
            args.push(arg);
        }
        let Some(Pack::Load { base, off, flags }) = self.pack_loads(&args) else {
            return None;
        };
        self.tree.extend(fp_insts);
        Some(Pack::FpromoteF16 { base, off, flags })
    }

    /// Find the highest-dominating `stack_addr` of `(ss, offset = 0)` with type
    /// `ptr_ty` available at `self.emit`, so separate `stack_addr` instructions
    /// for the same `StackSlot` (e.g. after `cparm`/`unroll`) share a single
    /// canonical base SSA `Value` across all RGBA channel packs.
    fn find_avail_stack_addr(&self, ss: StackSlot, ptr_ty: Type) -> Option<Value> {
        let mut chain: SmallVec<[Block; 8]> = SmallVec::new();
        let mut cur = self.domtree.idom(self.block);
        while let Some(b) = cur {
            chain.push(b);
            cur = self.domtree.idom(b);
        }
        for &b in chain.iter().rev() {
            for i in self.func.layout.block_insts(b) {
                if let InstructionData::StackAddr {
                    opcode: Opcode::StackAddr,
                    stack_slot,
                    offset,
                } = self.func.dfg.insts[i]
                    && stack_slot == ss
                    && i32::from(offset) == 0
                {
                    let res = self.func.dfg.first_result(i);
                    if self.func.dfg.value_type(res) == ptr_ty {
                        return Some(res);
                    }
                }
            }
        }
        for &i in &self.insts[..self.emit] {
            if let InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset,
            } = self.func.dfg.insts[i]
                && stack_slot == ss
                && i32::from(offset) == 0
            {
                let res = self.func.dfg.first_result(i);
                if self.func.dfg.value_type(res) == ptr_ty {
                    return Some(res);
                }
            }
        }
        None
    }

    /// Pack 8 stride-4 `u8 -> u16` loads from `base + pixel_off + 4*k + chan`
    /// into 2× `load.i32x4` + `ushr` + `band 0xff` + `snarrow` (`i16x8`).
    fn pack_stride4_u8_to_u16(&mut self, vals: &[Value]) -> Option<Pack> {
        if vals.len() != 8 {
            return None;
        }
        let mut first = None;
        let mut flags = None;
        let mut lanes: SmallVec<[(Inst, usize, SmallVec<[Inst; 4]>); 8]> = SmallVec::new();
        for (i, &v) in vals.iter().enumerate() {
            let (inst, ipos, arg, imm_off, fl, extra) = self.u8_to_u16_load_lane(v)?;
            match flags {
                None => flags = Some(fl),
                Some(f0) if f0 == fl => {}
                _ => return None,
            }
            let (key, koff) = lin(self.func, arg)?;
            let off = koff + imm_off;
            match first {
                None => first = Some((arg, imm_off, key, off)),
                Some((_, _, ref k0, o0)) if *k0 == key && off == o0 + i as i64 * 4 => {}
                _ => return None,
            }
            lanes.push((inst, ipos, extra));
        }
        let (arg0, imm0, key, off0) = first?;
        // Pick a channel offset `chan in 0..4` such that the 32-byte window
        // `[off0 - chan, off0 - chan + 32)` is provably in-bounds. Try the
        // natural `off0 mod 4` channel first so all 4 RGBA channels align on
        // the same 32-byte window and CSE their two `load.i32x4`s.
        let pref = off0.rem_euclid(4) as u8;
        let chan = [pref, 0, 1, 2, 3].into_iter().find(|&c| {
            off0.checked_sub(i64::from(c))
                .is_some_and(|p| self.range32_in_bounds(&key, p))
        })?;
        let pixel_off = off0 - i64::from(chan);
        // Prefer canonical `(base_val, pixel_off)` when `key` is a single
        // dominating base pointer or stack slot so all 4 RGBA channels emit
        // identical loads that LCSE/GVN merge into one pair.
        let canonical_base = if key.len() == 1 && key[0].1 == 1 {
            match key[0].0 {
                LinBase::Val(v) if self.avail(v) => Some(v),
                LinBase::Slot(ss) => {
                    self.find_avail_stack_addr(ss, self.func.dfg.value_type(arg0))
                }
                _ => None,
            }
        } else {
            None
        };
        let (base, off) = if let Some(cbase) = canonical_base
            && i32::try_from(pixel_off).is_ok()
            && pixel_off.checked_add(16).and_then(|x| i32::try_from(x).ok()).is_some()
        {
            (cbase, pixel_off)
        } else {
            let adj_imm = imm0.checked_sub(i64::from(chan))?;
            i32::try_from(adj_imm).ok()?;
            i32::try_from(adj_imm.checked_add(16)?).ok()?;
            if !self.avail(arg0) {
                return None;
            }
            (arg0, adj_imm)
        };
        // Anchor the two 16-byte loads at the original scalar loads' site
        // (`max_lp`) whenever all 8 scalar loads precede every member store and
        // have no intervening writer between them. When reading from a sized
        // local stack slot (`ss`), hoist the anchor past earlier provably
        // disjoint stores (e.g. previous RGBA channels' output writes to an
        // entry pointer parameter or distinct scratch slots) so all 4 channels'
        // vector loads sit adjacent at the top of the block and CSE into one pair.
        let min_lp = lanes.iter().map(|&(_, p, _)| p).min().unwrap();
        let max_lp = lanes.iter().map(|&(_, p, _)| p).max().unwrap();
        let slot_hoist_ok = slp_slot_canon()
            && lin_slot_exact(self.func, &key).is_some()
            && min_lp < self.emit
            && self.members.iter().all(|&m| pos_at(self.pos, m) > min_lp)
            && self.avail_at(base, min_lp)
            && (min_lp + 1..max_lp).all(|pp| {
                let pi = self.insts[pp];
                let op = self.func.dfg.insts[pi].opcode();
                if op.is_call() || op.other_side_effects() || op.can_trap() {
                    return false;
                }
                if !writer(self.func, pi) {
                    return true;
                }
                self.inst_lin(pi).is_some_and(|(il, isz, is_st)| {
                    is_st && lin_disjoint(self.func, &il.0, il.1, isz, &key, pixel_off, 32)
                })
            });
        let early_ok = slot_hoist_ok
            || (max_lp < self.emit
                && self.members.iter().all(|&m| pos_at(self.pos, m) > max_lp)
                && self.avail_at(base, max_lp)
                && (min_lp + 1..max_lp).all(|pp| !writer(self.func, self.insts[pp])));
        let load_at = if early_ok {
            let mut anchor = if slot_hoist_ok { min_lp } else { max_lp };
            if slot_hoist_ok {
                while anchor > 0 && self.avail_at(base, anchor - 1) {
                    let prev_i = self.insts[anchor - 1];
                    let op = self.func.dfg.insts[prev_i].opcode();
                    if op.is_call() || op.other_side_effects() || op.can_trap() {
                        break;
                    }
                    if writer(self.func, prev_i) {
                        let Some((il, isz, true)) = self.inst_lin(prev_i) else {
                            break;
                        };
                        if !lin_disjoint(self.func, &il.0, il.1, isz, &key, pixel_off, 32) {
                            break;
                        }
                    }
                    anchor -= 1;
                }
            }
            for (_, _, extra) in lanes {
                self.tree.extend(extra);
            }
            Some(self.insts[anchor])
        } else {
            // Record every pixel's full 4-byte span in `tloads` so intervening
            // store checks see all 32 read bytes `[pixel_off, pixel_off + 32)`.
            for (i, (inst, ipos, extra)) in lanes.into_iter().enumerate() {
                self.tloads
                    .push((inst, ipos, (key.clone(), pixel_off + i as i64 * 4), 4));
                self.tree.extend(extra);
                self.min_load = self.min_load.min(ipos);
            }
            None
        };
        Some(Pack::Stride4U8ToU16 {
            base,
            off,
            chan,
            flags: flags?,
            load_at,
        })
    }

    /// All lanes are inst results of one whitelisted opcode with packable
    /// operand columns.
    fn pack_ops(&mut self, vals: &[Value], depth: usize) -> Option<Pack> {
        let mut insts = Vec::with_capacity(vals.len());
        let (mut op, mut ty) = (None, None);
        for &v in vals {
            let (inst, _) = self.inst_in_block(v)?;
            let o = self.func.dfg.insts[inst].opcode();
            let t = self.func.dfg.value_type(v);
            match (op, ty) {
                (None, None) if self.w256_f32 => {
                    if t != cranelift_codegen::ir::types::F32
                        || vals.len() != 8
                        || !matches!(
                            o,
                            Opcode::Fadd
                                | Opcode::Fsub
                                | Opcode::Fmul
                                | Opcode::Fdiv
                                | Opcode::Fma
                        )
                    {
                        return None;
                    }
                    op = Some(o);
                    ty = Some(t);
                }
                (None, None)
                    if vecable(o)
                        || is_shift(o)
                        || (o == Opcode::Popcnt
                            && t == cranelift_codegen::ir::types::I8
                            && vals.len() == 16
                            && slp_widen2_on()) =>
                {
                    // Cranelift has no `imul.i8x16`.
                    if o == Opcode::Imul && t.bytes() == 1 {
                        return None;
                    }
                    op = Some(o);
                    ty = Some(t);
                }
                (Some(o0), Some(t0)) if o0 == o && t0 == t => {}
                _ => return None,
            }
            insts.push(inst);
        }
        let op = op?;
        let ty = ty?;
        let nargs = self.func.dfg.inst_args(insts[0]).len();
        let mut args = Vec::with_capacity(nargs);
        for j in 0..nargs {
            let col: Vec<Value> = insts
                .iter()
                .map(|&i| self.func.dfg.resolve_aliases(self.func.dfg.inst_args(i)[j]))
                .collect();
            if is_shift(op) && j == 1 {
                // Vector shift takes a single scalar shift amount; Cranelift
                // masks integer shift counts modulo the lane bit-width.
                let mask = u64::from(ty.bits()) - 1;
                if let Some(k) = const_int(self.func, col[0], 4).map(|k| k & mask)
                    && col
                        .iter()
                        .all(|&v| const_int(self.func, v, 4).map(|x| x & mask) == Some(k))
                {
                    args.push(Pack::ConstScalar(self.func.dfg.value_type(col[0]), k as i64));
                } else if col.iter().all(|&v| v == col[0]) && self.avail(col[0]) {
                    args.push(Pack::Scalar(col[0]));
                } else {
                    return None;
                }
            } else {
                args.push(self.pack(&col, depth + 1)?);
            }
        }
        self.tree.extend(insts.iter().copied());
        Some(Pack::Op {
            op,
            args,
            row: usize::MAX,
        })
    }

    /// `PLIRON_SLP_ACC_SEL`: lane-wise same-width `bitcast` (`f64<->i64`, `f32<->i32`).
    fn pack_bitcast(&mut self, vals: &[Value], depth: usize) -> Option<Pack> {
        if self.acc_params.is_none() {
            return None;
        }
        let dst_ty = self.func.dfg.value_type(vals[0]);
        if dst_ty.is_vector() || !matches!(dst_ty.bytes(), 4 | 8) {
            return None;
        }
        let mut insts = SmallVec::<[Inst; 4]>::new();
        let mut args = Vec::with_capacity(vals.len());
        let mut src_ty = None;
        let mut flags_opt = None;
        for &v in vals {
            if self.func.dfg.value_type(v) != dst_ty {
                return None;
            }
            let (inst, _) = self.inst_in_block(v)?;
            let InstructionData::LoadNoOffset {
                opcode: Opcode::Bitcast,
                arg,
                flags,
            } = self.func.dfg.insts[inst]
            else {
                return None;
            };
            let fl = self.func.dfg.mem_flags[flags];
            if fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big) {
                return None;
            }
            let a = self.func.dfg.resolve_aliases(arg);
            let st = self.func.dfg.value_type(a);
            if st.is_vector() || st.bytes() != dst_ty.bytes() {
                return None;
            }
            match (src_ty, flags_opt) {
                (None, None) => {
                    src_ty = Some(st);
                    flags_opt = Some(fl);
                }
                (Some(st0), Some(fl0)) if st0 == st && fl0 == fl => {}
                _ => return None,
            }
            insts.push(inst);
            args.push(a);
        }
        let src_vt = src_ty?.by(vals.len() as u32)?;
        let inner = self.pack(&args, depth + 1)?;
        self.tree.extend(insts);
        Some(Pack::Bitcast {
            src_vt,
            flags: flags_opt?,
            inner: Box::new(inner),
        })
    }

    /// `PLIRON_SLP_ACC_SEL`: lane-wise `select(cond, t, f)` -> vector `bitselect`.
    fn pack_select(&mut self, vals: &[Value], depth: usize) -> Option<Pack> {
        if self.acc_params.is_none() {
            return None;
        }
        let ty = self.func.dfg.value_type(vals[0]);
        if ty.is_vector() || !(ty.is_int() || ty.is_float()) || !matches!(ty.bytes(), 4 | 8) {
            return None;
        }
        let mask_vt = ty.as_int().by(vals.len() as u32)?;
        let mut insts = SmallVec::<[Inst; 4]>::new();
        let mut cs = Vec::with_capacity(vals.len());
        let mut ts = Vec::with_capacity(vals.len());
        let mut fs = Vec::with_capacity(vals.len());
        for &v in vals {
            if self.func.dfg.value_type(v) != ty {
                return None;
            }
            let (inst, _) = self.inst_in_block(v)?;
            let InstructionData::Ternary {
                opcode: Opcode::Select,
                args: [c, t, f],
            } = self.func.dfg.insts[inst]
            else {
                return None;
            };
            insts.push(inst);
            cs.push(self.func.dfg.resolve_aliases(c));
            ts.push(self.func.dfg.resolve_aliases(t));
            fs.push(self.func.dfg.resolve_aliases(f));
        }
        let cond = self.pack_mask(&cs, mask_vt, true, depth + 1)?;
        let t = self.pack(&ts, depth + 1)?;
        let f = self.pack(&fs, depth + 1)?;
        self.tree.extend(insts);
        Some(Pack::Select {
            cond: Box::new(cond),
            t: Box::new(t),
            f: Box::new(f),
        })
    }

    /// `PLIRON_SLP_ACC_SEL`: pack scalar `i8` boolean lanes into a lane-width
    /// all-0/all-1 vector mask of type `mask_vt`.
    /// When `top_select` is false, leaves must be `{0, 1}`-valued (`icmp`/`fcmp`)
    /// so bitwise `band`/`bor`/`bxor` on scalar `i8` matches vector mask ops
    /// identically for every input.
    fn pack_mask(
        &mut self,
        vals: &[Value],
        mask_vt: Type,
        top_select: bool,
        depth: usize,
    ) -> Option<Pack> {
        if depth > 32 {
            return None;
        }
        let vals: Vec<Value> = vals
            .iter()
            .map(|&v| self.func.dfg.resolve_aliases(v))
            .collect();
        let mask_elem = mask_vt.lane_type();
        // Uniform scalar condition directly feeding `select(c, t, f)`:
        // `uextend(c) != 0` matches `select`'s `c != 0` semantics for all ints.
        if top_select
            && vals.iter().all(|&v| v == vals[0])
            && self.avail(vals[0])
            && self.func.dfg.value_type(vals[0]).is_int()
            && !self.func.dfg.value_type(vals[0]).is_vector()
            && self.func.dfg.value_type(vals[0]).bits() <= mask_elem.bits()
            && (mask_elem.bits() != 64 || self.cmp64)
        {
            let zeros = vec![0u8; mask_vt.bytes() as usize];
            let a = if self.func.dfg.value_type(vals[0]) == mask_elem {
                Pack::Splat(vals[0])
            } else {
                Pack::ExtSplat {
                    val: vals[0],
                    signed: false,
                }
            };
            return Some(Pack::Icmp {
                cond: cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                op_vt: mask_vt,
                a: Box::new(a),
                b: Box::new(Pack::VConst(zeros)),
            });
        }
        let mut insts = SmallVec::<[Inst; 4]>::new();
        let all_in_blk = vals.iter().all(|&v| {
            if let Some((inst, _)) = self.inst_in_block(v) {
                insts.push(inst);
                true
            } else {
                false
            }
        });
        // Direct non-boolean integer condition feeding `select(c, t, f)` (e.g.
        // `egraph` simplified `select(icmp ne (band x, m), 0, t, f)` into
        // `select(band x, m, t, f)`). Also peels `icmp ne x, 0` on individual
        // lanes when one lane was simplified and another wasn't.
        let try_nonzero_int = |s: &mut Self| -> Option<Pack> {
            use cranelift_codegen::ir::condcodes::IntCC;
            if !top_select || (mask_elem.bits() == 64 && !s.cmp64) {
                return None;
            }
            let mut peeled = Vec::with_capacity(vals.len());
            let mut peel_insts = SmallVec::<[Inst; 4]>::new();
            for &v in &vals {
                if let Some((inst, _)) = s.inst_in_block(v)
                    && let InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond: IntCC::NotEqual,
                        args: [a, b],
                    } = s.func.dfg.insts[inst]
                {
                    if const_int(s.func, b, 4) == Some(0) {
                        peeled.push(s.func.dfg.resolve_aliases(a));
                        peel_insts.push(inst);
                        continue;
                    } else if const_int(s.func, a, 4) == Some(0) {
                        peeled.push(s.func.dfg.resolve_aliases(b));
                        peel_insts.push(inst);
                        continue;
                    }
                }
                peeled.push(v);
            }
            let c_ty = s.func.dfg.value_type(peeled[0]);
            if !c_ty.is_int()
                || c_ty.is_vector()
                || c_ty.bits() > mask_elem.bits()
                || !peeled.iter().all(|&v| s.func.dfg.value_type(v) == c_ty)
            {
                return None;
            }
            let pa = if c_ty == mask_elem {
                s.pack(&peeled, depth + 1)?
            } else {
                s.pack_widen_int(&peeled, c_ty, mask_elem, false, depth + 1)?
            };
            s.tree.extend(peel_insts);
            let zeros = vec![0u8; mask_vt.bytes() as usize];
            Some(Pack::Icmp {
                cond: IntCC::NotEqual,
                op_vt: mask_vt,
                a: Box::new(pa),
                b: Box::new(Pack::VConst(zeros)),
            })
        };
        if !all_in_blk {
            return try_nonzero_int(self);
        }
        let op0 = self.func.dfg.insts[insts[0]].opcode();
        if !insts
            .iter()
            .all(|&i| self.func.dfg.insts[i].opcode() == op0)
        {
            return try_nonzero_int(self);
        }
        match op0 {
            Opcode::Band | Opcode::Bor | Opcode::Bxor => {
                // If operands are wider than `i8` (e.g. `select(band.i32 x, m, t, f)`),
                // this is an integer-nonzero condition, NOT a `{0,1}` mask combinator.
                let ty0 = self.func.dfg.value_type(vals[0]);
                if ty0 != cranelift_codegen::ir::types::I8 {
                    return try_nonzero_int(self);
                }
                let mut a_col = Vec::with_capacity(vals.len());
                let mut b_col = Vec::with_capacity(vals.len());
                for &i in &insts {
                    let InstructionData::Binary { args: [a, b], .. } = self.func.dfg.insts[i]
                    else {
                        return None;
                    };
                    a_col.push(self.func.dfg.resolve_aliases(a));
                    b_col.push(self.func.dfg.resolve_aliases(b));
                }
                // `bxor(mask, 1)` on `{0, 1}` booleans is `bnot(mask)` on all-0/all-1 masks.
                if op0 == Opcode::Bxor {
                    if b_col.iter().all(|&v| const_int(self.func, v, 4) == Some(1)) {
                        let pa = self.pack_mask(&a_col, mask_vt, false, depth + 1)?;
                        self.tree.extend(insts);
                        return Some(Pack::Op {
                            op: Opcode::Bnot,
                            args: vec![pa],
                            row: usize::MAX,
                        });
                    }
                    if a_col.iter().all(|&v| const_int(self.func, v, 4) == Some(1)) {
                        let pb = self.pack_mask(&b_col, mask_vt, false, depth + 1)?;
                        self.tree.extend(insts);
                        return Some(Pack::Op {
                            op: Opcode::Bnot,
                            args: vec![pb],
                            row: usize::MAX,
                        });
                    }
                }
                let pa = self.pack_mask(&a_col, mask_vt, false, depth + 1)?;
                let pb = self.pack_mask(&b_col, mask_vt, false, depth + 1)?;
                self.tree.extend(insts);
                Some(Pack::Op {
                    op: op0,
                    args: vec![pa, pb],
                    row: usize::MAX,
                })
            }
            Opcode::Icmp => {
                use cranelift_codegen::ir::condcodes::IntCC;
                if mask_elem.bits() == 64 && !self.cmp64 {
                    return None;
                }
                let InstructionData::IntCompare { cond: cond0, args: args0, .. } =
                    self.func.dfg.insts[insts[0]]
                else {
                    return None;
                };
                let op_ty = self.func.dfg.value_type(args0[0]);
                if !op_ty.is_int() || op_ty.is_vector() || op_ty.bits() > mask_elem.bits() {
                    return None;
                }
                let mut a_col = Vec::with_capacity(vals.len());
                let mut b_col = Vec::with_capacity(vals.len());
                for &i in &insts {
                    let InstructionData::IntCompare { cond, args: [a, b], .. } =
                        self.func.dfg.insts[i]
                    else {
                        return None;
                    };
                    if cond != cond0 || self.func.dfg.value_type(a) != op_ty {
                        return None;
                    }
                    a_col.push(self.func.dfg.resolve_aliases(a));
                    b_col.push(self.func.dfg.resolve_aliases(b));
                }
                let (pa, pb) = if op_ty == mask_elem {
                    (
                        self.pack(&a_col, depth + 1)?,
                        self.pack(&b_col, depth + 1)?,
                    )
                } else {
                    let signed = matches!(
                        cond0,
                        IntCC::SignedLessThan
                            | IntCC::SignedLessThanOrEqual
                            | IntCC::SignedGreaterThan
                            | IntCC::SignedGreaterThanOrEqual
                    );
                    (
                        self.pack_widen_int(&a_col, op_ty, mask_elem, signed, depth + 1)?,
                        self.pack_widen_int(&b_col, op_ty, mask_elem, signed, depth + 1)?,
                    )
                };
                self.tree.extend(insts);
                Some(Pack::Icmp {
                    cond: cond0,
                    op_vt: mask_vt,
                    a: Box::new(pa),
                    b: Box::new(pb),
                })
            }
            Opcode::Fcmp => {
                let InstructionData::FloatCompare { cond: cond0, args: args0, .. } =
                    self.func.dfg.insts[insts[0]]
                else {
                    return None;
                };
                let op_ty = self.func.dfg.value_type(args0[0]);
                if !op_ty.is_float() || op_ty.is_vector() || op_ty.bits() != mask_elem.bits() {
                    return None;
                }
                let op_vt = op_ty.by(vals.len() as u32)?;
                let mut a_col = Vec::with_capacity(vals.len());
                let mut b_col = Vec::with_capacity(vals.len());
                for &i in &insts {
                    let InstructionData::FloatCompare { cond, args: [a, b], .. } =
                        self.func.dfg.insts[i]
                    else {
                        return None;
                    };
                    if cond != cond0 || self.func.dfg.value_type(a) != op_ty {
                        return None;
                    }
                    a_col.push(self.func.dfg.resolve_aliases(a));
                    b_col.push(self.func.dfg.resolve_aliases(b));
                }
                let pa = self.pack(&a_col, depth + 1)?;
                let pb = self.pack(&b_col, depth + 1)?;
                self.tree.extend(insts);
                Some(Pack::Fcmp {
                    cond: cond0,
                    op_vt,
                    a: Box::new(pa),
                    b: Box::new(pb),
                })
            }
            _ => try_nonzero_int(self),
        }
    }

    /// `PLIRON_SLP_ACC_SEL`: lift narrow integer compare operands (`src_ty`,
    /// e.g. `i32`) to wider lane type (`dst_ty`, e.g. `i64`) via zero- or
    /// sign-extension so narrow bitmap tests `(ireduce.i32(mask) & (1<<k)) != 0`
    /// vectorize cleanly into `i64x2` masks.
    fn pack_widen_int(
        &mut self,
        vals: &[Value],
        src_ty: Type,
        dst_ty: Type,
        signed: bool,
        depth: usize,
    ) -> Option<Pack> {
        if depth > 32 || src_ty.bits() >= dst_ty.bits() {
            return None;
        }
        let vals: Vec<Value> = vals
            .iter()
            .map(|&v| self.func.dfg.resolve_aliases(v))
            .collect();
        let dst_esz = dst_ty.bytes() as usize;
        // All compile-time constants -> extend each lane to `dst_ty` into `VConst`.
        let mut const_bytes = Vec::with_capacity(dst_esz * vals.len());
        let mut all_const = true;
        for &v in &vals {
            let Some(raw) = const_int(self.func, v, 4) else {
                all_const = false;
                break;
            };
            let ext = if signed {
                let sh = 64 - src_ty.bits();
                ((raw << sh) as i64 >> sh) as u64
            } else {
                raw
            };
            const_bytes.extend_from_slice(&ext.to_le_bytes()[..dst_esz]);
        }
        if all_const {
            return Some(Pack::VConst(const_bytes));
        }
        // Uniform dominating scalar -> extend once and splat.
        if vals.iter().all(|&v| v == vals[0]) && self.avail(vals[0]) {
            return Some(Pack::ExtSplat {
                val: vals[0],
                signed,
            });
        }
        // Unsigned bitwise ops distribute over zero-extension:
        // `zext(a op b) == zext(a) op zext(b)`.
        if signed {
            return None;
        }
        let mut insts = SmallVec::<[Inst; 4]>::new();
        for &v in &vals {
            let (inst, _) = self.inst_in_block(v)?;
            insts.push(inst);
        }
        let op0 = self.func.dfg.insts[insts[0]].opcode();
        if !matches!(op0, Opcode::Band | Opcode::Bor | Opcode::Bxor)
            || !insts.iter().all(|&i| self.func.dfg.insts[i].opcode() == op0)
        {
            return None;
        }
        let mut a_col = Vec::with_capacity(vals.len());
        let mut b_col = Vec::with_capacity(vals.len());
        for &i in &insts {
            let InstructionData::Binary { args: [a, b], .. } = self.func.dfg.insts[i] else {
                return None;
            };
            a_col.push(self.func.dfg.resolve_aliases(a));
            b_col.push(self.func.dfg.resolve_aliases(b));
        }
        // `zext.dst_ty(ireduce.src_ty(wide) & c_k) == wide & zext(c_k)` because
        // `zext(c_k)` has all bits `>= src_ty.bits()` equal to zero.
        if op0 == Opcode::Band {
            let try_unreduce = |s: &mut Self, x_col: &[Value], c_col: &[Value]| -> Option<Pack> {
                let mut cb = Vec::with_capacity(dst_esz * c_col.len());
                for &v in c_col {
                    let raw = const_int(s.func, v, 4)?;
                    cb.extend_from_slice(&raw.to_le_bytes()[..dst_esz]);
                }
                let mut wides = Vec::with_capacity(x_col.len());
                for &x in x_col {
                    let ValueDef::Result(ri, 0) = s.func.dfg.try_resolved_value_def(x)? else {
                        return None;
                    };
                    let InstructionData::Unary {
                        opcode: Opcode::Ireduce,
                        arg: wide,
                    } = s.func.dfg.insts[ri]
                    else {
                        return None;
                    };
                    let w = s.func.dfg.resolve_aliases(wide);
                    if s.func.dfg.value_type(w) != dst_ty {
                        return None;
                    }
                    wides.push(w);
                }
                let px = s.pack(&wides, depth + 1)?;
                Some(Pack::Op {
                    op: Opcode::Band,
                    args: vec![px, Pack::VConst(cb)],
                    row: usize::MAX,
                })
            };
            if let Some(pk) = try_unreduce(self, &a_col, &b_col)
                .or_else(|| try_unreduce(self, &b_col, &a_col))
            {
                self.tree.extend(insts);
                return Some(pk);
            }
        }
        let pa = self.pack_widen_int(&a_col, src_ty, dst_ty, false, depth + 1)?;
        let pb = self.pack_widen_int(&b_col, src_ty, dst_ty, false, depth + 1)?;
        self.tree.extend(insts);
        Some(Pack::Op {
            op: op0,
            args: vec![pa, pb],
            row: usize::MAX,
        })
    }
}

/// Split `ptr` into `(base, const_off)` — walks short `iadd(ptr, iconst)`
/// chains. The inst's immediate offset is added by the caller.
pub(crate) fn base_off(func: &Function, ptr: Value) -> (Value, i64) {
    let mut base = func.dfg.resolve_aliases(ptr);
    let mut off = 0i64;
    for _ in 0..4 {
        let ValueDef::Result(inst, 0) = func.dfg.value_def(base) else {
            break;
        };
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } = func.dfg.insts[inst]
        else {
            break;
        };
        if let Some(k) = iconst_val(func, b) {
            off += k;
            base = func.dfg.resolve_aliases(a);
        } else if let Some(k) = iconst_val(func, a) {
            off += k;
            base = func.dfg.resolve_aliases(b);
        } else {
            break;
        }
    }
    (base, off)
}

/// A byte address decomposed as `Σ coeffᵢ·xᵢ + k` over non-additive
/// leaves: the term multiset (sorted by value) is a canonical key —
/// addresses built from the same variables with different constants
/// (`p + (i + k)*esz` vs `p + i*esz`) land in one group. `base_off`'s
/// `iadd(ptr, iconst)` peel misses that shape once an `imul`-by-esz
/// wraps the varying index, which is exactly what unrolled loops emit.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum LinBase {
    Val(Value),
    Slot(StackSlot),
}

#[inline]
fn slp_slot_canon() -> bool {
    // Read on every `lin_add`/`lin_disjoint` step: memoized.
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::pass_enabled("PLIRON_SLP_SLOT_CANON"));
    *ON
}

type Lin = (SmallVec<[(LinBase, i64); 8]>, i64);

/// `lin`'s recursion budget and term cap: real address expressions are a
/// handful of adds deep; beyond that the form isn't a linear address.
const LIN_DEPTH: usize = 12;
const LIN_TERMS: usize = 16;

fn lin(func: &Function, v: Value) -> Option<Lin> {
    let mut terms: SmallVec<[(LinBase, i64); 16]> = SmallVec::new();
    let mut k = 0i64;
    lin_add(func, v, 1, &mut terms, &mut k, 0)?;
    terms.sort_unstable();
    let mut merged: SmallVec<[(LinBase, i64); 8]> = SmallVec::with_capacity(terms.len());
    for (t, c) in terms {
        match merged.last_mut() {
            Some(&mut (lt, ref mut lc)) if lt == t => {
                *lc = lc.checked_add(c)?;
            }
            _ => merged.push((t, c)),
        }
    }
    merged.retain(|e| e.1 != 0);
    Some((merged, k))
}

/// Fold `mul·v` into the linear form: additive ops recurse, `imul`/`ishl`
/// by a constant scale the coefficient, `stack_addr` canonicalizes to its
/// `StackSlot` + constant offset, and everything else is a leaf term.
fn lin_add(
    func: &Function,
    v: Value,
    mul: i64,
    terms: &mut SmallVec<[(LinBase, i64); 16]>,
    k: &mut i64,
    depth: usize,
) -> Option<()> {
    if depth > LIN_DEPTH || terms.len() > LIN_TERMS {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    if let Some(c) = iconst_val(func, v) {
        *k = k.checked_add(c.checked_mul(mul)?)?;
        return Some(());
    }
    let ValueDef::Result(inst, 0) = func.dfg.value_def(v) else {
        terms.push((LinBase::Val(v), mul));
        return Some(());
    };
    let leaf = |terms: &mut SmallVec<[(LinBase, i64); 16]>| {
        terms.push((LinBase::Val(v), mul));
        Some(())
    };
    match func.dfg.insts[inst] {
        InstructionData::StackAddr {
            opcode: Opcode::StackAddr,
            stack_slot,
            offset,
        } if slp_slot_canon() => {
            *k = k.checked_add(i64::from(offset).checked_mul(mul)?)?;
            terms.push((LinBase::Slot(stack_slot), mul));
            Some(())
        }
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            lin_add(func, a, mul, terms, k, depth + 1)?;
            lin_add(func, b, mul, terms, k, depth + 1)
        }
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [a, b],
        } => {
            lin_add(func, a, mul, terms, k, depth + 1)?;
            lin_add(func, b, mul.checked_neg()?, terms, k, depth + 1)
        }
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args: [a, b],
        } => {
            let (x, c) = if let Some(c) = iconst_val(func, b) {
                (a, c)
            } else if let Some(c) = iconst_val(func, a) {
                (b, c)
            } else {
                return leaf(terms);
            };
            lin_add(func, x, mul.checked_mul(c)?, terms, k, depth + 1)
        }
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } => {
            let Some(c) = iconst_val(func, b) else {
                return leaf(terms);
            };
            let s = u32::try_from(c).ok().filter(|&s| s < 64)?;
            lin_add(func, a, mul.checked_mul(1i64 << s)?, terms, k, depth + 1)
        }
        InstructionData::Unary {
            opcode: Opcode::Ineg,
            arg: a,
        } => lin_add(func, a, mul.checked_neg()?, terms, k, depth + 1),
        _ => leaf(terms),
    }
}

/// Exact constant-offset stack-slot root (`k == [(Slot(ss), 1)]`, no extra
/// variable index terms), required for static `sized_stack_slots` bounds checks.
fn lin_slot_exact(func: &Function, k: &[(LinBase, i64)]) -> Option<StackSlot> {
    if k.len() != 1 || k[0].1 != 1 {
        return None;
    }
    match k[0].0 {
        LinBase::Slot(ss) => Some(ss),
        LinBase::Val(t) => {
            let ValueDef::Result(inst, 0) = func.dfg.value_def(t) else {
                return None;
            };
            if let InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset,
            } = func.dfg.insts[inst]
                && i32::from(offset) == 0
            {
                Some(stack_slot)
            } else {
                None
            }
        }
    }
}

/// The stack slot a linear address is rooted in, if exactly one term is a
/// `stack_addr` (coeff 1). Two accesses rooted at different slots are
/// disjoint — the same rule `loadfwd`'s `kill` applies to `Root::S`
/// pairs. Anything else (`Root::V`-shaped leaves, mixed terms) can't be
/// proven disjoint this way.
fn lin_slot(func: &Function, k: &[(LinBase, i64)]) -> Option<StackSlot> {
    let mut found = None;
    for &(t, c) in k {
        let ss = match t {
            LinBase::Slot(s) => Some(s),
            LinBase::Val(v) => match func.dfg.value_def(v) {
                ValueDef::Result(inst, 0) => match func.dfg.insts[inst] {
                    InstructionData::StackAddr {
                        opcode: Opcode::StackAddr,
                        stack_slot,
                        ..
                    } => Some(stack_slot),
                    _ => None,
                },
                _ => None,
            },
        };
        if let Some(s) = ss {
            if c != 1 || found.is_some() {
                return None;
            }
            found = Some(s);
        }
    }
    found
}

/// True when `k` is a direct constant offset from an entry-block parameter
/// (`p + const`). A caller-supplied pointer passed at function entry existed
/// before this frame's local `StackSlot`s were allocated, so `p + const` can
/// never overlap any local `StackSlot` of this frame.
fn lin_entry_param(func: &Function, k: &[(LinBase, i64)]) -> bool {
    if k.len() != 1 || k[0].1 != 1 {
        return false;
    }
    let LinBase::Val(v) = k[0].0 else {
        return false;
    };
    let rv = func.dfg.resolve_aliases(v);
    matches!(
        func.dfg.value_def(rv),
        ValueDef::Param(b, _) if Some(b) == func.layout.entry_block()
    )
}

/// `[oa, oa+sa)` and `[ob, ob+sb)` provably don't overlap: equal term sets
/// compare constant offsets (same expression ⇒ same base), distinct stack-slot
/// roots name different objects, and an entry-block parameter + constant offset
/// cannot point into a local stack slot of the current frame.
fn lin_disjoint(
    func: &Function,
    ka: &[(LinBase, i64)],
    oa: i64,
    sa: i64,
    kb: &[(LinBase, i64)],
    ob: i64,
    sb: i64,
) -> bool {
    if ka == kb {
        return ob >= oa + sa || oa >= ob + sb;
    }
    match (lin_slot(func, ka), lin_slot(func, kb)) {
        (Some(a), Some(b)) => a != b,
        (Some(_), None) => slp_slot_canon() && lin_entry_param(func, kb),
        (None, Some(_)) => slp_slot_canon() && lin_entry_param(func, ka),
        (None, None) => false,
    }
}

fn iconst_val(func: &Function, v: Value) -> Option<i64> {
    let ValueDef::Result(inst, 0) = func.dfg.resolved_value_def(v) else {
        return None;
    };
    if let InstructionData::UnaryImm {
        opcode: Opcode::Iconst,
        imm,
    } = func.dfg.insts[inst]
    {
        Some(imm.bits())
    } else {
        None
    }
}

/// Evaluate a constant integer expression (`iconst`, or constant `ushr`/`ishl`/
/// `ireduce`/`uextend`/`sextend`/`band` chains produced by `loadfwd` narrowing
/// a wide constant store before `egraph` folds them). Returns zero-extended bits
/// masked to `v`'s bit width.
fn const_int(func: &Function, v: Value, depth: usize) -> Option<u64> {
    if depth == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
        return None;
    }
    let mask = if ty.bits() == 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    let ValueDef::Result(inst, 0) = func.dfg.try_resolved_value_def(v)? else {
        return None;
    };
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some((imm.bits() as u64) & mask),
        InstructionData::Unary {
            opcode: Opcode::Ireduce | Opcode::Uextend,
            arg,
        } => Some(const_int(func, arg, depth - 1)? & mask),
        InstructionData::Unary {
            opcode: Opcode::Sextend,
            arg,
        } => {
            let src_bits = func.dfg.value_type(arg).bits();
            let raw = const_int(func, arg, depth - 1)?;
            let sh = 64 - src_bits;
            let sext = ((raw << sh) as i64 >> sh) as u64;
            Some(sext & mask)
        }
        InstructionData::Binary {
            opcode: Opcode::Ushr,
            args: [a, b],
        } => {
            let av = const_int(func, a, depth - 1)?;
            let bv = const_int(func, b, depth - 1)?;
            let sh = (bv as u32) & (ty.bits() - 1);
            Some((av >> sh) & mask)
        }
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } => {
            let av = const_int(func, a, depth - 1)?;
            let bv = const_int(func, b, depth - 1)?;
            let sh = (bv as u32) & (ty.bits() - 1);
            Some(av.wrapping_shl(sh) & mask)
        }
        InstructionData::Binary {
            opcode: Opcode::Band,
            args: [a, b],
        } => Some((const_int(func, a, depth - 1)? & const_int(func, b, depth - 1)?) & mask),
        _ => None,
    }
}

/// If every lane in `vals` is a scalar compile-time constant (`iconst`,
/// `f32const`, `f64const`, or constant bit-extract expression), pack their
/// little-endian bytes for `vconst`.
fn pack_vconst(func: &Function, vals: &[Value]) -> Option<Vec<u8>> {
    pack_vconst_with(func, vals, false)
}

fn pack_vconst_with(func: &Function, vals: &[Value], w256_f32: bool) -> Option<Vec<u8>> {
    let ty = func.dfg.value_type(vals[0]);
    let esz = ty.bytes() as usize;
    let total = esz * vals.len();
    if !matches!(esz, 1 | 2 | 4 | 8)
        || (total != 8
            && total != 16
            && !(w256_f32 && total == 32 && ty == cranelift_codegen::ir::types::F32))
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(esz * vals.len());
    for &v in vals {
        let bits: u64 = if ty.is_int() {
            const_int(func, v, 4)?
        } else {
            let ValueDef::Result(inst, 0) = func.dfg.try_resolved_value_def(v)? else {
                return None;
            };
            match func.dfg.insts[inst] {
                InstructionData::UnaryIeee32 {
                    opcode: Opcode::F32const,
                    imm,
                } if ty == cranelift_codegen::ir::types::F32 => u64::from(imm.bits()),
                InstructionData::UnaryIeee64 {
                    opcode: Opcode::F64const,
                    imm,
                } if ty == cranelift_codegen::ir::types::F64 => imm.bits(),
                _ => return None,
            }
        };
        bytes.extend_from_slice(&bits.to_le_bytes()[..esz]);
    }
    Some(bytes)
}

/// Count `(vector_ops, gather_leaves)` in a packed tree for gather profitability.
fn pack_ops_gathers(p: &Pack) -> (usize, usize) {
    match p {
        Pack::Gather(_) => (0, 1),
        Pack::Op { args, .. } => {
            let mut ops = 1usize;
            let mut gathers = 0usize;
            for a in args {
                let (o, g) = pack_ops_gathers(a);
                ops += o;
                gathers += g;
            }
            (ops, gathers)
        }
        Pack::Store2 { data, .. } => pack_ops_gathers(data),
        Pack::Def(_, inner) | Pack::Bitcast { inner, .. } => pack_ops_gathers(inner),
        Pack::Icmp { a, b, .. } | Pack::Fcmp { a, b, .. } => {
            let (oa, ga) = pack_ops_gathers(a);
            let (ob, gb) = pack_ops_gathers(b);
            (1 + oa + ob, ga + gb)
        }
        Pack::Select { cond, t, f } => {
            let (oc, gc) = pack_ops_gathers(cond);
            let (ot, gt) = pack_ops_gathers(t);
            let (of, gf) = pack_ops_gathers(f);
            (1 + oc + ot + of, gc + gt + gf)
        }
        Pack::AccParam | Pack::Ref(_) | Pack::ExtSplat { .. } => (0, 0),
        Pack::FpromoteF16 { .. } => (1, 0),
        _ => (0, 0),
    }
}

/// Emit a packed operand tree at the cursor; returns the vector value.
/// `rows`, when given, records the emitted vector for each `Pack::Op` whose
/// `row` index is valid (xpack extracts lane values from these).
fn emit_pack(pos: &mut FuncCursor, vt: Type, p: &Pack, rows: Option<&mut Vec<Value>>) -> Value {
    emit_pack_inner(pos, vt, p, rows, None, &mut None)
}

fn emit_pack_inner(
    pos: &mut FuncCursor,
    vt: Type,
    p: &Pack,
    mut rows: Option<&mut Vec<Value>>,
    acc_pv: Option<Value>,
    memo: &mut Option<Vec<Option<Value>>>,
) -> Value {
    match p {
        Pack::AccParam => acc_pv.expect("AccParam outside acc_apply"),
        Pack::Ref(id) => memo
            .as_ref()
            .expect("Pack::Ref without memo")[*id]
            .expect("Pack::Def must precede Pack::Ref"),
        Pack::Def(id, inner) => {
            let v = emit_pack_inner(pos, vt, inner, rows, acc_pv, memo);
            if let Some(m) = memo.as_mut() {
                if *id >= m.len() {
                    m.resize(*id + 1, None);
                }
                m[*id] = Some(v);
            }
            v
        }
        Pack::ExtSplat { val, signed } => {
            let lane_ty = vt.lane_type();
            let ext = if *signed {
                pos.ins().sextend(lane_ty, *val)
            } else {
                pos.ins().uextend(lane_ty, *val)
            };
            pos.ins().splat(vt, ext)
        }
        Pack::Bitcast {
            src_vt,
            flags,
            inner,
        } => {
            let v = emit_pack_inner(pos, *src_vt, inner, rows, acc_pv, memo);
            pos.ins().bitcast(vt, *flags, v)
        }
        Pack::Icmp { cond, op_vt, a, b } => {
            let va = emit_pack_inner(pos, *op_vt, a, rows.as_deref_mut(), acc_pv, memo);
            let vb = emit_pack_inner(pos, *op_vt, b, rows, acc_pv, memo);
            if *cond == cranelift_codegen::ir::condcodes::IntCC::NotEqual {
                // Expose `bnot(icmp eq)` so ISLE's `(band x (bnot y))` matches
                // NEON `bic` / SSE `pandn` instead of `cmeq; mvn; and`.
                let eq = pos
                    .ins()
                    .icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, va, vb);
                pos.ins().bnot(eq)
            } else {
                pos.ins().icmp(*cond, va, vb)
            }
        }
        Pack::Fcmp { cond, op_vt, a, b } => {
            let va = emit_pack_inner(pos, *op_vt, a, rows.as_deref_mut(), acc_pv, memo);
            let vb = emit_pack_inner(pos, *op_vt, b, rows, acc_pv, memo);
            pos.ins().fcmp(*cond, va, vb)
        }
        Pack::Select { cond, t, f } => {
            let mask_vt = vt.as_int();
            let (c, tv, fv) = if let Pack::Icmp {
                cond: cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                op_vt,
                a,
                b,
            } = cond.as_ref()
            {
                let va = emit_pack_inner(pos, *op_vt, a, rows.as_deref_mut(), acc_pv, memo);
                let vb = emit_pack_inner(pos, *op_vt, b, rows.as_deref_mut(), acc_pv, memo);
                let eq = pos
                    .ins()
                    .icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, va, vb);
                let tv = emit_pack_inner(pos, vt, t, rows.as_deref_mut(), acc_pv, memo);
                let fv = emit_pack_inner(pos, vt, f, rows, acc_pv, memo);
                (eq, fv, tv)
            } else if let Pack::Op {
                op: Opcode::Bnot,
                args,
                ..
            } = cond.as_ref()
            {
                let c = emit_pack_inner(pos, mask_vt, &args[0], rows.as_deref_mut(), acc_pv, memo);
                let tv = emit_pack_inner(pos, vt, t, rows.as_deref_mut(), acc_pv, memo);
                let fv = emit_pack_inner(pos, vt, f, rows, acc_pv, memo);
                (c, fv, tv)
            } else {
                let c = emit_pack_inner(pos, mask_vt, cond, rows.as_deref_mut(), acc_pv, memo);
                let tv = emit_pack_inner(pos, vt, t, rows.as_deref_mut(), acc_pv, memo);
                let fv = emit_pack_inner(pos, vt, f, rows, acc_pv, memo);
                (c, tv, fv)
            };
            let c = if pos.func.dfg.value_type(c) != vt {
                pos.ins().bitcast(vt, MemFlagsData::new(), c)
            } else {
                c
            };
            pos.ins().bitselect(c, tv, fv)
        }
        Pack::Splat(v) => pos.ins().splat(vt, *v),
        Pack::VConst(bytes) => {
            let ch = pos
                .func
                .dfg
                .constants
                .insert(cranelift_codegen::ir::ConstantData::from(bytes.as_slice()));
            pos.ins().vconst(vt, ch)
        }
        Pack::Scalar(v) => *v,
        Pack::ConstScalar(ty, k) => pos.ins().iconst(*ty, *k),
        Pack::Gather(vals) => {
            let mut v = pos.ins().splat(vt, vals[0]);
            for (k, &x) in vals.iter().enumerate().skip(1) {
                v = pos.ins().insertlane(v, x, k as u8);
            }
            v
        }
        &Pack::Load {
            base, off, flags, ..
        } => pos.ins().load(
            vt,
            wide_flags(flags),
            base,
            i32::try_from(off).expect("checked at pack time"),
        ),
        &Pack::Stride4U8ToU16 {
            base,
            off,
            chan,
            flags,
            load_at,
        } => {
            use cranelift_codegen::ir::types;
            let fl = wide_flags(flags);
            let (mut lo, mut hi) = if let Some(at) = load_at {
                let saved = pos.position();
                pos.goto_inst(at);
                let lo = pos.ins().load(
                    types::I32X4,
                    fl,
                    base,
                    i32::try_from(off).expect("checked at pack time"),
                );
                let hi = pos.ins().load(
                    types::I32X4,
                    fl,
                    base,
                    i32::try_from(off + 16).expect("checked at pack time"),
                );
                pos.set_position(saved);
                (lo, hi)
            } else {
                let lo = pos.ins().load(
                    types::I32X4,
                    fl,
                    base,
                    i32::try_from(off).expect("checked at pack time"),
                );
                let hi = pos.ins().load(
                    types::I32X4,
                    fl,
                    base,
                    i32::try_from(off + 16).expect("checked at pack time"),
                );
                (lo, hi)
            };
            if chan > 0 {
                let sh = pos.ins().iconst(types::I32, i64::from(chan) * 8);
                lo = pos.ins().ushr(lo, sh);
                hi = pos.ins().ushr(hi, sh);
            }
            if chan < 3 {
                let mask_bytes: [u8; 16] = [
                    0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0,
                ];
                let ch = pos
                    .func
                    .dfg
                    .constants
                    .insert(cranelift_codegen::ir::ConstantData::from(
                        mask_bytes.as_slice(),
                    ));
                let mask = pos.ins().vconst(types::I32X4, ch);
                lo = pos.ins().band(lo, mask);
                hi = pos.ins().band(hi, mask);
            }
            // All lanes are in 0..=255, so baseline-SSE2 `snarrow` (`packssdw`)
            // narrows identically to `unarrow` without needing SSE4.1 `packusdw`.
            pos.ins().snarrow(lo, hi)
        }
        Pack::WordBytesF32 { word } => {
            use cranelift_codegen::ir::types;
            let v = pos.ins().scalar_to_vector(types::I32X4, *word);
            let fl = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
            let b = pos.ins().bitcast(types::I8X16, fl, v);
            let h = pos.ins().uwiden_low(b);
            let w = pos.ins().uwiden_low(h);
            pos.ins().fcvt_from_uint(vt, w)
        }
        Pack::U32ByteToU16x8 { vals, chan } => {
            use cranelift_codegen::ir::types;
            let mut lo = emit_pack(
                pos,
                types::I32X4,
                &Pack::Gather(vals[..4].to_vec()),
                rows.as_deref_mut(),
            );
            let mut hi = emit_pack(
                pos,
                types::I32X4,
                &Pack::Gather(vals[4..].to_vec()),
                rows.as_deref_mut(),
            );
            if *chan > 0 {
                let sh = pos.ins().iconst(types::I32, i64::from(*chan) * 8);
                lo = pos.ins().ushr(lo, sh);
                hi = pos.ins().ushr(hi, sh);
            }
            if *chan < 3 {
                let mask_bytes: [u8; 16] = [
                    0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0,
                ];
                let ch = pos
                    .func
                    .dfg
                    .constants
                    .insert(cranelift_codegen::ir::ConstantData::from(
                        mask_bytes.as_slice(),
                    ));
                let mask = pos.ins().vconst(types::I32X4, ch);
                lo = pos.ins().band(lo, mask);
                hi = pos.ins().band(hi, mask);
            }
            // Every lane is in 0..=255, so signed saturation is exact here.
            pos.ins().snarrow(lo, hi)
        }
        &Pack::FcvtU32x4ToU16x8 { base, off, flags } => {
            use cranelift_codegen::ir::types;
            let fl = wide_flags(flags);
            let lo32 = pos.ins().load(
                types::F32X4,
                fl,
                base,
                i32::try_from(off).expect("checked at pack time"),
            );
            let hi32 = pos.ins().load(
                types::F32X4,
                fl,
                base,
                i32::try_from(off + 16).expect("checked at pack time"),
            );
            let mut lo = pos.ins().fcvt_to_uint_sat(types::I32X4, lo32);
            let mut hi = pos.ins().fcvt_to_uint_sat(types::I32X4, hi32);
            // Mirror the scalar `umin(..., 0xffff)` clamp before narrowing.
            // The lower `umax(..., 0)` is redundant for an unsigned
            // saturating conversion, whose result is never negative.
            let max_bytes: [u8; 16] = [
                0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0,
            ];
            let ch = pos
                .func
                .dfg
                .constants
                .insert(cranelift_codegen::ir::ConstantData::from(max_bytes.as_slice()));
            let max = pos.ins().vconst(types::I32X4, ch);
            lo = pos.ins().umin(lo, max);
            hi = pos.ins().umin(hi, max);
            pos.ins().unarrow(lo, hi)
        }
        &Pack::FpromoteF16 { base, off, flags } => {
            use cranelift_codegen::ir::types;
            let v = pos.ins().load(
                types::F16X4,
                wide_flags(flags),
                base,
                i32::try_from(off).expect("checked at pack time"),
            );
            pos.ins().fvpromote_f16(types::F32X4, v)
        }
        Pack::Op { op, args, row } => {
            let vs: Vec<Value> = args
                .iter()
                .map(|a| emit_pack_inner(pos, vt, a, rows.as_deref_mut(), acc_pv, memo))
                .collect();
            let v = emit_op(pos, *op, &vs);
            if let Some(rows) = rows
                && *row != usize::MAX
            {
                rows[*row] = v;
            }
            v
        }
        // The original column sits earlier in emission order, so its row
        // vector is already written.
        Pack::Dup(r) => rows.expect("xpack rows")[*r],
        Pack::Vec(v) => *v,
        Pack::Store2 {
            data,
            base,
            off,
            flags,
        } => {
            let v = emit_pack_inner(pos, vt, data, rows, acc_pv, memo);
            pos.ins().store(
                wide_flags(*flags),
                v,
                *base,
                i32::try_from(*off).expect("checked at pack time"),
            );
            v
        }
    }
}

fn emit_op(pos: &mut FuncCursor, op: Opcode, v: &[Value]) -> Value {
    let i = pos.ins();
    match (op, v) {
        (Opcode::Fadd, [a, b]) => i.fadd(*a, *b),
        (Opcode::Fsub, [a, b]) => i.fsub(*a, *b),
        (Opcode::Fmul, [a, b]) => i.fmul(*a, *b),
        (Opcode::Fdiv, [a, b]) => i.fdiv(*a, *b),
        (Opcode::Fmin, [a, b]) => i.fmin(*a, *b),
        (Opcode::Fmax, [a, b]) => i.fmax(*a, *b),
        (Opcode::Fma, [a, b, c]) => i.fma(*a, *b, *c),
        (Opcode::Iadd, [a, b]) => i.iadd(*a, *b),
        (Opcode::Isub, [a, b]) => i.isub(*a, *b),
        (Opcode::Imul, [a, b]) => i.imul(*a, *b),
        (Opcode::Band, [a, b]) => i.band(*a, *b),
        (Opcode::Bor, [a, b]) => i.bor(*a, *b),
        (Opcode::Bxor, [a, b]) => i.bxor(*a, *b),
        (Opcode::Umin, [a, b]) => i.umin(*a, *b),
        (Opcode::Umax, [a, b]) => i.umax(*a, *b),
        (Opcode::Smin, [a, b]) => i.smin(*a, *b),
        (Opcode::Smax, [a, b]) => i.smax(*a, *b),
        (Opcode::Fneg, [a]) => i.fneg(*a),
        (Opcode::Fabs, [a]) => i.fabs(*a),
        (Opcode::Sqrt, [a]) => i.sqrt(*a),
        (Opcode::Ineg, [a]) => i.ineg(*a),
        (Opcode::Bnot, [a]) => i.bnot(*a),
        (Opcode::Popcnt, [a]) => i.popcnt(*a),
        (Opcode::Ishl, [a, b]) => i.ishl(*a, *b),
        (Opcode::Ushr, [a, b]) => i.ushr(*a, *b),
        (Opcode::Sshr, [a, b]) => i.sshr(*a, *b),
        _ => unreachable!("vecable"),
    }
}

/// The merged access covers the full vector width, so a lane-sized `aligned`
/// flag would over-claim; everything else is preserved.
fn wide_flags(f: MemFlagsData) -> MemFlagsData {
    let mut nf = MemFlagsData::new()
        .with_alias_region(f.alias_region())
        .with_trap_code(f.trap_code());
    if let Some(e) = f.explicit_endianness() {
        nf = nf.with_endianness(e);
    }
    if f.readonly() {
        nf = nf.with_readonly(true);
    }
    nf
}

struct StoreInfo {
    inst: Inst,
    pos: usize,
    val: Value,
    /// Raw address operand (`args[1]`) — the merged store's base value.
    arg: Value,
    /// Linear terms of `arg` — the group key.
    key: SmallVec<[(LinBase, i64); 8]>,
    /// Constant part of `arg`'s linear form plus the inst offset — the
    /// byte offset within the group.
    off: i64,
    /// The inst's offset immediate — the merged store's `imm`.
    imm: i64,
    flags: MemFlagsData,
    ty: Type,
}

/// Find groups of stores to `base + i*esz` in one block and pack them.
/// `uses` is the pipeline's shared whole-function use index; applied
/// packs tombstone their member insts in `dead` so later blocks see
/// them as unused. Newly emitted pack insts are *not* recorded — an
/// unrecorded use can only keep a scalar lane def alive longer than
/// needed, never corrupt the plan (lane defs stay unless
/// `remove_dead_insts` proves them dead).
fn try_block<'d>(
    func: &mut Function,
    domtree: &DominatorTree,
    an: &crate::pipeline::Analysis,
    uses: &mut Option<Uses<'d>>,
    dead_set: &'d std::cell::RefCell<FxHashSet<Inst>>,
    na: &FxHashSet<Value>,
    ps_iso: &mut Option<(VMap<Value>, FxHashSet<crate::loadfwd::Root>)>,
    block: Block,
    x64: bool,
    allow_fpromote_f16: bool,
    pos: &mut PosMap,
    taken: &mut TakenMap,
    insts_buf: &mut Vec<Inst>,
    stores: &mut Vec<StoreInfo>,
) -> usize {
    let mut total_changed = 0;
    for _round in 0..64 {
        let mut round_changed = 0;
        insts_buf.clear();
        insts_buf.extend(func.layout.block_insts(block));
        let insts = &*insts_buf;
        // Collect scalar stores.
        stores.clear();
        let stores = &mut *stores;
        for &i in insts {
            let InstructionData::Store {
                opcode: Opcode::Store,
                args,
                offset,
                flags,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            let fl = func.dfg.mem_flags[flags];
            if !fl.notrap() {
                continue;
            }
            let val = func.dfg.resolve_aliases(args[0]);
            let ty = func.dfg.value_type(val);
            if ty.is_vector() || !matches!(ty.bytes(), 1 | 2 | 4 | 8) {
                continue;
            }
            let Some((key, off)) = lin(func, args[1]) else {
                continue;
            };
            stores.push(StoreInfo {
                inst: i,
                pos: 0, // filled below
                val,
                arg: func.dfg.resolve_aliases(args[1]),
                key,
                off: off + i64::from(offset),
                imm: i64::from(offset),
                flags: fl,
                ty,
            });
        }
        if stores.len() < 2 {
            break;
        }
        pos.load(insts);
        for s in stores.iter_mut() {
            s.pos = pos_at(pos, s.inst);
        }
        // Group by (linear terms, elem type, flags) and partition into
        // temporal waves in `pos` order: whenever an offset repeats, start a
        // new wave so an earlier unpackable write to a reused stack slot
        // (e.g. `tiny-skia`'s `load_8888` + 4 `source_over` channels sharing
        // `tmp`) never shadows a later packable store group at the same offsets.
        let mut by_key: Vec<(
            SmallVec<[(LinBase, i64); 8]>,
            Type,
            MemFlagsData,
            Vec<Vec<&StoreInfo>>,
        )> = Vec::new();
        for s in stores.iter() {
            match by_key
                .iter_mut()
                .find(|(k, t, f, _)| *t == s.ty && *f == s.flags && *k == s.key)
            {
                Some(g) => match g.3.last_mut() {
                    Some(w) if w.iter().all(|x| x.off != s.off) => w.push(s),
                    _ => g.3.push(vec![s]),
                },
                None => by_key.push((s.key.clone(), s.ty, s.flags, vec![vec![s]])),
            }
        }
        taken.reset();
        'outer: for (_, _, _, waves) in &mut by_key {
          for g in waves.iter_mut() {
            g.sort_by_key(|s| s.off);
            let esz = i64::from(g[0].ty.bytes());
            if slp_widen2_on() && matches!(esz, 2 | 4 | 8) {
                let pair_lanes = (32 / esz) as usize;
                if g.len() >= pair_lanes {
                    let mut run: Vec<&StoreInfo> = Vec::new();
                    for &s in g.iter() {
                        if taken.is(s.inst) {
                            continue;
                        }
                        match run.last() {
                            None => run.push(s),
                            Some(&last) if last.off.checked_add(esz) == Some(s.off) => {
                                run.push(s);
                            }
                            Some(&last) if s.off == last.off => continue,
                            _ => {
                                run.clear();
                                run.push(s);
                            }
                        }
                        if run.len() == pair_lanes
                            && run[0].imm.checked_add(16).and_then(|o| i32::try_from(o).ok()).is_some()
                            && i32::try_from(run[0].imm).is_ok()
                        {
                            let first_pos = run.iter().map(|s| s.pos).min().unwrap();
                            let last_pos = run.iter().map(|s| s.pos).max().unwrap();
                            let us = uses.get_or_insert_with(|| Uses {
                                shared: an.uses(func),
                                dead: dead_set,
                                extra: FxHashMap::default(),
                                covers: FxHashMap::default(),
                                snap: func.dfg.num_insts(),
                            });
                            let mut chosen = None;
                            for &emit in &[first_pos, last_pos] {
                                if emit == last_pos && last_pos == first_pos {
                                    continue;
                                }
                                let plan = Ctx {
                                    func: &*func,
                                    domtree,
                                    pos,
                                    insts,
                                    block,
                                    emit,
                                    min_load: usize::MAX,
                                    uses: &*us,
                                    members: run.iter().map(|s| s.inst).collect(),
                                    tloads: Vec::new(),
                                    tree: FxHashSet::default(),
                                    na,
                                    ps_iso,
                                    slot_derived: FxHashMap::default(),
                                    acc_params: None,
                                    cmp64: false,
                                    allow_fpromote_f16: false,
                                    w256_f32: false,
                                    used_acc_param: false,
                                    memo: None,
                                }
                                .analyze_pair(&run);
                                if let Some(pl) = plan {
                                    chosen = Some((emit, pl));
                                    break;
                                }
                            }
                            if let Some((emit, (p, vt))) = chosen {
                                let emit_inst = insts[emit];
                                let mut cur = FuncCursor::new(func).at_inst(emit_inst);
                                let (lo, hi) = emit_pair(&mut cur, vt, &p);
                                let fl = wide_flags(run[0].flags);
                                cur.ins().store(fl, lo, run[0].arg, run[0].imm as i32);
                                cur.ins().store(fl, hi, run[0].arg, (run[0].imm + 16) as i32);
                                for s in &run {
                                    uses.as_mut().unwrap().remove(s.inst);
                                    cur.func.layout.remove_inst(s.inst);
                                    cur.func.dfg.clear_results(s.inst);
                                }
                                uses.as_mut().unwrap().note_apply(cur.func, &[]);
                                round_changed += run.len();
                                for s in &run {
                                    taken.set(s.inst);
                                }
                                break 'outer;
                            }
                            run.clear();
                        }
                    }
                }
            }
            let try_w256 = slp_w256_on()
                && x64
                && crate::pipeline::x64_wide_bits() >= 256
                && esz == 4
                && g[0].ty == cranelift_codegen::ir::types::F32;
            let lane_list: &[i64] = if try_w256 {
                &[8, 4]
            } else {
                &[16 / esz, 8 / esz]
            };
            for &lanes in lane_list {
                if lanes < 2 || lanes > 16 {
                    continue;
                }
                let is_w256 = try_w256 && lanes == 8;
                // x64 ISLE only lowers 128-bit vectors (plus 256-bit `f32x8`
                // under `PLIRON_SLP_W256`) — 8-byte packs reach emit as
                // `unimplemented`.
                if x64 && lanes * esz != 16 && !is_w256 {
                    continue;
                }
                let mut run: Vec<&StoreInfo> = Vec::new();
                for &s in g.iter() {
                    if taken.is(s.inst) {
                        continue;
                    }
                    match run.last() {
                        None => run.push(s),
                        // Checked: an offset at the top of the i64 range has no
                        // adjacent next lane (fuzz seeds 5042/5542 overflowed).
                        Some(&last) if last.off.checked_add(esz) == Some(s.off) => run.push(s),
                        Some(&last) if s.off == last.off => continue, // overwritten
                        _ => {
                            run.clear();
                            run.push(s);
                        }
                    }
                    if run.len() == lanes as usize && i32::try_from(run[0].imm).is_ok() {
                        let first_pos = run.iter().map(|s| s.pos).min().unwrap();
                        let last_pos = run.iter().map(|s| s.pos).max().unwrap();
                        let us = uses.get_or_insert_with(|| Uses {
                            shared: an.uses(func),
                            dead: dead_set,
                            extra: FxHashMap::default(),
                            covers: FxHashMap::default(),
                            snap: func.dfg.num_insts(),
                        });
                        let mut chosen = None;
                        for &emit in &[first_pos, last_pos] {
                            if emit == last_pos && last_pos == first_pos {
                                continue;
                            }
                            let plan = Ctx {
                                func: &*func,
                                domtree,
                                pos,
                                insts,
                                block,
                                emit,
                                min_load: usize::MAX,
                                uses: &*us,
                                members: run.iter().map(|s| s.inst).collect(),
                                tloads: Vec::new(),
                                tree: FxHashSet::default(),
                                na,
                                ps_iso,
                                slot_derived: FxHashMap::default(),
                                acc_params: None,
                                cmp64: false,
                                allow_fpromote_f16,
                                w256_f32: is_w256,
                                used_acc_param: false,
                                memo: None,
                            }
                            .analyze(&run);
                            if let Some(pl) = plan {
                                chosen = Some((emit, pl));
                                break;
                            }
                        }
                        if let Some((emit, (p, vt, extracts))) = chosen {
                            let emit_inst = insts[emit];
                            let mut cur = FuncCursor::new(func).at_inst(emit_inst);
                            let vec = emit_pack(&mut cur, vt, &p, None);
                            cur.ins().store(
                                wide_flags(run[0].flags),
                                vec,
                                run[0].arg,
                                run[0].imm as i32, // checked above
                            );
                            // Materialize `extractlane`s while `emit_inst` is
                            // still anchored in the block, then alias the
                            // extracted scalar defs and remove their dead insts.
                            let mut ext_vals: Vec<(Value, Value, Inst, u32)> =
                                Vec::with_capacity(extracts.len());
                            for &(v, lane, def_inst) in &extracts {
                                let old = cur.func.dfg.resolve_aliases(v).index() as u32;
                                let ex = cur.ins().extractlane(vec, lane);
                                ext_vals.push((v, ex, def_inst, old));
                            }
                            for s in &run {
                                // Drop the removed store's use entries so the
                                // map stays fresh for later blocks.
                                uses.as_mut().unwrap().remove(s.inst);
                                cur.func.layout.remove_inst(s.inst);
                                cur.func.dfg.clear_results(s.inst);
                            }
                            let mut re_alias: Vec<(u32, u32)> = Vec::with_capacity(ext_vals.len());
                            for &(v, ex, def_inst, old) in &ext_vals {
                                uses.as_mut().unwrap().remove(def_inst);
                                cur.func.layout.remove_inst(def_inst);
                                cur.func.dfg.clear_results(def_inst);
                                cur.func.dfg.change_to_alias(v, ex);
                                dead_set.borrow_mut().insert(def_inst);
                                re_alias.push((old, cur.func.dfg.resolve_aliases(v).index() as u32));
                            }
                            uses.as_mut().unwrap().note_apply(cur.func, &re_alias);
                            round_changed += run.len();
                            for s in &run {
                                taken.set(s.inst);
                            }
                            // Rescan the block so newly emitted vector loads/stores
                            // are visible in exact layout order to subsequent groups.
                            break 'outer;
                        }
                        run.clear();
                    }
                }
            }
          }
        }
        total_changed += round_changed;
        if round_changed == 0 {
            break;
        }
    }
    total_changed
}

impl Ctx<'_> {
    /// `u` is strictly dominated by the emit point (`insts[self.emit]`):
    /// an `extractlane` emitted at `emit` legally dominates `u`.
    fn use_after_emit(&self, u: Inst) -> bool {
        let Some(ub) = self.func.layout.inst_block(u) else {
            return false;
        };
        if ub == self.block {
            pos_get(self.pos, u).is_some_and(|p| p > self.emit)
        } else {
            self.domtree.block_dominates(self.block, ub)
        }
    }

    /// Packed insts whose every use sits inside `members ∪ dead` (or whose
    /// result is redirected to an `extractlane`): the scalar lanes that
    /// become unobservable once the member stores are replaced.
    fn dead_tree(&self, extracted: &FxHashSet<Inst>) -> FxHashSet<Inst> {
        let mut dead: FxHashSet<Inst> = self.tree.clone();
        loop {
            let mut gone = Vec::new();
            for &i in &dead {
                if extracted.contains(&i) {
                    continue;
                }
                let live = self.func.dfg.inst_results(i).iter().any(|&r| {
                    self.uses
                        .iter(r.index())
                        .any(|u| !self.members.contains(&u) && !dead.contains(&u))
                });
                if live {
                    gone.push(i);
                }
            }
            if gone.is_empty() {
                return dead;
            }
            for i in gone {
                dead.remove(&i);
            }
        }
    }

    /// Linear address + byte size of a `Load`/`Store` inst (if analyzable).
    fn inst_lin(&self, i: Inst) -> Option<(Lin, i64, bool)> {
        match self.func.dfg.insts[i] {
            InstructionData::Load {
                opcode,
                arg,
                offset,
                ..
            } if matches!(
                opcode,
                Opcode::Load
                    | Opcode::Uload8
                    | Opcode::Sload8
                    | Opcode::Uload16
                    | Opcode::Sload16
                    | Opcode::Uload32
                    | Opcode::Sload32
            ) => {
                let (k, o) = lin(self.func, arg)?;
                let sz = match opcode {
                    Opcode::Uload8 | Opcode::Sload8 => 1,
                    Opcode::Uload16 | Opcode::Sload16 => 2,
                    Opcode::Uload32 | Opcode::Sload32 => 4,
                    _ => i64::from(self.func.dfg.value_type(self.func.dfg.inst_results(i)[0]).bytes()),
                };
                Some(((k, o + i64::from(offset)), sz, false))
            }
            InstructionData::Store {
                opcode: Opcode::Store,
                args,
                offset,
                ..
            } => {
                let (k, o) = lin(self.func, args[1])?;
                let sz = i64::from(self.func.dfg.value_type(args[0]).bytes());
                Some(((k, o + i64::from(offset)), sz, true))
            }
            _ => None,
        }
    }

    /// True if memory access `ia` (linear form `la`, size `sa`) is provably
    /// disjoint from memory access `ib` (linear form `lb`, size `sb`), using
    /// either linear-offset comparison or `loadfwd::isolated` root disjointness.
    fn mem_disjoint(
        &mut self,
        ia: Inst,
        la: &Lin,
        sa: i64,
        ib: Inst,
        lb: &Lin,
        sb: i64,
    ) -> bool {
        if la.0 == lb.0 {
            return lb.1 >= la.1 + sa || la.1 >= lb.1 + sb;
        }
        if lin_disjoint(self.func, &la.0, la.1, sa, &lb.0, lb.1, sb) {
            return true;
        }
        let func = self.func;
        let na = self.na;
        let (ps, iso) = {
            let e = self.ps_iso.get_or_insert_with(|| {
                let m = crate::loadfwd::param_src(func);
                let iso = crate::loadfwd::isolated(
                    func,
                    na,
                    &m,
                    &FxHashMap::default(),
                    &FxHashSet::default(),
                );
                (m, iso)
            });
            (&e.0, &e.1)
        };
        if let (Some(ma), Some(mb)) = (mem_range(func, ps, na, ia), mem_range(func, ps, na, ib)) {
            if !may_overlap(ma, mb, iso) {
                return true;
            }
            if slp_widen2_on() {
                use crate::loadfwd::Root;
                let addr_of = |inst: Inst| -> Option<Value> {
                    match func.dfg.insts[inst] {
                        InstructionData::Load { arg, .. }
                        | InstructionData::LoadNoOffset { arg, .. } => {
                            Some(func.dfg.resolve_aliases(arg))
                        }
                        InstructionData::Store { args, .. }
                        | InstructionData::StoreNoOffset { args, .. } => {
                            Some(func.dfg.resolve_aliases(args[1]))
                        }
                        _ => None,
                    }
                };
                match (ma.0, mb.0) {
                    (Root::S(ss), Root::V(_)) => {
                        if let Some(p) = addr_of(ib)
                            && self.slot_disjoint_from_ptr(ss, p)
                        {
                            return true;
                        }
                    }
                    (Root::V(_), Root::S(ss)) => {
                        if let Some(p) = addr_of(ia)
                            && self.slot_disjoint_from_ptr(ss, p)
                        {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }

    /// True when local `StackSlot` `ss` never escapes (every value derived
    /// from any `stack_addr ss` via `iadd`/`isub` or block-param edges is used
    /// only as a load/store address, `icmp`, or further address arithmetic /
    /// block-param edge) and `ptr` is not in that derived set.
    fn slot_disjoint_from_ptr(&mut self, ss: StackSlot, ptr: Value) -> bool {
        let ptr = self.func.dfg.resolve_aliases(ptr);
        if !self.slot_derived.contains_key(&ss) {
            let res = self.compute_slot_derived(ss);
            self.slot_derived.insert(ss, res);
        }
        self.slot_derived
            .get(&ss)
            .and_then(|o| o.as_ref())
            .is_some_and(|set| !set.contains(&ptr))
    }

    fn compute_slot_derived(&self, ss: StackSlot) -> Option<FxHashSet<Value>> {
        let mut derived: FxHashSet<Value> = FxHashSet::default();
        let mut work: Vec<Value> = Vec::new();
        for b in self.func.layout.blocks() {
            for i in self.func.layout.block_insts(b) {
                if let InstructionData::StackAddr {
                    opcode: Opcode::StackAddr,
                    stack_slot,
                    ..
                } = self.func.dfg.insts[i]
                    && stack_slot == ss
                {
                    let r = self.func.dfg.resolve_aliases(self.func.dfg.first_result(i));
                    if derived.insert(r) {
                        work.push(r);
                    }
                }
            }
        }
        let mut steps = 0usize;
        while let Some(v) = work.pop() {
            steps += 1;
            if steps > 512 {
                return None;
            }
            for u in self.uses.iter(v.index()) {
                match self.func.dfg.insts[u] {
                    InstructionData::Load { arg, .. }
                    | InstructionData::LoadNoOffset { arg, .. }
                        if self.func.dfg.resolve_aliases(arg) == v => {}
                    InstructionData::Store { args, .. }
                    | InstructionData::StoreNoOffset { args, .. }
                        if self.func.dfg.resolve_aliases(args[0]) != v
                            && self.func.dfg.resolve_aliases(args[1]) == v => {}
                    InstructionData::IntCompare { .. } => {}
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        ..
                    } => {
                        let r = self.func.dfg.resolve_aliases(self.func.dfg.first_result(u));
                        if derived.insert(r) {
                            work.push(r);
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [lhs, rhs],
                    } if self.func.dfg.resolve_aliases(lhs) == v
                        && self.func.dfg.resolve_aliases(rhs) != v =>
                    {
                        let r = self.func.dfg.resolve_aliases(self.func.dfg.first_result(u));
                        if derived.insert(r) {
                            work.push(r);
                        }
                    }
                    InstructionData::Jump { .. } | InstructionData::Brif { .. } => {
                        if let InstructionData::Brif { arg, .. } = self.func.dfg.insts[u]
                            && self.func.dfg.resolve_aliases(arg) == v
                        {
                            return None;
                        }
                        for bc in self.func.dfg.insts[u].branch_destination(
                            &self.func.dfg.jump_tables,
                            &self.func.dfg.exception_tables,
                        ) {
                            let tb = bc.block(&self.func.dfg.value_lists);
                            let params = self.func.dfg.block_params(tb);
                            for (k, a) in bc.args(&self.func.dfg.value_lists).enumerate() {
                                if let BlockArg::Value(av) = a
                                    && self.func.dfg.resolve_aliases(av) == v
                                {
                                    let p = self.func.dfg.resolve_aliases(params[k]);
                                    if derived.insert(p) {
                                        work.push(p);
                                    }
                                }
                            }
                        }
                    }
                    _ => return None,
                }
            }
        }
        Some(derived)
    }

    /// Validate one candidate store group; returns the packed tree, its
    /// vector type, and any `(val, lane, def_inst)` needing `extractlane`
    /// for uses outside the store group.
    fn analyze(mut self, run: &[&StoreInfo]) -> Option<(Pack, Type, Vec<(Value, u8, Inst)>)> {
        let vals: Vec<Value> = run
            .iter()
            .map(|s| self.func.dfg.resolve_aliases(s.val))
            .collect();
        // All-constant stores (e.g. zero-init `[0u16; 16]` where `iconst 0`
        // feeds 128 stores) or >=4-lane splats don't duplicate scalar ops when
        // their scalar def has other uses; skip 2-lane non-const splats (no
        // net instruction savings).
        let cheap_leaf = pack_vconst(self.func, &vals).is_some()
            || (vals.len() >= 4 && vals.iter().all(|&v| v == vals[0]));
        let mut need_extract: Vec<(Value, u8)> = Vec::new();
        if !cheap_leaf {
            let mut seen_vals = FxHashSet::default();
            let mut all_distinct = true;
            for (lane, &v) in vals.iter().enumerate() {
                if !seen_vals.insert(v) {
                    all_distinct = false;
                }
                let mut ext = false;
                for u in self.uses.iter(v.index()) {
                    if !self.members.contains(&u) {
                        if !self.use_after_emit(u) {
                            return None;
                        }
                        ext = true;
                    }
                }
                if ext {
                    need_extract.push((v, lane as u8));
                }
            }
            if !need_extract.is_empty() && !all_distinct {
                return None;
            }
        }
        // The merged store's base must dominate the emit point.
        if !self.avail(run[0].arg) {
            return None;
        }
        // Pack the stored-value tree.
        let p = self.pack(&vals, 0)?;
        // Only accept gathered scalar leaves when the vector arithmetic tree
        // above them saves more work than the `splat + insertlane` sequence
        // costs (at least 3 vector ops per gather leaf).
        let (nops, ngathers) = pack_ops_gathers(&p);
        if ngathers > 0 && nops < ngathers * 3 {
            return None;
        }
        // Validate any outside-used stored values: only extract when we packed
        // a real multi-op arithmetic tree (`nops >= 2`), each extracted value
        // is a packed inst in `self.tree`, and none of its outside uses sits
        // inside `self.tree`.
        let mut extracts: Vec<(Value, u8, Inst)> = Vec::new();
        let mut extracted_insts: FxHashSet<Inst> = FxHashSet::default();
        if !need_extract.is_empty() {
            if nops < 2 {
                return None;
            }
            for &(v, lane) in &need_extract {
                let ValueDef::Result(di, 0) = self.func.dfg.try_resolved_value_def(v)? else {
                    return None;
                };
                if !self.tree.contains(&di) {
                    return None;
                }
                if self.uses.iter(v.index()).any(|u| self.tree.contains(&u)) {
                    return None;
                }
                extracts.push((v, lane, di));
                extracted_insts.insert(di);
            }
        }
        // Store span: between the first and last member store, only pure
        // insts, group members, packed loads, and loads/stores provably
        // disjoint from the group stores (and for stores, also disjoint from
        // packed loads) may appear.
        let first_pos = run.iter().map(|s| s.pos).min().unwrap();
        let last_pos = run.iter().map(|s| s.pos).max().unwrap();
        for pp in first_pos + 1..last_pos {
            let i = self.insts[pp];
            if self.members.contains(&i) || !side_effecting(self.func, i) {
                continue;
            }
            if self.tloads.iter().any(|&(t, ..)| t == i) {
                continue;
            }
            let Some((il, isz, is_store)) = self.inst_lin(i) else {
                return None;
            };
            // Intervening load or store must be disjoint from every member store.
            for s in run {
                let sl: Lin = (s.key.clone(), s.off);
                if !self.mem_disjoint(i, &il, isz, s.inst, &sl, i64::from(s.ty.bytes())) {
                    return None;
                }
            }
            // An intervening store must also be disjoint from every packed load
            // that moves earlier to `emit`.
            if is_store && pp >= self.emit {
                let tloads = self.tloads.clone();
                for &(li, lp, ref la, le) in &tloads {
                    if lp > pp && !self.mem_disjoint(i, &il, isz, li, la, le) {
                        return None;
                    }
                }
            }
        }
        // Packed loads vs member stores. The vector load reads at `emit`
        // — before the vector store — so a member store that may overlap
        // a packed load must postdate it (`load acc[k]; fma; store
        // acc[k]` reads the pre-store bytes either way). A member store
        // *after* the load is safe for the tree, but the scalar load
        // inst left behind would then read post-vstore bytes — it must
        // die with the tree. Disjoint pairs need nothing.
        let mut dead: Option<FxHashSet<Inst>> = None;
        let tloads = self.tloads.clone();
        for &(li, lp, ref la, le) in &tloads {
            for s in run {
                let se = i64::from(s.ty.bytes());
                let sl: Lin = (s.key.clone(), s.off);
                if self.mem_disjoint(li, la, le, s.inst, &sl, se) {
                    continue;
                }
                if s.pos < lp {
                    return None;
                }
                if lp > self.emit {
                    let d = dead.get_or_insert_with(|| self.dead_tree(&extracted_insts));
                    if !d.contains(&li) {
                        return None;
                    }
                }
            }
        }
        // Writer check between the earliest packed load and the emit point:
        // intervening stores provably disjoint from all packed loads are safe.
        if self.min_load != usize::MAX {
            for pp in self.min_load + 1..self.emit {
                let i = self.insts[pp];
                if self.members.contains(&i) || !writer(self.func, i) {
                    continue;
                }
                let Some((il, isz, true)) = self.inst_lin(i) else {
                    return None;
                };
                for &(li, lp, ref la, le) in &tloads {
                    if lp < pp && !self.mem_disjoint(i, &il, isz, li, la, le) {
                        return None;
                    }
                }
            }
        }
        let lanes = vals.len() as u32;
        Some((p, run[0].ty.by(lanes)?, extracts))
    }

    /// `PLIRON_SLP_WIDEN2`: pack a 32-byte (`2 * lanes`) operand tree whose
    /// leaves include at least one half-width widening (`uextend`/`sextend` of
    /// `i8->i16`, `i16->i32`, `i32->i64` into one 128-bit narrow vector).
    fn pack_pair(&mut self, vals: &[Value], depth: usize) -> Option<(PairPack, bool)> {
        if depth > MAX_DEPTH {
            return None;
        }
        let vals: Vec<Value> = vals
            .iter()
            .map(|&v| self.func.dfg.resolve_aliases(v))
            .collect();
        let half = vals.len() / 2;
        if vals.iter().all(|&v| v == vals[0]) && self.avail(vals[0]) {
            return Some((PairPack::Splat(vals[0]), false));
        }
        if let (Some(lo), Some(hi)) = (
            pack_vconst(self.func, &vals[..half]),
            pack_vconst(self.func, &vals[half..]),
        ) {
            return Some((PairPack::VConstPair(lo, hi), false));
        }
        let snap = (self.tloads.len(), self.tree.clone(), self.min_load);
        let reset = |s: &mut Self| {
            s.tloads.truncate(snap.0);
            s.tree = snap.1.clone();
            s.min_load = snap.2;
        };
        // Two contiguous 128-bit vector loads.
        if let Some(lp) = self.pack_pair_loads(&vals) {
            return Some((lp, false));
        }
        reset(self);
        // Half-width widening (`uextend`/`sextend`) from one 128-bit narrow vector.
        if let Some(wp) = self.pack_pair_widen(&vals, depth) {
            return Some((wp, true));
        }
        reset(self);
        // Isomorphic lane-wise op applied across both halves.
        let mut insts = Vec::with_capacity(vals.len());
        let (mut op, mut ty) = (None, None);
        for &v in &vals {
            let (inst, _) = self.inst_in_block(v)?;
            let o = self.func.dfg.insts[inst].opcode();
            let t = self.func.dfg.value_type(v);
            match (op, ty) {
                (None, None) if vecable(o) => {
                    op = Some(o);
                    ty = Some(t);
                }
                (Some(o0), Some(t0)) if o0 == o && t0 == t => {}
                _ => {
                    reset(self);
                    return None;
                }
            }
            insts.push(inst);
        }
        let op = op?;
        let nargs = self.func.dfg.inst_args(insts[0]).len();
        let mut args = Vec::with_capacity(nargs);
        let mut any_widen = false;
        for j in 0..nargs {
            let col: Vec<Value> = insts
                .iter()
                .map(|&i| self.func.dfg.resolve_aliases(self.func.dfg.inst_args(i)[j]))
                .collect();
            let Some((ap, w)) = self.pack_pair(&col, depth + 1) else {
                reset(self);
                return None;
            };
            any_widen |= w;
            args.push(ap);
        }
        self.tree.extend(insts.iter().copied());
        Some((PairPack::Op { op, args }, any_widen))
    }

    fn pack_pair_loads(&mut self, vals: &[Value]) -> Option<PairPack> {
        let n = vals.len();
        let mut first = None;
        let mut esz = 0i64;
        let mut flags = None;
        for (i, &v) in vals.iter().enumerate() {
            let (inst, ipos, arg, imm_off, fl, ty, extra) = self.load_lane(v)?;
            let e = i64::from(ty.bytes());
            match (esz, flags) {
                (0, None) => {
                    esz = e;
                    flags = Some(fl);
                }
                _ if esz == e && flags == Some(fl) => {}
                _ => return None,
            }
            let (key, koff) = lin(self.func, arg)?;
            let off = koff + imm_off;
            match first {
                None => first = Some((arg, imm_off, key.clone(), off)),
                Some((_, _, ref k0, o0)) if *k0 == key && off == o0 + i as i64 * esz => {}
                _ => return None,
            }
            self.tloads.push((inst, ipos, (key, off), e));
            self.tree.extend(extra);
            self.min_load = self.min_load.min(ipos);
        }
        if esz * n as i64 != 32 {
            return None;
        }
        let (arg, imm, _, _) = first?;
        i32::try_from(imm).ok()?;
        i32::try_from(imm.checked_add(16)?).ok()?;
        if !self.avail(arg) {
            return None;
        }
        Some(PairPack::LoadPair {
            base: arg,
            off: imm,
            flags: flags?,
        })
    }

    fn pack_pair_widen(&mut self, vals: &[Value], depth: usize) -> Option<PairPack> {
        let dst_ty = self.func.dfg.value_type(vals[0]);
        if !dst_ty.is_int() || dst_ty.is_vector() || !matches!(dst_ty.bytes(), 2 | 4 | 8) {
            return None;
        }
        let mut insts = Vec::with_capacity(vals.len());
        let mut srcs = Vec::with_capacity(vals.len());
        let mut signed = None;
        let mut src_ty = None;
        for &v in vals {
            if self.func.dfg.value_type(v) != dst_ty {
                return None;
            }
            let (inst, _) = self.inst_in_block(v)?;
            let InstructionData::Unary {
                opcode: op @ (Opcode::Uextend | Opcode::Sextend),
                arg,
            } = self.func.dfg.insts[inst]
            else {
                return None;
            };
            let is_signed = op == Opcode::Sextend;
            let a = self.func.dfg.resolve_aliases(arg);
            let st = self.func.dfg.value_type(a);
            if st.is_vector() || !st.is_int() || st.bits() * 2 != dst_ty.bits() {
                return None;
            }
            match (signed, src_ty) {
                (None, None) => {
                    signed = Some(is_signed);
                    src_ty = Some(st);
                }
                (Some(s0), Some(t0)) if s0 == is_signed && t0 == st => {}
                _ => return None,
            }
            insts.push(inst);
            srcs.push(a);
        }
        let narrow_vt = src_ty?.by(vals.len() as u32)?;
        if narrow_vt.bytes() != 16 {
            return None;
        }
        let inner = self.pack(&srcs, depth + 1)?;
        let (_, ngathers) = pack_ops_gathers(&inner);
        if ngathers > 0 {
            return None;
        }
        self.tree.extend(insts.iter().copied());
        Some(PairPack::Widen {
            inner,
            narrow_vt,
            signed: signed?,
        })
    }

    fn analyze_pair(mut self, run: &[&StoreInfo]) -> Option<(PairPack, Type)> {
        let vals: Vec<Value> = run
            .iter()
            .map(|s| self.func.dfg.resolve_aliases(s.val))
            .collect();
        // Require every stored value to be consumed only by the group stores.
        for &v in &vals {
            if self.uses.iter(v.index()).any(|u| !self.members.contains(&u)) {
                return None;
            }
        }
        if !self.avail(run[0].arg) {
            return None;
        }
        let (p, has_widen) = self.pack_pair(&vals, 0)?;
        if !has_widen {
            return None;
        }
        let first_pos = run.iter().map(|s| s.pos).min().unwrap();
        let last_pos = run.iter().map(|s| s.pos).max().unwrap();
        for pp in first_pos + 1..last_pos {
            let i = self.insts[pp];
            if self.members.contains(&i) || !side_effecting(self.func, i) {
                continue;
            }
            if self.tloads.iter().any(|&(t, ..)| t == i) {
                continue;
            }
            let Some((il, isz, is_store)) = self.inst_lin(i) else {
                return None;
            };
            for s in run {
                let sl: Lin = (s.key.clone(), s.off);
                if !self.mem_disjoint(i, &il, isz, s.inst, &sl, i64::from(s.ty.bytes())) {
                    return None;
                }
            }
            if is_store && pp >= self.emit {
                let tloads = self.tloads.clone();
                for &(li, lp, ref la, le) in &tloads {
                    if lp > pp && !self.mem_disjoint(i, &il, isz, li, la, le) {
                        return None;
                    }
                }
            }
        }
        let empty_ext: FxHashSet<Inst> = FxHashSet::default();
        let mut dead: Option<FxHashSet<Inst>> = None;
        let tloads = self.tloads.clone();
        for &(li, lp, ref la, le) in &tloads {
            for s in run {
                let se = i64::from(s.ty.bytes());
                let sl: Lin = (s.key.clone(), s.off);
                if self.mem_disjoint(li, la, le, s.inst, &sl, se) {
                    continue;
                }
                if s.pos < lp {
                    return None;
                }
                if lp > self.emit {
                    let d = dead.get_or_insert_with(|| self.dead_tree(&empty_ext));
                    if !d.contains(&li) {
                        return None;
                    }
                }
            }
        }
        if self.min_load != usize::MAX {
            for pp in self.min_load + 1..self.emit {
                let i = self.insts[pp];
                if self.members.contains(&i) || !writer(self.func, i) {
                    continue;
                }
                let Some((il, isz, true)) = self.inst_lin(i) else {
                    return None;
                };
                for &(li, lp, ref la, le) in &tloads {
                    if lp < pp && !self.mem_disjoint(i, &il, isz, li, la, le) {
                        return None;
                    }
                }
            }
        }
        let half_lanes = (vals.len() / 2) as u32;
        Some((p, run[0].ty.by(half_lanes)?))
    }
}

/// `PLIRON_SLP_WIDEN2`: 32-byte (2-vector) packed store tree with half-width
/// widening (`i8x16 -> 2x i16x8`, `i16x8 -> 2x i32x4`, `i32x4 -> 2x i64x2`).
enum PairPack {
    LoadPair {
        base: Value,
        off: i64,
        flags: MemFlagsData,
    },
    Widen {
        inner: Pack,
        narrow_vt: Type,
        signed: bool,
    },
    Splat(Value),
    VConstPair(Vec<u8>, Vec<u8>),
    Op {
        op: Opcode,
        args: Vec<PairPack>,
    },
}

fn emit_pair(pos: &mut FuncCursor, vt: Type, p: &PairPack) -> (Value, Value) {
    match p {
        PairPack::LoadPair { base, off, flags } => {
            let fl = wide_flags(*flags);
            let lo = pos.ins().load(vt, fl, *base, *off as i32);
            let hi = pos.ins().load(vt, fl, *base, (*off + 16) as i32);
            (lo, hi)
        }
        PairPack::Widen {
            inner,
            narrow_vt,
            signed,
        } => {
            let v = emit_pack(pos, *narrow_vt, inner, None);
            if *signed {
                (pos.ins().swiden_low(v), pos.ins().swiden_high(v))
            } else {
                (pos.ins().uwiden_low(v), pos.ins().uwiden_high(v))
            }
        }
        PairPack::Splat(val) => {
            let v = pos.ins().splat(vt, *val);
            (v, v)
        }
        PairPack::VConstPair(lo_b, hi_b) => {
            let lh = pos.func.dfg.constants.insert(lo_b.clone().into());
            let hh = pos.func.dfg.constants.insert(hi_b.clone().into());
            (pos.ins().vconst(vt, lh), pos.ins().vconst(vt, hh))
        }
        PairPack::Op { op, args } => {
            let mut lo_args = SmallVec::<[Value; 3]>::with_capacity(args.len());
            let mut hi_args = SmallVec::<[Value; 3]>::with_capacity(args.len());
            for a in args {
                let (l, h) = emit_pair(pos, vt, a);
                lo_args.push(l);
                hi_args.push(h);
            }
            (emit_op(pos, *op, &lo_args), emit_op(pos, *op, &hi_args))
        }
    }
}

/// Pack lane-wise scalar inst trees feeding adjacent stores into vector ops.
pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
    x64: bool,
) -> usize {
    run_inner(func, an, na, simd, x64, !x64, !x64, true)
}

/// Same as [`run`], with explicit `cmp64` (whether 64-bit vector integer
/// compares are cheap on the target ISA).
pub fn run_with(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
    x64: bool,
    cmp64: bool,
) -> usize {
    run_inner(func, an, na, simd, x64, cmp64, !x64, true)
}

/// Same as [`run_with`], with explicit `allow_fpromote_f16` (AArch64 NEON
/// `fvpromote_f16`; false on x64 and wasm).
pub fn run_with_fpromote(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
    x64: bool,
    cmp64: bool,
    allow_fpromote_f16: bool,
) -> usize {
    run_inner(func, an, na, simd, x64, cmp64, allow_fpromote_f16, true)
}

/// Store-seeded half of [`run`] only (no xpack): cheap post-`mergechain`
/// sweep for unrolled straight-line array ops whose blocks just merged.
pub fn run_stores(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
    x64: bool,
) -> usize {
    run_inner(func, an, na, simd, x64, !x64, !x64, false)
}

/// Same as [`run_stores`], with explicit `allow_fpromote_f16`.
pub fn run_stores_with_fpromote(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
    x64: bool,
    allow_fpromote_f16: bool,
) -> usize {
    run_inner(func, an, na, simd, x64, !x64, allow_fpromote_f16, false)
}

fn run_inner(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    simd: bool,
    x64: bool,
    cmp64: bool,
    allow_fpromote_f16: bool,
    do_xpack: bool,
) -> usize {
    // This is the first owned pass after the if-conversion point where the
    // scalar enum-offset chains are fully exposed. The rewrite is target
    // independent, but it is deliberately hosted here (rather than in the
    // SIMD matcher) so it also runs when vector packing is unavailable.
    let select_chains = crate::vecsel::merge_nested_eq_selects(func);
    if !simd {
        return select_chains;
    }
    // `PLIRON_SLP_ACC`: loop-carried lane accumulators, ahead of the
    // store-seeded packs (their exits' scalar stores become packable).
    // Skip `run_acc` (and its `cfg_dt` + `acc_loops` walk) on loop-free fns.
    let acc = if acc_on() && an.shape_bits(func) & crate::pipeline::shape::LOOPS != 0 {
        run_acc(func, an, na, x64, cmp64)
    } else {
        0
    };
    if acc > 0 {
        // The lanes' scalar trees (loads, multiplies) are dead now.
        crate::jumpthread::remove_dead_insts(func, true);
        an.invalidate(func);
    }
    let mut changed = select_chains
        + acc
        + if !do_xpack && x64 && pliron_cfg::env_is("PLIRON_AVX2_YMM", "1") {
            crate::vecsel::forward_wide_const_loads(func)
        } else {
            0
        };
    // `try_block` only packs `>= 2` scalar `notrap` `Opcode::Store`s in a
    // single block (1/2/4/8-byte). When absent, skip `try_block` (and
    // skip `cfg_dt`/`PosMap`/`TakenMap` too when `xpack` won't run),
    // while still running `vectorize_i32x4_blockparam_gathers` and
    // `pair_inv_stores` below.
    let has_store_pair = func.layout.blocks().any(|b| {
        let mut sc = 0u32;
        for i in func.layout.block_insts(b) {
            if let InstructionData::Store {
                opcode: Opcode::Store,
                args,
                flags,
                ..
            } = func.dfg.insts[i]
                && func.dfg.mem_flags[flags].notrap()
            {
                let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
                if !ty.is_vector() && matches!(ty.bytes(), 1 | 2 | 4 | 8) {
                    sc += 1;
                    if sc >= 2 {
                        return true;
                    }
                }
            }
        }
        false
    });
    let run_xpack = do_xpack && crate::pass_enabled("PLIRON_XPACK");
    if has_store_pair || run_xpack {
        // The use index comes from `Analysis::uses` — one function walk per
        // IR version shared by every pass that wants one, fetched lazily on
        // the first candidate run (most functions have no adjacent-store
        // group, so even the shared build is skipped there). `dead`
        // tombstones insts removed since the snapshot — it persists across
        // `uses` resets because a fresh `an.uses` may hand back the same
        // stale snapshot (removals don't change `num_insts`).
        let dead_set = std::cell::RefCell::new(FxHashSet::default());
        let mut uses: Option<Uses> = None;
        an.cfg_dt(func);
        // Re-borrow shared so `an.uses()` can run while `domtree` is held.
        let an = &*an;
        let domtree = an.domtree();
        // Per-inst dense marks shared across blocks — see `PosMap`.
        let mut pos = PosMap::new(func);
        let mut taken = TakenMap::new(func);
        // Per-block scan buffers reused across blocks — clears keep
        // capacity, so a corpus of store-free blocks costs no allocs.
        let mut insts_buf: Vec<Inst> = Vec::new();
        let mut stores_buf: Vec<StoreInfo> = Vec::new();
        let mut ps: Option<(VMap<Value>, FxHashSet<crate::loadfwd::Root>)> = None;
        if has_store_pair {
            for block in func.layout.blocks().collect::<Vec<_>>() {
                changed += try_block(
                    func,
                    domtree,
                    an,
                    &mut uses,
                    &dead_set,
                    na,
                    &mut ps,
                    block,
                    x64,
                    allow_fpromote_f16,
                    &mut pos,
                    &mut taken,
                    &mut insts_buf,
                    &mut stores_buf,
                );
            }
            // try_block's emits aren't recorded in the index (its own checks
            // never consult them — lane values are scalars it could re-pack,
            // bases are checked by domination, not use lists). Dropping the
            // snapshot just re-fetches the shared one; `dead` persists.
            if changed > 0 {
                uses = None;
                ps = None;
            }
        }
        if run_xpack {
            // `param_src` walks the whole function (CFG + param alias
            // facts); xpack's applies never touch block params, so one
            // map serves every block — built on the first block that
            // reaches the plan stage, not for every `slp` call.
            for block in func.layout.blocks().collect::<Vec<_>>() {
                changed += xpack_block(
                    func,
                    &domtree,
                    an,
                    na,
                    block,
                    &mut uses,
                    &dead_set,
                    &mut ps,
                    x64,
                    &mut pos,
                    &mut taken,
                );
            }
        }
    }
    if !pliron_cfg::env_is("PLIRON_SLP_BPVEC", "0") {
        changed += vectorize_i32x4_blockparam_gathers(func);
    }
    if pliron_cfg::env_is("PLIRON_SLP_PAIR_INV", "1") {
        changed += pair_inv_stores(func);
    }
    if changed > 0 {
        crate::jumpthread::remove_dead_insts(func, false);
    }
    changed
}

/// Pack repeated adjacent pairs of `notrap` 8-byte scalar stores (`f64`/`i64`)
/// whose values are both defined outside the block into 128-bit vector stores
/// sharing one `splat` (+ `insertlane` when the lanes differ), default-off
/// (`PLIRON_SLP_PAIR_INV=1`). Targets `SpecFromElem::from_elem` for
/// `Complex<f64>` (`16` scalar `movsd`s -> `1` `unpcklpd` + `8` `movupd`s).
fn pair_inv_stores(func: &mut Function) -> usize {
    use cranelift_codegen::ir::{types, Endianness};

    let def_outside = |func: &Function, b: Block, v: Value| -> bool {
        match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
            ValueDef::Result(di, _) => func.layout.inst_block(di) != Some(b),
            ValueDef::Param(pb, _) => pb != b,
            _ => false,
        }
    };

    struct Pair {
        s0: Inst,
        s1: Inst,
        base: Value,
        off: i32,
        flags: cranelift_codegen::ir::MemFlagsData,
    }

    let mut total = 0usize;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        let mut groups: FxHashMap<(Type, Value, Value), Vec<Pair>> = FxHashMap::default();
        let mut idx = 0usize;
        while idx < insts.len() {
            let s0 = insts[idx];
            let InstructionData::Store {
                opcode: Opcode::Store,
                args: args0,
                flags: f0,
                offset: imm0,
            } = func.dfg.insts[s0]
            else {
                idx += 1;
                continue;
            };
            let fd0 = func.dfg.mem_flags[f0];
            if !fd0.notrap() || fd0.explicit_endianness() == Some(Endianness::Big) {
                idx += 1;
                continue;
            }
            let v0 = func.dfg.resolve_aliases(args0[0]);
            let ty = func.dfg.value_type(v0);
            if ty != types::F64 && ty != types::I64 {
                idx += 1;
                continue;
            }
            if !def_outside(func, b, v0) {
                idx += 1;
                continue;
            }
            // Scan forward to the next memory/side-effect/control instruction.
            let mut j = idx + 1;
            let mut s1_opt = None;
            while j < insts.len() {
                let cand = insts[j];
                let op = func.dfg.insts[cand].opcode();
                if op == Opcode::Store {
                    s1_opt = Some((j, cand));
                    break;
                }
                if op.can_load()
                    || op.can_store()
                    || op.is_call()
                    || op.other_side_effects()
                    || op.can_trap()
                    || op.is_branch()
                    || op.is_terminator()
                {
                    break;
                }
                j += 1;
            }
            let Some((j, s1)) = s1_opt else {
                idx += 1;
                continue;
            };
            let InstructionData::Store {
                opcode: Opcode::Store,
                args: args1,
                flags: f1,
                offset: imm1,
            } = func.dfg.insts[s1]
            else {
                idx += 1;
                continue;
            };
            let fd1 = func.dfg.mem_flags[f1];
            if !fd1.notrap()
                || fd1.explicit_endianness() == Some(Endianness::Big)
                || fd1.explicit_endianness() != fd0.explicit_endianness()
            {
                idx = j;
                continue;
            }
            let v1 = func.dfg.resolve_aliases(args1[0]);
            if func.dfg.value_type(v1) != ty || !def_outside(func, b, v1) {
                idx = j;
                continue;
            }
            let (base0, boff0) = base_off(func, args0[1]);
            let (base1, boff1) = base_off(func, args1[1]);
            let off0 = boff0 + i64::from(i32::from(imm0));
            let off1 = boff1 + i64::from(i32::from(imm1));
            let (lo, hi, v_lo, v_hi, base, off) = if base0 == base1 && off1 == off0.wrapping_add(8) {
                let Ok(off32) = i32::try_from(off0) else {
                    idx = j;
                    continue;
                };
                (s0, s1, v0, v1, base0, off32)
            } else if base0 == base1 && off0 == off1.wrapping_add(8) {
                let Ok(off32) = i32::try_from(off1) else {
                    idx = j;
                    continue;
                };
                (s0, s1, v1, v0, base0, off32)
            } else {
                idx = j;
                continue;
            };
            let _ = (lo, hi);
            let flags = fd0.with_aligned(false);
            groups
                .entry((ty, v_lo, v_hi))
                .or_default()
                .push(Pair { s0, s1, base, off, flags });
            idx = j + 1;
        }
        for ((ty, v_lo, v_hi), pairs) in groups {
            // Two distinct lanes require a `splat + insertlane` setup (2 ops),
            // so `>= 3` pairs guarantees strictly fewer ops even without LICM.
            if pairs.len() < 2 || (v_lo != v_hi && pairs.len() < 3) {
                continue;
            }
            let vt = if ty == types::F64 {
                types::F64X2
            } else {
                types::I64X2
            };
            // Insert the shared vector right before the first pair's second
            // store; `v_lo` and `v_hi` are defined outside `b`.
            let vec_v = {
                let mut cur = FuncCursor::new(func).at_inst(pairs[0].s1);
                let sv = cur.ins().splat(vt, v_lo);
                if v_hi == v_lo {
                    sv
                } else {
                    cur.ins().insertlane(sv, v_hi, 1)
                }
            };
            for pr in pairs {
                let mut cur = FuncCursor::new(func).at_inst(pr.s1);
                cur.ins().store(pr.flags, vec_v, pr.base, pr.off);
                func.layout.remove_inst(pr.s0);
                func.layout.remove_inst(pr.s1);
                total += 1;
            }
        }
    }
    total
}

/// Vectorize 4-lane `i32x4` `splat`+`insertlane` gathers of distinct `i32`
/// block parameters when every predecessor edge passes either 4 contiguous
/// little-endian `load.i32 notrap` values (`base + off + 4*k`) or 4 `iconst.i32`
/// constants. Eliminates the 16-GPR block-parameter merge bottleneck and 4-lane
/// scalar-to-XMM gathers in `tiny_skia`'s `load_dst_tail` / `source_over_rgba_tail`.
fn vectorize_i32x4_blockparam_gathers(func: &mut Function) -> usize {
    use cranelift_codegen::ir::{types, BlockArg, ConstantData, Endianness};

    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let has_4_i32_params = func.layout.blocks().any(|b| {
        b != entry
            && func
                .dfg
                .block_params(b)
                .iter()
                .filter(|&&p| func.dfg.value_type(p) == types::I32)
                .count()
                >= 4
    });
    if !has_4_i32_params {
        return 0;
    }

    #[derive(Clone, Copy)]
    struct InEdge {
        pred_block: Block,
        pred_inst: Inst,
        slot: u8,
    }

    let mut incoming: FxHashMap<Block, Vec<InEdge>> = FxHashMap::default();
    let mut disqualified: FxHashSet<Block> = FxHashSet::default();
    disqualified.insert(entry);

    for pred_block in func.layout.blocks() {
        let Some(last) = func.layout.last_inst(pred_block) else {
            continue;
        };
        match func.dfg.insts[last] {
            InstructionData::Jump { destination, .. } => {
                let target = destination.block(&func.dfg.value_lists);
                if target == pred_block {
                    disqualified.insert(target);
                } else {
                    incoming.entry(target).or_default().push(InEdge {
                        pred_block,
                        pred_inst: last,
                        slot: 0,
                    });
                }
            }
            InstructionData::Brif {
                blocks: [b0, b1], ..
            } => {
                let t0 = b0.block(&func.dfg.value_lists);
                let t1 = b1.block(&func.dfg.value_lists);
                if t0 == t1 {
                    disqualified.insert(t0);
                } else {
                    for (slot, target) in [(0u8, t0), (1u8, t1)] {
                        if target == pred_block {
                            disqualified.insert(target);
                        } else {
                            incoming.entry(target).or_default().push(InEdge {
                                pred_block,
                                pred_inst: last,
                                slot,
                            });
                        }
                    }
                }
            }
            _ => {
                for bc in func.dfg.insts[last]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    disqualified.insert(bc.block(&func.dfg.value_lists));
                }
            }
        }
    }

    enum EdgePlan {
        Const([u32; 4]),
        Load {
            at_inst: Inst,
            base: Value,
            offset: i32,
            flags: MemFlagsData,
        },
    }

    let mut total_vectorized = 0usize;
    let mut touched_blocks: Vec<(Block, FxHashSet<Value>)> = Vec::new();
    let blocks: Vec<Block> = func.layout.blocks().collect();

    for block in blocks {
        if disqualified.contains(&block) {
            continue;
        }
        let Some(edges) = incoming.get(&block) else {
            continue;
        };
        if edges.is_empty() {
            continue;
        }
        let params: Vec<Value> = func.dfg.block_params(block).to_vec();
        if params.len() < 4 {
            continue;
        }
        let mut param_idx: FxHashMap<Value, usize> = FxHashMap::default();
        for (i, &p) in params.iter().enumerate() {
            if func.dfg.value_type(p) == types::I32 {
                param_idx.insert(p, i);
            }
        }
        if param_idx.len() < 4 {
            continue;
        }

        // Match `insertlane(insertlane(insertlane(splat.i32x4(p0), p1, 1), p2, 2), p3, 3)`
        // inside `block`, grouping all gathers that share `[idx0, idx1, idx2, idx3]`.
        let mut groups: Vec<([usize; 4], Vec<(Inst, Value)>)> = Vec::new();
        let mut group_map: FxHashMap<[usize; 4], usize> = FxHashMap::default();

        for inst3 in func.layout.block_insts(block) {
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                imm: 3,
                args: [v_in2, lane3],
            } = func.dfg.insts[inst3]
            else {
                continue;
            };
            let res3 = func.dfg.first_result(inst3);
            if func.dfg.value_type(res3) != types::I32X4 {
                continue;
            }
            let Some(&idx3) = param_idx.get(&func.dfg.resolve_aliases(lane3)) else {
                continue;
            };
            let ValueDef::Result(inst2, 0) = func.dfg.value_def(func.dfg.resolve_aliases(v_in2))
            else {
                continue;
            };
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                imm: 2,
                args: [v_in1, lane2],
            } = func.dfg.insts[inst2]
            else {
                continue;
            };
            let Some(&idx2) = param_idx.get(&func.dfg.resolve_aliases(lane2)) else {
                continue;
            };
            let ValueDef::Result(inst1, 0) = func.dfg.value_def(func.dfg.resolve_aliases(v_in1))
            else {
                continue;
            };
            let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                imm: 1,
                args: [v_in0, lane1],
            } = func.dfg.insts[inst1]
            else {
                continue;
            };
            let Some(&idx1) = param_idx.get(&func.dfg.resolve_aliases(lane1)) else {
                continue;
            };
            let ValueDef::Result(inst0, 0) = func.dfg.value_def(func.dfg.resolve_aliases(v_in0))
            else {
                continue;
            };
            let InstructionData::Unary {
                opcode: Opcode::Splat,
                arg: lane0,
            } = func.dfg.insts[inst0]
            else {
                continue;
            };
            if func.dfg.value_type(func.dfg.first_result(inst0)) != types::I32X4 {
                continue;
            }
            let Some(&idx0) = param_idx.get(&func.dfg.resolve_aliases(lane0)) else {
                continue;
            };
            if idx0 == idx1
                || idx0 == idx2
                || idx0 == idx3
                || idx1 == idx2
                || idx1 == idx3
                || idx2 == idx3
            {
                continue;
            }
            let key = [idx0, idx1, idx2, idx3];
            let g = *group_map.entry(key).or_insert_with(|| {
                let id = groups.len();
                groups.push((key, Vec::new()));
                id
            });
            groups[g].1.push((inst3, res3));
        }

        if groups.is_empty() {
            continue;
        }

        // Cache instruction positions per predecessor block lazily.
        let mut pred_cache: FxHashMap<Block, (Vec<Inst>, FxHashMap<Inst, usize>)> =
            FxHashMap::default();
        let mut replaced_params: FxHashSet<Value> = FxHashSet::default();

        for (idxs, gathers) in groups {
            let mut plans: Vec<EdgePlan> = Vec::with_capacity(edges.len());
            let mut ok = true;

            for edge in edges {
                let bc = match &func.dfg.insts[edge.pred_inst] {
                    InstructionData::Jump { destination, .. } => *destination,
                    InstructionData::Brif { blocks, .. } => blocks[edge.slot as usize],
                    _ => {
                        ok = false;
                        break;
                    }
                };
                if bc.len(&func.dfg.value_lists) <= *idxs.iter().max().unwrap() {
                    ok = false;
                    break;
                }
                let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
                let mut lane_vals = [Value::from_u32(0); 4];
                for k in 0..4 {
                    let BlockArg::Value(v) = args[idxs[k]] else {
                        ok = false;
                        break;
                    };
                    lane_vals[k] = func.dfg.resolve_aliases(v);
                }
                if !ok {
                    break;
                }

                // Case A: all 4 incoming values are `iconst.i32`.
                let mut const_words = [0u32; 4];
                let mut all_const = true;
                for k in 0..4 {
                    let v = lane_vals[k];
                    if func.dfg.value_type(v) == types::I32
                        && let Some(val) = iconst_val(func, v)
                    {
                        const_words[k] = val as u32;
                    } else {
                        all_const = false;
                        break;
                    }
                }
                if all_const {
                    plans.push(EdgePlan::Const(const_words));
                    continue;
                }

                // Case B: all 4 incoming values are contiguous `load.i32 notrap` in `pred_block`.
                let (p_insts, p_pos) = pred_cache.entry(edge.pred_block).or_insert_with(|| {
                    let list: Vec<Inst> = func.layout.block_insts(edge.pred_block).collect();
                    let map: FxHashMap<Inst, usize> =
                        list.iter().copied().enumerate().map(|(i, inst)| (inst, i)).collect();
                    (list, map)
                });

                let mut first = None;
                let mut common_flags = None;
                let mut min_pos = usize::MAX;
                let mut max_pos = 0usize;
                let mut load_ok = true;

                for k in 0..4 {
                    let v = lane_vals[k];
                    if func.dfg.value_type(v) != types::I32 {
                        load_ok = false;
                        break;
                    }
                    let ValueDef::Result(ld_inst, 0) = func.dfg.value_def(v) else {
                        load_ok = false;
                        break;
                    };
                    let Some(&lpos) = p_pos.get(&ld_inst) else {
                        load_ok = false;
                        break;
                    };
                    let InstructionData::Load {
                        opcode: Opcode::Load,
                        arg,
                        offset,
                        flags: f,
                    } = func.dfg.insts[ld_inst]
                    else {
                        load_ok = false;
                        break;
                    };
                    let fl = func.dfg.mem_flags[f];
                    if !fl.notrap() || fl.explicit_endianness() == Some(Endianness::Big) {
                        load_ok = false;
                        break;
                    }
                    match common_flags {
                        None => common_flags = Some(fl),
                        Some(f0) if f0 == fl => {}
                        _ => {
                            load_ok = false;
                            break;
                        }
                    }
                    let Some((lkey, koff)) = lin(func, arg) else {
                        load_ok = false;
                        break;
                    };
                    let total_off = koff + i64::from(offset);
                    match first {
                        None => first = Some((arg, i64::from(offset), lkey, total_off)),
                        Some((_, _, ref k0, o0))
                            if *k0 == lkey && total_off == o0 + (k as i64) * 4 => {}
                        _ => {
                            load_ok = false;
                            break;
                        }
                    }
                    min_pos = min_pos.min(lpos);
                    max_pos = max_pos.max(lpos);
                }

                if !load_ok {
                    ok = false;
                    break;
                }
                if (min_pos + 1..max_pos).any(|pp| writer(func, p_insts[pp])) {
                    ok = false;
                    break;
                }
                let (arg0, imm0, _, _) = first.unwrap();
                let arg0_avail = {
                    let val = func.dfg.resolve_aliases(arg0);
                    match func.dfg.value_def(val) {
                        ValueDef::Result(di, _) => p_pos.get(&di).is_none_or(|&dp| dp < max_pos),
                        ValueDef::Param(..) => true,
                        ValueDef::Union(..) => false,
                    }
                };
                let (base, offset) = if arg0_avail && let Ok(imm32) = i32::try_from(imm0) {
                    (arg0, imm32)
                } else {
                    ok = false;
                    break;
                };
                plans.push(EdgePlan::Load {
                    at_inst: p_insts[max_pos],
                    base,
                    offset,
                    flags: wide_flags(common_flags.unwrap()),
                });
            }

            if !ok {
                continue;
            }

            let v_vec = func.dfg.append_block_param(block, types::I32X4);
            for (edge, plan) in edges.iter().zip(plans) {
                let vec_arg = match plan {
                    EdgePlan::Const(words) => {
                        let mut bytes = [0u8; 16];
                        for (i, w) in words.into_iter().enumerate() {
                            bytes[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
                        }
                        let ch = func.dfg.constants.insert(ConstantData::from(&bytes[..]));
                        let mut cur = FuncCursor::new(func).at_inst(edge.pred_inst);
                        cur.ins().vconst(types::I32X4, ch)
                    }
                    EdgePlan::Load {
                        at_inst,
                        base,
                        offset,
                        flags,
                    } => {
                        let mut cur = FuncCursor::new(func).at_inst(at_inst);
                        cur.ins().load(types::I32X4, flags, base, offset)
                    }
                };
                let dfg = &mut func.dfg;
                match &mut dfg.insts[edge.pred_inst] {
                    InstructionData::Jump { destination, .. } => {
                        destination.append_argument(vec_arg, &mut dfg.value_lists);
                    }
                    InstructionData::Brif { blocks, .. } => {
                        blocks[edge.slot as usize]
                            .append_argument(vec_arg, &mut dfg.value_lists);
                    }
                    _ => unreachable!(),
                }
            }

            for (g_inst, g_res) in gathers {
                func.layout.remove_inst(g_inst);
                func.dfg.clear_results(g_inst);
                func.dfg.change_to_alias(g_res, v_vec);
                total_vectorized += 1;
            }
            for idx in idxs {
                replaced_params.insert(params[idx]);
            }
        }

        if !replaced_params.is_empty() {
            touched_blocks.push((block, replaced_params));
        }
    }

    if total_vectorized == 0 {
        return 0;
    }

    // Remove dead intermediate `insertlane`/`splat` chains before checking
    // whether the scalar `i32` block parameters are now completely unused.
    crate::jumpthread::remove_dead_insts(func, true);

    let mut used_vals: FxHashSet<Value> = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                used_vals.insert(func.dfg.resolve_aliases(v));
            }
        }
    }

    for (block, replaced_params) in touched_blocks {
        let Some(edges) = incoming.get(&block) else {
            continue;
        };
        let cur_params: Vec<Value> = func.dfg.block_params(block).to_vec();
        for (idx, p) in cur_params.into_iter().enumerate().rev() {
            if !replaced_params.contains(&p) || used_vals.contains(&p) {
                continue;
            }
            func.dfg.remove_block_param(p);
            for edge in edges {
                let dfg = &mut func.dfg;
                match &mut dfg.insts[edge.pred_inst] {
                    InstructionData::Jump { destination, .. } => {
                        destination.remove(idx, &mut dfg.value_lists);
                    }
                    InstructionData::Brif { blocks, .. } => {
                        blocks[edge.slot as usize].remove(idx, &mut dfg.value_lists);
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    crate::jumpthread::remove_dead_insts(func, true);
    total_vectorized
}

static XPACK_APPLIED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn xpack_limit() -> Option<usize> {
    static L: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *L.get_or_init(|| crate::env_get("PLIRON_XPACK_LIMIT").and_then(|v| v.parse().ok()))
}

// ============================ xpack ============================
//
// Seed on a pair of same-opcode scalar insts — adjacent components of one
// unrolled iteration or the same op in two adjacent iterations — and merge
// them into one 2-lane vector op. Operand columns pack like the store-seeded
// path, plus `Gather` (splat+insertlane) for unrelated scalars.
//
// Scheduling: the vector op emits just before the later lane inst. Uses of
// lane-0 results that sit earlier are sunk after the emit point: pure insts
// move freely, stores only across provably disjoint memory ops, and stores
// whose bytes are overwritten before any read drop dead.

/// A `(root, offset, size)` memory footprint for an access inst.
fn mem_range(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    i: Inst,
) -> Option<(crate::loadfwd::Root, i64, u32)> {
    match func.dfg.insts[i] {
        InstructionData::Load {
            opcode,
            arg,
            offset,
            ..
        } if matches!(
            opcode,
            Opcode::Load
                | Opcode::Uload8
                | Opcode::Sload8
                | Opcode::Uload16
                | Opcode::Sload16
                | Opcode::Uload32
                | Opcode::Sload32
        ) => {
            // Normalized root: a `noalias` scope name over a stack_addr
            // peels to the slot so `may_overlap` can't read a same-slot
            // `V`/`S` pair as disjoint.
            let (r, o) = crate::loadfwd::norm_root(func, ps, na, arg);
            let sz = match opcode {
                Opcode::Uload8 | Opcode::Sload8 => 1,
                Opcode::Uload16 | Opcode::Sload16 => 2,
                Opcode::Uload32 | Opcode::Sload32 => 4,
                _ => func.dfg.value_type(func.dfg.inst_results(i)[0]).bytes(),
            };
            Some((r, o + i64::from(i32::from(offset)), sz))
        }
        InstructionData::Store {
            opcode: Opcode::Store,
            args,
            offset,
            ..
        } => {
            let (r, o) = crate::loadfwd::norm_root(func, ps, na, args[1]);
            let sz = func.dfg.value_type(args[0]).bytes();
            Some((r, o + i64::from(i32::from(offset)), sz))
        }
        _ => None,
    }
}

/// Whether two `(root, offset, size)` footprints may alias.
fn may_overlap(
    a: (crate::loadfwd::Root, i64, u32),
    b: (crate::loadfwd::Root, i64, u32),
    iso: &FxHashSet<crate::loadfwd::Root>,
) -> bool {
    use crate::loadfwd::Root;
    match (a.0, b.0) {
        (Root::S(sa), Root::S(sb)) if sa != sb => return false,
        // A slot is disjoint from an untracked pointer only if its address
        // never escapes (`loadfwd::isolated`): a loop-carried block param
        // that `param_src` can't resolve may still point into it
        // (rustlantis seed 3938: xpack moved loads of `ss18` past stores
        // through such a param).
        (Root::S(_), Root::V(_)) if iso.contains(&a.0) => return false,
        (Root::V(_), Root::S(_)) if iso.contains(&b.0) => return false,
        (Root::S(_), Root::V(_)) | (Root::V(_), Root::S(_)) => return true,
        (Root::V(va), Root::V(vb)) if va != vb => return true,
        _ => {}
    }
    // Saturating: an overflowing end can only report more overlap.
    a.1 < b.1.saturating_add(i64::from(b.2)) && b.1 < a.1.saturating_add(i64::from(a.2))
}

/// `v` is the single result of an inst at `pos` in the block's inst list.
fn res_of(func: &Function, i: Inst) -> Option<Value> {
    let r = func.dfg.inst_results(i);
    (r.len() == 1).then(|| func.dfg.resolve_aliases(r[0]))
}

struct X<'a> {
    func: &'a Function,
    ps: &'a VMap<Value>,
    na: &'a FxHashSet<Value>,
    /// Roots whose address never escapes (`loadfwd::isolated`).
    iso: &'a FxHashSet<crate::loadfwd::Root>,
    domtree: &'a DominatorTree,
    pos: &'a PosMap,
    insts: &'a [Inst],
    block: Block,
    /// Emit point: layout position of the lane-1 (later) root inst.
    emit: usize,
    /// Member lane-inst pairs, in pack order.
    rows: Vec<(Inst, Inst)>,
    members: FxHashSet<Inst>,
    /// Merged vector-load footprints `(root, off, bytes)` for writer checks.
    loads: Vec<(crate::loadfwd::Root, i64, u32)>,
    min_load: usize,
    gathers: usize,
    splats: usize,
    /// Rows the profitability prune dropped back to gathers.
    pruned: FxHashSet<usize>,
    /// Member insts retained as scalar computation because some other column
    /// gathers/splats their result; they keep their args scalar too.
    keep: FxHashSet<Inst>,
    /// Identical columns `(a, b)` already packed, mapped to their `Op` row.
    colmap: FxHashMap<(Value, Value), usize>,
    /// `PLIRON_XPACK_DEBUG` — hoisted out of the `col` recursion where
    /// the env lookup was re-taken per node.
    dbg: bool,
}

impl X<'_> {
    fn def(&self, v: Value) -> Option<Inst> {
        let ValueDef::Result(inst, 0) = self.func.dfg.resolved_value_def(v) else {
            return None;
        };
        Some(inst)
    }

    /// `v` is defined in this block strictly before the emit point.
    fn before_emit(&self, v: Value) -> Option<Inst> {
        let i = self.def(v)?;
        (pos_get(self.pos, i).is_some_and(|p| p < self.emit)).then_some(i)
    }

    /// `a` and `b` are the same constant materialized twice (unroll copies
    /// duplicate `iconst`/`f64const` rather than sharing one value).
    fn same_const(&self, a: Value, b: Value) -> bool {
        let (ia, ib) = match (self.def(a), self.def(b)) {
            (Some(x), Some(y)) => (x, y),
            _ => return false,
        };
        match (&self.func.dfg.insts[ia], &self.func.dfg.insts[ib]) {
            (
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm: x,
                },
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm: y,
                },
            ) => x.bits() == y.bits(),
            (
                InstructionData::UnaryIeee64 {
                    opcode: Opcode::F64const,
                    imm: x,
                },
                InstructionData::UnaryIeee64 {
                    opcode: Opcode::F64const,
                    imm: y,
                },
            ) => x.bits() == y.bits(),
            (
                InstructionData::UnaryIeee32 {
                    opcode: Opcode::F32const,
                    imm: x,
                },
                InstructionData::UnaryIeee32 {
                    opcode: Opcode::F32const,
                    imm: y,
                },
            ) => x.bits() == y.bits(),
            _ => false,
        }
    }

    /// `v` can be read at the emit point.
    fn avail(&self, v: Value) -> bool {
        // PLIRON: pending candidates can outlive insts the scan itself
        // deleted — a tombstoned def is simply unavailable.
        let Some(def) = self.func.dfg.try_value_def(v) else {
            return false;
        };
        match def {
            ValueDef::Param(b, _) => self.domtree.block_dominates(b, self.block),
            ValueDef::Result(inst, _) => match self.func.layout.inst_block(inst) {
                None => false,
                Some(b) if b == self.block => {
                    pos_get(self.pos, inst).is_some_and(|p| p < self.emit)
                }
                Some(_) => self
                    .domtree
                    .try_dominates(inst, self.insts[self.emit], &self.func.layout),
            },
            ValueDef::Union(..) => false,
        }
    }

    /// Pack one operand column `[a, b]`; `depth` bounds recursion.
    fn col(&mut self, a: Value, b: Value, depth: usize) -> Option<Pack> {
        if depth > MAX_DEPTH {
            return None;
        }
        let (a, b) = (
            self.func.dfg.resolve_aliases(a),
            self.func.dfg.resolve_aliases(b),
        );
        if a == b || self.same_const(a, b) {
            self.splats += 1;
            return self.avail(a).then_some(Pack::Splat(a));
        }
        // An identical earlier column (e.g. the two operands of `dx*dx`)
        // reuses the vector its row already emits.
        if let Some(&r) = self.colmap.get(&(a, b)) {
            return Some(Pack::Dup(r));
        }
        // `extractlane(v,0)`/`extractlane(v,1)` of one earlier vector: the
        // column is `v` itself. This is what fuses sequential packs — a
        // consumer-side pack reuses the lanes a producer pack emitted
        // instead of gathering the extracted scalars back.
        let lane_of = |v: Value| -> Option<(Value, u8)> {
            let i = self.def(v)?;
            let InstructionData::BinaryImm8 {
                opcode: Opcode::Extractlane,
                imm,
                arg,
            } = self.func.dfg.insts[i]
            else {
                return None;
            };
            Some((arg, imm.into()))
        };
        let (la, lb) = (lane_of(a), lane_of(b));
        if let (Some((va, 0)), Some((vb, 1))) = (la, lb) {
            if va == vb
                && self
                    .func
                    .dfg
                    .value_type(a)
                    .by(2)
                    .is_some_and(|vt| vt == self.func.dfg.value_type(va))
                && self.avail(va)
            {
                return Some(Pack::Vec(va));
            }
            if self.dbg {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::slp",
                        "    xpack novec d{depth}: {a:?}/{b:?} va={va:?} vb={vb:?} samev={} avail={}",
                        va == vb,
                        self.avail(va)
                    )
                };
            }
        } else if self.dbg && (la.is_some() || lb.is_some()) {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::slp", "    xpack novec-lanes d{depth}: {a:?}={la:?} {b:?}={lb:?}")
            };
        }
        // A column may legitimately need a member's scalar result (e.g. the
        // `dx` shared by `dx*dx` and another row). Mark the producer to stay
        // alive as a scalar inst rather than rejecting the pack.
        for &v in &[a, b] {
            if let Some(d) = self.def(v)
                && self.members.contains(&d)
            {
                self.keep.insert(d);
            }
        }
        // Both loads of the same type: identical addresses splat, adjacent
        // merge, otherwise the lanes are an unrelated gather.
        if let (Some(ia), Some(ib)) = (self.before_emit(a), self.before_emit(b))
            && let (Some(ra), Some(rb)) = (
                mem_range(self.func, self.ps, self.na, ia),
                mem_range(self.func, self.ps, self.na, ib),
            )
            && matches!(
                self.func.dfg.insts[ia],
                InstructionData::Load {
                    opcode: Opcode::Load,
                    ..
                }
            )
            && matches!(
                self.func.dfg.insts[ib],
                InstructionData::Load {
                    opcode: Opcode::Load,
                    ..
                }
            )
        {
            let fa = self.func.dfg.mem_flags[self.func.dfg.insts[ia].memflags().unwrap()];
            let fb = self.func.dfg.mem_flags[self.func.dfg.insts[ib].memflags().unwrap()];
            if fa == fb && fa.notrap() && ra.0 == rb.0 && ra.2 == rb.2 {
                if ra.1 == rb.1 {
                    // Same address is the same value only if nothing
                    // writes those bytes between the two loads: record
                    // the footprint so the ld-order writer check covers
                    // it (fuzz seed 538: a store to `*p` between two
                    // `load p` lanes became `splat(first load)`).
                    self.min_load = self
                        .min_load
                        .min(pos_at(self.pos, ia))
                        .min(pos_at(self.pos, ib));
                    self.loads.push(ra);
                    self.splats += 1;
                    return Some(Pack::Splat(a));
                }
                if ra.1.checked_add(i64::from(ra.2)) == Some(rb.1) && (ra.2 == 4 || ra.2 == 8) {
                    self.min_load = self
                        .min_load
                        .min(pos_at(self.pos, ia))
                        .min(pos_at(self.pos, ib));
                    self.loads.push(ra);
                    self.loads.push(rb);
                    let InstructionData::Load { arg, offset, .. } = self.func.dfg.insts[ia] else {
                        unreachable!()
                    };
                    let (base, off) = base_off(self.func, arg);
                    let off = off + i64::from(offset);
                    i32::try_from(off).ok()?;
                    return Some(Pack::Load {
                        base,
                        off,
                        flags: fa,
                    });
                }
            }
            self.gathers += 1;
            return (self.avail(a) && self.avail(b)).then_some(Pack::Gather(vec![a, b]));
        }
        // Isomorphic ops: pack recursively. A failed attempt rolls back the
        // rows/members it pushed, then the column falls back to a gather.
        let dbg = self.dbg;
        if dbg
            && depth <= 6
            && let (da, db) = (self.def(a), self.def(b))
            && (da.is_none()
                || db.is_none()
                || self.func.dfg.insts[da.unwrap()].opcode()
                    == self.func.dfg.insts[db.unwrap()].opcode())
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::slp",
                    "    xpack col-enter d{depth}: {a:?}(def={da:?} pos={:?}) {b:?}(def={db:?} pos={:?}) emit={}",
                    da.and_then(|i| pos_get(self.pos, i)),
                    db.and_then(|i| pos_get(self.pos, i)),
                    self.emit
                )
            };
        }
        if let (Some(ia), Some(ib)) = (self.before_emit(a), self.before_emit(b)) {
            let oa = self.func.dfg.insts[ia].opcode();
            let ta = self.func.dfg.value_type(a);
            let tb = self.func.dfg.value_type(b);
            if oa == self.func.dfg.insts[ib].opcode()
                && ta == tb
                && vecable(oa)
                && !self.members.contains(&ia)
                && !self.members.contains(&ib)
            {
                let nargs = self.func.dfg.inst_args(ia).len();
                if nargs == self.func.dfg.inst_args(ib).len()
                    && self.func.dfg.inst_results(ia).len() == 1
                    && self.func.dfg.inst_results(ib).len() == 1
                {
                    let row = self.rows.len();
                    let n_loads = self.loads.len();
                    let min_load = self.min_load;
                    self.members.insert(ia);
                    self.members.insert(ib);
                    self.rows.push((ia, ib));
                    let mut args = Vec::with_capacity(nargs);
                    let mut ok = true;
                    for j in 0..nargs {
                        let (ca, cb) = (
                            self.func.dfg.inst_args(ia)[j],
                            self.func.dfg.inst_args(ib)[j],
                        );
                        match self.col(ca, cb, depth + 1) {
                            Some(p) => args.push(p),
                            None => {
                                if dbg {
                                    if pliron_cfg::tracing_on() {
                                        tracing::debug!(target: "pliron::slp",
                                            "    xpack col-rec d{depth}: {oa:?} arg{j} {ca:?}/{cb:?}"
                                        )
                                    };
                                }
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        self.colmap.insert((a, b), row);
                        return Some(Pack::Op { op: oa, args, row });
                    }
                    // Rolled-back rows own their `members` entries: the
                    // `!members.contains` guard above only ever inserts
                    // fresh insts, so remove just the truncated pairs
                    // instead of rebuilding the whole set.
                    for &(x, y) in &self.rows[row..] {
                        self.members.remove(&x);
                        self.members.remove(&y);
                    }
                    self.rows.truncate(row);
                    self.loads.truncate(n_loads);
                    self.min_load = min_load;
                    self.colmap.retain(|_, &mut r| r < row);
                }
                if dbg {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::slp",
                            "    xpack nopair d{depth}: {a:?}/{b:?} -> {:?}/{:?}",
                            self.func.dfg.insts[ia].opcode(),
                            self.func.dfg.insts[ib].opcode()
                        )
                    };
                }
            } else if dbg {
                let why = if oa != self.func.dfg.insts[ib].opcode() {
                    "op"
                } else if ta != tb {
                    "ty"
                } else if !vecable(oa) {
                    "vecable"
                } else {
                    "member"
                };
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::slp", "    xpack nopair-{why} d{depth}: {a:?}/{b:?} ({oa:?})")
                };
            }
        }
        self.gathers += 1;
        if dbg && !(self.avail(a) && self.avail(b)) {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::slp",
                    "    xpack gather-unavail: {a:?} (avail={}) {b:?} (avail={})",
                    self.avail(a),
                    self.avail(b)
                )
            };
        }
        (self.avail(a) && self.avail(b)).then_some(Pack::Gather(vec![a, b]))
    }

    /// Mark `p`'s row and every descendant row pruned: their lane insts stay
    /// scalar and must not join the member set.
    fn prune_rows(&mut self, p: &Pack) {
        if let Pack::Op { args, row, .. } = p {
            self.pruned.insert(*row);
            for a in args {
                self.prune_rows(a);
            }
        }
    }

    /// `(emitted insts, kept rows)` cost of a column/subtree, pruning `Op`
    /// subtrees whose vector form costs more than gathering the scalar
    /// results: an `Op` subtree emits `e` insts and deletes `2·n` scalars,
    /// while a gather emits 2 and keeps the scalars, so the subtree survives
    /// iff `e − 2n ≤ 2 + bonus`. `Sqrt`/`Fdiv` rows get a bonus — halving
    /// port pressure is worth insts.
    fn col_cost(&mut self, p: &mut Pack) -> (usize, usize) {
        match p {
            Pack::Splat(_) | Pack::VConst(_) | Pack::Load { .. } | Pack::ConstScalar(_, _) => (1, 0),
            Pack::Stride4U8ToU16 { .. } => (5, 0),
            Pack::FcvtU32x4ToU16x8 { .. } => (7, 0),
            Pack::U32ByteToU16x8 { .. } => (7, 0),
            Pack::WordBytesF32 { .. } => (5, 0),
            Pack::FpromoteF16 { .. } => (2, 0),
            Pack::Gather(_) => (2, 0),
            Pack::Vec(_) | Pack::Scalar(_) | Pack::AccParam | Pack::Ref(_) => (0, 0),
            Pack::ExtSplat { .. } => (2, 0),
            Pack::Def(_, inner) | Pack::Bitcast { inner, .. } => self.col_cost(inner),
            Pack::Icmp { a, b, .. } | Pack::Fcmp { a, b, .. } => {
                let (ea, na) = self.col_cost(a);
                let (eb, nb) = self.col_cost(b);
                (1 + ea + eb, na + nb)
            }
            Pack::Select { cond, t, f } => {
                let (ec, nc) = self.col_cost(cond);
                let (et, nt) = self.col_cost(t);
                let (ef, nf) = self.col_cost(f);
                (1 + ec + et + ef, nc + nt + nf)
            }
            Pack::Store2 { data, .. } => {
                let (e, n) = self.col_cost(data);
                (1 + e, 1 + n)
            }
            Pack::Dup(r) => {
                // The original column was already emitted; if its row was
                // pruned away, this lane must gather the scalar results.
                if self.pruned.contains(r)
                    && let (Some(va), Some(vb)) = (
                        res_of(self.func, self.rows[*r].0),
                        res_of(self.func, self.rows[*r].1),
                    )
                {
                    *p = Pack::Gather(vec![va, vb]);
                    return (2, 0);
                }
                (0, 0)
            }
            Pack::Op { op, args, row } => {
                let (mut e, mut n) = (1, 1);
                for a in args.iter_mut() {
                    let (e2, n2) = self.col_cost(a);
                    e += e2;
                    n += n2;
                }
                let bonus = 2 * usize::from(matches!(op, Opcode::Sqrt | Opcode::Fdiv));
                if *row != 0
                    && e > 2 * n + 2 + bonus
                    && let (Some(va), Some(vb)) = (
                        res_of(self.func, self.rows[*row].0),
                        res_of(self.func, self.rows[*row].1),
                    )
                {
                    self.prune_rows(p);
                    *p = Pack::Gather(vec![va, vb]);
                    (2, 0)
                } else {
                    (e, n)
                }
            }
        }
    }
}

/// A lane value's external use `u` must be servable by an extract emitted at
/// `emit`: uses in this block at positions after `emit`, or insts in other
/// blocks `emit` dominates.
fn ext_ok(x: &X<'_>, u: Inst) -> bool {
    if x.func.layout.inst_block(u) == Some(x.block) {
        pos_get(x.pos, u).is_some_and(|p| p > x.emit)
    } else {
        x.domtree.try_dominates(x.insts[x.emit], u, &x.func.layout)
    }
}

/// `u` can sink past the emit point: it is pure, or a store that crosses no
/// overlapping access in `(pos(u), emit]`. `skip` holds insts the plan is
/// already removing or moving, which stay ordered the same way relative to
/// `u` and so can't block it.
fn sinkable(x: &X<'_>, u: Inst, dead: &FxHashSet<Inst>, sink: &FxHashSet<Inst>) -> Option<bool> {
    let op = x.func.dfg.insts[u].opcode();
    if !(op.is_terminator()
        || op.is_branch()
        || op.is_call()
        || op.can_load()
        || op.can_store()
        || op.other_side_effects()
        || op.can_trap())
    {
        return Some(true); // pure inst: sinks freely
    }
    if op != Opcode::Store {
        return None;
    }
    let ur = mem_range(x.func, x.ps, x.na, u)?;
    if store_dead(x, u, ur, dead) {
        return Some(false); // dead store: drop, don't sink
    }
    // The merged vector loads execute at the emit point; `u` must not write
    // their bytes after they've been read.
    if x.loads.iter().any(|&lr| may_overlap(ur, lr, x.iso)) {
        return None;
    }
    let pu = pos_at(x.pos, u);
    for p in pu + 1..=x.emit {
        let i2 = x.insts[p];
        if dead.contains(&i2) || sink.contains(&i2) {
            continue;
        }
        let o2 = x.func.dfg.insts[i2].opcode();
        if o2.is_call() || o2.is_terminator() || o2.is_branch() {
            return None;
        }
        if let Some(r2) = mem_range(x.func, x.ps, x.na, i2)
            && may_overlap(ur, r2, x.iso)
        {
            return None;
        }
        if (o2.can_load() || o2.can_store() || o2.other_side_effects())
            && mem_range(x.func, x.ps, x.na, i2).is_none()
        {
            return None;
        }
    }
    Some(true)
}

/// `u` is a store whose bytes are fully overwritten before any read of them.
fn store_dead(
    x: &X<'_>,
    u: Inst,
    ur: (crate::loadfwd::Root, i64, u32),
    dead: &FxHashSet<Inst>,
) -> bool {
    let mut p = pos_at(x.pos, u) + 1;
    while p < x.insts.len() {
        let i2 = x.insts[p];
        p += 1;
        if dead.contains(&i2) {
            continue;
        }
        let o2 = x.func.dfg.insts[i2].opcode();
        if o2.is_terminator() || o2.is_branch() || o2.is_call() {
            return false;
        }
        // An access `mem_range` can't describe (a narrow `uload32`, an
        // atomic) may read the bytes, so the store stays live — the same
        // hole `plan_store` had (fuzz seed 4940).
        let Some(r2) = mem_range(x.func, x.ps, x.na, i2) else {
            if o2.can_load() || o2.can_store() || o2.other_side_effects() {
                return false;
            }
            continue;
        };
        if !may_overlap(ur, r2, x.iso) {
            continue;
        }
        if o2 == Opcode::Store
            && r2.0 == ur.0
            && r2.1 <= ur.1
            && matches!(
                (ur.1.checked_add(i64::from(ur.2)), r2.1.checked_add(i64::from(r2.2))),
                (Some(ue), Some(re)) if ue <= re
            )
        {
            // Byte containment is a kill proof only within one object.
            // `may_overlap` also accepts two different unresolved `V`
            // roots, but those may be disjoint at runtime; then the later
            // store overwrites nothing here.
            return true; // fully covered by a later store in the same object
        }
        return false; // a read or partial write of the bytes
    }
    false
}

/// Try to merge lane insts `ia`/`ib` into a vector op; on success the plan's
/// edits are applied by [`apply_pair`].
fn plan_pair(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    iso: &FxHashSet<crate::loadfwd::Root>,
    domtree: &DominatorTree,
    uses: &Uses,
    insts: &[Inst],
    pos: &PosMap,
    block: Block,
    taken: &TakenMap,
    ia: Inst,
    ib: Inst,
    x64: bool,
) -> Option<(
    Pack,
    Type,
    Vec<(usize, (Inst, Inst))>,
    Vec<Inst>,
    Vec<Inst>,
    Vec<(Value, usize, u8)>,
    FxHashSet<Inst>,
)> {
    let dbg =
        pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::slp", tracing::Level::DEBUG);
    macro_rules! bail {
        ($why:expr) => {{
            if dbg {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::slp",
                    "  xpack {} {ia:?}/{ib:?}: {}",
                    $why,
                    func.dfg.insts[ia].opcode()
                ) };
            }
            return None;
        }};
    }
    if taken.is(ia) || taken.is(ib) {
        return None;
    }
    let op = func.dfg.insts[ia].opcode();
    if op != func.dfg.insts[ib].opcode() || !vecable(op) {
        return None;
    }
    let (ra, rb) = (res_of(func, ia)?, res_of(func, ib)?);
    let ty = func.dfg.value_type(ra);
    if ty.is_vector() || ty != func.dfg.value_type(rb) || !matches!(ty.bytes(), 4 | 8) {
        return None;
    }
    if func.dfg.inst_args(ia).len() != func.dfg.inst_args(ib).len() {
        return None;
    }
    // x64 lowers only 128-bit vectors: i32/f32 pairs (i32x2/f32x2) are
    // legal CLIF but reach ISLE as `unimplemented`.
    let vt = ty.by(2).filter(|v| !x64 || v.bits() == 128)?;
    if doomed_pair(func, op, ia, ib) {
        bail!("cost-bound (no packable column)");
    }
    let mut x = X {
        func,
        ps: &ps,
        na,
        iso,
        domtree,
        pos,
        insts,
        block,
        emit: pos_at(pos, ia).max(pos_at(pos, ib)),
        rows: Vec::new(),
        members: FxHashSet::default(),
        loads: Vec::new(),
        min_load: usize::MAX,
        gathers: 0,
        splats: 0,
        pruned: FxHashSet::default(),
        keep: FxHashSet::default(),
        colmap: FxHashMap::default(),
        dbg: pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::slp", tracing::Level::DEBUG),
    };
    x.members.insert(ia);
    x.members.insert(ib);
    x.rows.push((ia, ib));
    let nargs = func.dfg.inst_args(ia).len();
    let mut args = Vec::with_capacity(nargs);
    for j in 0..nargs {
        let (ca, cb) = (func.dfg.inst_args(ia)[j], func.dfg.inst_args(ib)[j]);
        let Some(p) = x.col(ca, cb, 1) else {
            bail!("col")
        };
        args.push(p);
    }
    let root = Pack::Op { op, args, row: 0 };
    finish_plan(&mut x, root, vt, uses, (ia, ib))
}

/// A seed pair `finish_plan`'s cost bound must reject, decided without
/// building the plan. `X::col` adds a row only for a column whose two
/// values are results of insts of one vecable opcode, and returns a
/// cost-0 pack only for two `extractlane`s (`Vec`) or a repeat of an
/// earlier column (`Dup`, never the first). If no column can become a
/// row, `kept` is the seed row alone and the bound needs
/// `2 - emit_cost >= 1`, with `emit_cost` 1 for the op plus each column's
/// cost; a first column that is not two `extractlane`s costs at least 1.
/// `sqrt`/`fdiv` score 5 more and are left to the plan.
fn doomed_pair(func: &Function, op: Opcode, ia: Inst, ib: Inst) -> bool {
    if matches!(op, Opcode::Sqrt | Opcode::Fdiv) {
        return false;
    }
    let def_op = |v: Value| {
        func.dfg
            .value_def(func.dfg.resolve_aliases(v))
            .inst()
            .map(|i| func.dfg.insts[i].opcode())
    };
    let (aa, ab) = (func.dfg.inst_args(ia), func.dfg.inst_args(ib));
    for (j, (&ca, &cb)) in aa.iter().zip(ab).enumerate() {
        let (oa, ob) = (def_op(ca), def_op(cb));
        if let (Some(oa), Some(ob)) = (oa, ob)
            && oa == ob
            && (vecable(oa) || (j == 0 && oa == Opcode::Extractlane))
        {
            return false;
        }
    }
    !aa.is_empty()
}

/// Shared legality/profitability tail for pack plans: prune unprofitable
/// subtrees, fix the keep set, verify load/sink ordering, assign extracts,
/// and score. `tag` is the debug seed pair.
fn finish_plan(
    x: &mut X<'_>,
    mut root: Pack,
    vt: Type,
    uses: &Uses,
    tag: (Inst, Inst),
) -> Option<(
    Pack,
    Type,
    Vec<(usize, (Inst, Inst))>,
    Vec<Inst>,
    Vec<Inst>,
    Vec<(Value, usize, u8)>,
    FxHashSet<Inst>,
)> {
    let (func, pos, insts) = (x.func, x.pos, x.insts);
    let (ia, ib) = tag;
    let dbg =
        pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::slp", tracing::Level::DEBUG);
    macro_rules! bail {
        ($why:expr) => {{
            if dbg {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::slp",
                    "  xpack {} {ia:?}/{ib:?}: {}",
                    $why,
                    func.dfg.insts[ia].opcode()
                ) };
            }
            return None;
        }};
    }
    if x.rows.len() > 24 || x.gathers > 12 {
        bail!("size");
    }
    // Prune subtrees whose vector form costs more than gathering the scalar
    // results — the scalars then just stay alive.
    let (emit_cost, _) = x.col_cost(&mut root);
    let kept: Vec<(usize, (Inst, Inst))> = x
        .rows
        .iter()
        .enumerate()
        .filter(|(r, _)| !x.pruned.contains(r))
        .map(|(r, &p)| (r, p))
        .collect();
    x.members = kept.iter().flat_map(|&(_, (a, b))| [a, b]).collect();
    if x.members.len() < 2 {
        bail!("empty");
    }
    // Upper bound on the final score: extracts and keep-pins only lower
    // `net`, so when `2·kept + 5·heavy − emit` already falls short the
    // leaf/consumer/scheduler analysis below cannot change the verdict.
    // Most planned pairs end here (scalar kernels seed thousands of
    // same-opcode pairs whose columns all gather).
    let heavy = kept
        .iter()
        .filter(|&&(_, (i, _))| matches!(func.dfg.insts[i].opcode(), Opcode::Sqrt | Opcode::Fdiv))
        .count();
    let min_net = match &root {
        Pack::Store2 { .. } => 1 - kept.len() as i32,
        _ => 1,
    };
    if (2 * kept.len() as i32 + 5 * heavy as i32 - emit_cost as i32) < min_net {
        bail!("cost-bound");
    }
    // Leaf operands (gather/splat scalars, load/store bases) may read a value
    // whose def became a member *after* the leaf was built — too late for the
    // in-`col` keep marking to catch. Collect every leaf-operand def: member
    // defs get kept, and non-member defs must stay before the emit point
    // (they may not sink).
    fn leaf_walk(x: &X<'_>, p: &Pack, leaf_defs: &mut FxHashSet<Inst>) {
        match p {
            Pack::Splat(v)
            | Pack::Scalar(v)
            | Pack::Vec(v)
            | Pack::Load { base: v, .. }
            | Pack::Stride4U8ToU16 { base: v, .. }
            | Pack::FcvtU32x4ToU16x8 { base: v, .. }
            | Pack::FpromoteF16 { base: v, .. } => {
                if let Some(d) = x.def(*v) {
                    leaf_defs.insert(d);
                }
            }
            Pack::VConst(_) | Pack::ConstScalar(_, _) => {}
            Pack::Gather(vs) | Pack::U32ByteToU16x8 { vals: vs, .. } => {
                for &v in vs {
                    if let Some(d) = x.def(v) {
                        leaf_defs.insert(d);
                    }
                }
            }
            Pack::WordBytesF32 { word } => {
                if let Some(d) = x.def(*word) {
                    leaf_defs.insert(d);
                }
            }
            Pack::Op { args, .. } => {
                for a in args {
                    leaf_walk(x, a, leaf_defs);
                }
            }
            Pack::Store2 { data, base, .. } => {
                leaf_walk(x, data, leaf_defs);
                if let Some(d) = x.def(*base) {
                    leaf_defs.insert(d);
                }
            }
            Pack::Dup(_) | Pack::AccParam | Pack::Ref(_) => {}
            Pack::ExtSplat { val, .. } => {
                if let Some(d) = x.def(*val) {
                    leaf_defs.insert(d);
                }
            }
            Pack::Def(_, inner) | Pack::Bitcast { inner, .. } => leaf_walk(x, inner, leaf_defs),
            Pack::Icmp { a, b, .. } | Pack::Fcmp { a, b, .. } => {
                leaf_walk(x, a, leaf_defs);
                leaf_walk(x, b, leaf_defs);
            }
            Pack::Select { cond, t, f } => {
                leaf_walk(x, cond, leaf_defs);
                leaf_walk(x, t, leaf_defs);
                leaf_walk(x, f, leaf_defs);
            }
        }
    }
    let mut leaf_defs: FxHashSet<Inst> = FxHashSet::default();
    leaf_walk(x, &root, &mut leaf_defs);
    // `stay(i)` marks an inst that must not move: members are kept alive as
    // scalars, other same-block defs are pinned against sinking. Expansion
    // walks arg defs transitively — an inst that stays still reads its args
    // at its original position, so their producers must stay too. Fails if a
    // producer already committed to sinking.
    fn stay(
        x: &mut X<'_>,
        pin: &mut FxHashSet<Inst>,
        sink_set: &FxHashSet<Inst>,
        seed: Inst,
    ) -> bool {
        let mut seen: FxHashSet<Inst> = FxHashSet::default();
        let mut stack = vec![seed];
        while let Some(p) = stack.pop() {
            if !seen.insert(p) {
                continue;
            }
            if sink_set.contains(&p) {
                return false;
            }
            if x.members.contains(&p) {
                x.keep.insert(p);
            } else if pos_get(x.pos, p).is_some() {
                pin.insert(p);
            } else if p != seed {
                // Other-block defs can't move; no need to chase their args.
                continue;
            }
            for &a in x.func.dfg.inst_args(p) {
                if let Some(d) = x.def(a) {
                    stack.push(d);
                }
            }
        }
        true
    }
    let mut pin: FxHashSet<Inst> = FxHashSet::default();
    let sink_set0 = FxHashSet::default();
    for &d in &leaf_defs {
        if !stay(x, &mut pin, &sink_set0, d) {
            bail!("use-order");
        }
    }
    // Members kept during `col` (a leaf reads their scalar result) stay put
    // too — expand their arg defs the same way.
    for m in x.keep.iter().copied().collect::<Vec<_>>() {
        if !stay(x, &mut pin, &sink_set0, m) {
            bail!("use-order");
        }
    }
    // Merged loads read both lanes at the emit point: every writer between
    // the earliest lane load and the emit point must be disjoint.
    if x.min_load != usize::MAX {
        for p in x.min_load + 1..x.emit {
            let i2 = insts[p];
            if x.members.contains(&i2) {
                continue;
            }
            let o2 = func.dfg.insts[i2].opcode();
            if o2.is_call() || o2.is_terminator() || o2.is_branch() {
                bail!("ld-order");
            }
            if o2.can_store() || o2.other_side_effects() || o2.can_trap() {
                match mem_range(x.func, x.ps, x.na, i2) {
                    Some(r2) if x.loads.iter().all(|&lr| !may_overlap(lr, r2, x.iso)) => {}
                    _ => bail!("ld-order"),
                }
            }
        }
    }
    // Consumer analysis: external uses of lane results need extracts; lane-0
    // uses at or before the emit point must sink, or drop if dead stores.
    let mut sink: Vec<Inst> = Vec::new();
    let mut sink_set: FxHashSet<Inst> = FxHashSet::default();
    let mut dead: FxHashSet<Inst> = FxHashSet::default();
    let mut extracts: Vec<(Value, usize, u8)> = Vec::new();
    let mut work: Vec<Inst> = Vec::new();
    for &(r, (la, lb)) in &kept {
        // Store rows have no results — nothing to extract.
        if func.dfg.inst_results(la).is_empty() {
            continue;
        }
        // Both lanes need the same treatment: either lane's inst may sit
        // before the emit point, so uses there must sink rather than take an
        // extract (the extract would land after the use).
        for (l, lane) in [(la, 0u8), (lb, 1)] {
            if x.keep.contains(&l) {
                continue;
            }
            let v = func.dfg.inst_results(l)[0];
            let mut need = false;
            for u in uses.iter(ra_fix(func, v).index()) {
                if x.members.contains(&u) {
                    continue;
                }
                need = true;
                if !ext_ok(&x, u) {
                    work.push(u);
                }
            }
            if need {
                extracts.push((v, r, lane));
            }
        }
    }
    while let Some(u) = work.pop() {
        if x.members.contains(&u) || sink_set.contains(&u) || dead.contains(&u) {
            continue;
        }
        // A pinned inst must stay before the emit point, so it can't sink —
        // and it can't sink from another block into this one either. Those
        // and anything that can't legally sink get the same fallback: keep
        // every member result it reads alive, and pin its other local defs.
        let same_blk = func.layout.inst_block(u) == Some(x.block);
        let sk = if pin.contains(&u) || !same_blk {
            None
        } else {
            sinkable(&x, u, &dead, &sink_set)
        };
        match sk {
            Some(true) => {
                sink_set.insert(u);
                sink.push(u);
                for &ru in func.dfg.inst_results(u) {
                    let ru = ra_fix(func, ru);
                    for u2 in uses.iter(ru.index()) {
                        if !x.members.contains(&u2) && !ext_ok(&x, u2) {
                            work.push(u2);
                        }
                    }
                }
            }
            Some(false) => {
                dead.insert(u);
            }
            None => {
                if !stay(x, &mut pin, &sink_set, u) {
                    bail!("use-order");
                }
            }
        }
    }
    // The fallback path may add keeps; drop extracts for kept lanes (their
    // results stay real scalars).
    extracts.retain(|&(_, r, lane)| {
        let (la, lb) = x.rows[r];
        !x.keep.contains(if lane == 0 { &la } else { &lb })
    });
    sink.sort_by_key(|&i| pos_at(pos, i));
    // Profitability: every kept row swaps two scalars for one vector op;
    // gathers/splats/extracts cost insts. High-port-pressure rows (sqrt/div)
    // count extra — halving a ~13–20-cycle op is worth many simple insts,
    // and deep trees around them are what unlocks the packed sqrt/div at
    // all (nbody's `dt/(d2·sqrt d2)` pairs).
    let n_keep = x.members.iter().filter(|m| x.keep.contains(m)).count() as i32;
    let net = 2 * kept.len() as i32 + 5 * heavy as i32
        - emit_cost as i32
        - extracts.len() as i32
        - n_keep;
    if dbg && net <= 10 {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::slp",
                "    xpack cost {:?}: rows={} heavy={heavy} emit={emit_cost} ext={} sink={} net={net}",
                func.dfg.insts[ia].opcode(),
                kept.len(),
                extracts.len(),
                sink.len()
            )
        };
    }
    if net < min_net {
        bail!("cost");
    }
    Some((
        root,
        vt,
        kept,
        sink,
        dead.into_iter().collect(),
        extracts,
        std::mem::take(&mut x.keep),
    ))
}

/// `resolve_aliases` through a helper so `uses` lookups stay uniform.
fn ra_fix(func: &Function, v: Value) -> Value {
    func.dfg.resolve_aliases(v)
}

/// Try to merge two address-adjacent `store`s into one vector store; the
/// stored scalars' producer chain packs as ordinary columns. Lane order is
/// address order (lane 0 covers the lower `sz` bytes) — fixed by the store
/// layout, unlike op pairs which can swap.
fn plan_store(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    iso: &FxHashSet<crate::loadfwd::Root>,
    domtree: &DominatorTree,
    uses: &Uses,
    insts: &[Inst],
    pos: &PosMap,
    block: Block,
    taken: &TakenMap,
    i1: Inst,
    i2: Inst,
    x64: bool,
) -> Option<(
    Pack,
    Type,
    Vec<(usize, (Inst, Inst))>,
    Vec<Inst>,
    Vec<Inst>,
    Vec<(Value, usize, u8)>,
    FxHashSet<Inst>,
)> {
    if taken.is(i1) || taken.is(i2) {
        return None;
    }
    let (
        InstructionData::Store {
            opcode: Opcode::Store,
            args: args1,
            ..
        },
        InstructionData::Store {
            opcode: Opcode::Store,
            args: args2,
            ..
        },
    ) = (func.dfg.insts[i1], func.dfg.insts[i2])
    else {
        return None;
    };
    let (r1, r2) = (mem_range(func, ps, na, i1)?, mem_range(func, ps, na, i2)?);
    let (sa, sb) = if r1.0 == r2.0
        && r1.2 == r2.2
        && r1.1.checked_add(i64::from(r1.2)) == Some(r2.1)
        && matches!(r1.2, 4 | 8)
    {
        (i1, i2)
    } else if r1.0 == r2.0
        && r1.2 == r2.2
        && r2.1.checked_add(i64::from(r2.2)) == Some(r1.1)
        && matches!(r1.2, 4 | 8)
    {
        (i2, i1)
    } else {
        return None;
    };
    let fa = func.dfg.mem_flags[func.dfg.insts[sa].memflags()?];
    if !fa.notrap() || fa != func.dfg.mem_flags[func.dfg.insts[sb].memflags()?] {
        return None;
    }
    let args = if sa == i1 { args1 } else { args2 };
    let (da, db) = if sa == i1 {
        (args1[0], args2[0])
    } else {
        (args2[0], args1[0])
    };
    let ty = func.dfg.value_type(da);
    if ty.is_vector() || ty != func.dfg.value_type(db) || ty.bytes() != r1.2 {
        return None;
    }
    let vt = ty.by(2).filter(|v| !x64 || v.bits() == 128)?;
    // The store earlier in layout re-emits its write at the emit point, so
    // nothing in between may touch its bytes (or be an opaque side effect).
    let (first, last) = if pos_at(pos, sa) < pos_at(pos, sb) {
        (sa, sb)
    } else {
        (sb, sa)
    };
    let r_first = mem_range(func, ps, na, first)?;
    for p in pos_at(pos, first) + 1..pos_at(pos, last) {
        let i2 = insts[p];
        let o2 = func.dfg.insts[i2].opcode();
        if o2.is_call() || o2.is_terminator() || o2.is_branch() {
            return None;
        }
        match mem_range(func, ps, na, i2) {
            Some(rx) if may_overlap(r_first, rx, iso) => return None,
            Some(_) => {}
            // An access `mem_range` can't describe — a narrow `uload32`
            // too — may read the first store's bytes before they move to
            // `last` (fuzz seed 4940: `uload32 v371` read the old word).
            None if o2.can_load() || o2.can_store() || o2.other_side_effects() || o2.can_trap() => {
                return None;
            }
            None => {}
        }
    }
    let mut x = X {
        func,
        ps: &ps,
        na,
        iso,
        domtree,
        pos,
        insts,
        block,
        emit: pos_at(pos, last),
        rows: Vec::new(),
        members: FxHashSet::default(),
        loads: Vec::new(),
        min_load: usize::MAX,
        gathers: 0,
        splats: 0,
        pruned: FxHashSet::default(),
        keep: FxHashSet::default(),
        colmap: FxHashMap::default(),
        dbg: pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::slp", tracing::Level::DEBUG),
    };
    x.members.insert(sa);
    x.members.insert(sb);
    x.rows.push((sa, sb));
    let data = x.col(da, db, 1)?;
    let (base, off) = base_off(func, args[1]);
    // `base_off` leaves the store's immediate offset to the caller.
    let InstructionData::Store { offset: imm, .. } = func.dfg.insts[sa] else {
        unreachable!()
    };
    let off = off + i64::from(imm);
    i32::try_from(off).ok()?;
    if !x.avail(base) {
        return None;
    }
    let root = Pack::Store2 {
        data: Box::new(data),
        base,
        off,
        flags: fa,
    };
    finish_plan(&mut x, root, vt, uses, (sa, sb))
}

/// Emit the pair tree, extracts, and apply the sink/dead plan for one pack.
/// `kept` carries `(row_index, (lane0, lane1))` for the surviving rows;
/// `n_rows` sizes the row vector (pruned rows keep their index slots).
fn apply_pair(
    func: &mut Function,
    pos_insts: &[Inst],
    emit_pos: usize,
    root: &Pack,
    vt: Type,
    kept: &[(usize, (Inst, Inst))],
    n_rows: usize,
    sink: &[Inst],
    dead: &[Inst],
    extracts: &[(Value, usize, u8)],
    keep: &FxHashSet<Inst>,
) -> usize {
    let ib = pos_insts[emit_pos];
    let mut rowvec: Vec<Value> = vec![Value::from_u32(0); n_rows];
    let mut cur = FuncCursor::new(func).at_inst(ib);
    let _ = emit_pack(&mut cur, vt, root, Some(&mut rowvec));
    // Detach deleted members' results so they can be aliased to extracts.
    for &(_, (la, lb)) in kept {
        for l in [la, lb] {
            if !keep.contains(&l) {
                cur.func.dfg.clear_results(l);
            }
        }
    }
    for &(v, r, lane) in extracts {
        let ex = cur.ins().extractlane(rowvec[r], lane);
        cur.func.dfg.change_to_alias(v, ex);
    }
    // Sink consumers that used lane results before the emit point, then
    // drop dead overwritten stores. `insert_inst` inserts before the anchor,
    // so inserting each `u` before `ib` lands them in order.
    for &u in sink {
        cur.func.layout.remove_inst(u);
        cur.func.layout.insert_inst(u, ib);
    }
    for &u in dead {
        cur.func.layout.remove_inst(u);
        cur.func.dfg.clear_results(u);
    }
    // The lane insts' results were replaced by extracts (or only used inside
    // the pack); delete the scalar members, except insts kept alive because a
    // gather still reads their scalar result.
    for &(_, (la, lb)) in kept {
        for l in [la, lb] {
            if !keep.contains(&l) {
                cur.func.layout.remove_inst(l);
                cur.func.dfg.clear_results(l);
            }
        }
    }
    kept.len()
}

/// Greedily pair same-op insts in one block; rebuilds position state after
/// each applied pack.
fn xpack_block<'d>(
    func: &mut Function,
    domtree: &DominatorTree,
    an: &crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    block: Block,
    uses: &mut Option<Uses<'d>>,
    dead_set: &'d std::cell::RefCell<FxHashSet<Inst>>,
    ps: &mut Option<(VMap<Value>, FxHashSet<crate::loadfwd::Root>)>,
    x64: bool,
    pos: &mut PosMap,
    taken: &mut TakenMap,
) -> usize {
    let mut total = 0;
    let mut tried = 0usize;
    taken.reset();
    // Pairs whose plan failed, → span at failure (current-frame
    // positions, refreshed each iteration so apply-time edits compare
    // in the same frame). A rescan after each apply only ever finds new
    // packs where the apply moved insts, so a failed pair is retried
    // only when the apply edited inside its span, moved an endpoint, or
    // changed an operand/result's uses — checked in `failed.retain`
    // below. Cached failures don't consume a candidate slot.
    let mut failed: FxHashMap<(Inst, Inst), (usize, usize)> = FxHashMap::default();
    let dbg =
        pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::slp", tracing::Level::DEBUG);
    let nocache = crate::env_set("PLIRON_XPACK_NOCACHE");
    loop {
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        // Seed check: xpack pairs need ≥2 stores or ≥2 same-opcode
        // vecable insts among the remaining insts. Skip the
        // whole-function use-map build when no pair can form.
        // `byop` is also the candidate index: the seed scan below would
        // otherwise re-scan `insts[p+1..]` per `ia` — O(n²) per round on
        // blocks with few same-opcode insts.
        let mut byop: FxHashMap<Opcode, Vec<usize>> = FxHashMap::default();
        for (k, &i) in insts.iter().enumerate() {
            if taken.is(i) {
                continue;
            }
            let op = func.dfg.insts[i].opcode();
            if op == Opcode::Store || (vecable(op) && res_of(func, i).is_some()) {
                byop.entry(op).or_default().push(k);
            }
        }
        let nstores = byop.get(&Opcode::Store).map_or(0, |v| v.len());
        let dup = byop
            .iter()
            .any(|(&o, v)| o != Opcode::Store && v.len() >= 2);
        if nstores < 2 && !dup {
            return total;
        }
        pos.load(&insts);
        // The index is function-wide and shared across blocks; an apply
        // mutates the IR, so the snapshot is dropped and refetched on
        // the next iteration — `an.uses` rebuilds when `num_insts`
        // changed and otherwise hands back the same index, with the
        // `dead` tombstones covering the removals.
        let us = &*uses.get_or_insert_with(|| Uses {
            shared: an.uses(func),
            dead: dead_set,
            extra: FxHashMap::default(),
            covers: FxHashMap::default(),
            snap: func.dfg.num_insts(),
        });
        if !failed.is_empty() {
            failed.retain(|&(x, y), span| match (pos_get(pos, x), pos_get(pos, y)) {
                (Some(a), Some(b)) => {
                    *span = (a.min(b), a.max(b));
                    true
                }
                _ => false,
            });
        }
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::slp", tracing::Level::DEBUG)
            && total > 0
        {
            for (p, &i) in insts.iter().enumerate() {
                let d = &func.dfg.insts[i];
                let args: Vec<String> = func
                    .dfg
                    .inst_args(i)
                    .iter()
                    .map(|v| format!("{v:?}"))
                    .collect();
                let ress: Vec<String> = func
                    .dfg
                    .inst_results(i)
                    .iter()
                    .map(|v| format!("{v:?}"))
                    .collect();
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::slp",
                        "    map p{p} {i:?} {:?} {} -> {}",
                        d.opcode(),
                        args.join(","),
                        ress.join(",")
                    )
                };
            }
        }
        let mut applied = None;
        'scan: for (p, &ia) in insts.iter().enumerate() {
            if taken.is(ia) {
                continue;
            }
            let op = func.dfg.insts[ia].opcode();
            let is_store = op == Opcode::Store;
            if !is_store && (!vecable(op) || res_of(func, ia).is_none()) {
                continue;
            }
            let mut cands = 0;
            // `byop` entries are already non-taken and opcode-matched;
            // positions are in order, so this is the first ≤4 later hits.
            for &q in byop.get(&op).map_or(&[][..], |v| &v[..]) {
                if q <= p {
                    continue;
                }
                if cands >= 4 {
                    break;
                }
                cands += 1;
                let ib = insts[q];
                let mut try_plan = |a: Inst, b: Inst| {
                    // Store-pair plans resolve memory footprints through
                    // upstream address chains that eviction can't cheaply
                    // track, and they're rare — always re-plan them.
                    if !is_store && !nocache && failed.contains_key(&(a, b)) {
                        return None;
                    }
                    tried += 1;
                    let (ps, iso) = {
                        let e = ps.get_or_insert_with(|| {
                            let m = crate::loadfwd::param_src(func);
                            let iso = crate::loadfwd::isolated(
                                func,
                                na,
                                &m,
                                &FxHashMap::default(),
                                &FxHashSet::default(),
                            );
                            (m, iso)
                        });
                        (&e.0, &e.1)
                    };
                    let plan = if is_store {
                        plan_store(
                            func, ps, na, iso, domtree, us, &insts, pos, block, taken, a, b, x64,
                        )
                    } else {
                        plan_pair(
                            func, ps, na, iso, domtree, us, &insts, pos, block, taken, a, b, x64,
                        )
                    };
                    if plan.is_none() && !is_store {
                        if let (Some(a1), Some(b1)) = (pos_get(pos, a), pos_get(pos, b)) {
                            failed.insert((a, b), (a1.min(b1), a1.max(b1)));
                        }
                    }
                    plan
                };
                // Both lane orders: swapping lanes changes column order,
                // which decides whether adjacent loads merge.
                let plan = try_plan(ia, ib).or_else(|| try_plan(ib, ia));
                if let Some((root, vt, kept, sink, dead, extracts, keep)) = plan {
                    let emit_at = pos_at(pos, ib).max(pos_at(pos, ia));
                    applied = Some((emit_at, root, vt, kept, sink, dead, extracts, keep));
                    break 'scan;
                }
            }
        }
        let Some((emit_at, root, vt, kept, sink, dead, extracts, keep)) = applied else {
            if dbg && (tried > 0 || total > 0) {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::slp", "xpack block{block:?}: {total} rows packed, {tried} plans tried")
                };
            }
            return total;
        };
        // Apply, tracking every edit in `pos` coordinates so cached
        // failures that could now succeed get evicted below.
        let mut changed_pos: Vec<usize> = vec![emit_at];
        let mut changed_insts: FxHashSet<Inst> = FxHashSet::default();
        let mut changed_vals: FxHashSet<Value> = FxHashSet::default();
        for &(_, (la, lb)) in &kept {
            for l in [la, lb] {
                changed_insts.insert(l);
                if !keep.contains(&l) {
                    for &v in func.dfg.inst_args(l) {
                        changed_vals.insert(func.dfg.resolve_aliases(v));
                    }
                }
            }
            taken.set(la);
            taken.set(lb);
        }
        for &u in sink.iter().chain(dead.iter()) {
            changed_insts.insert(u);
            if let Some(d) = pos_get(pos, u) {
                changed_pos.push(d);
            }
            for &v in func.dfg.inst_args(u) {
                changed_vals.insert(func.dfg.resolve_aliases(v));
            }
        }
        for &(v, _, _) in &extracts {
            changed_vals.insert(v);
        }
        pack_vals(&root, func, &mut changed_vals);
        let n_rows = kept.iter().map(|&(r, _)| r).max().unwrap() + 1;
        // Snapshot resolutions of operands `apply_pair` is about to
        // re-alias to extracts — `note_apply` redirects their recorded
        // use sites to the extract results.
        let mut re_alias: Vec<(u32, u32)> = extracts
            .iter()
            .map(|&(v, _, _)| (func.dfg.resolve_aliases(v).index() as u32, 0))
            .collect();
        // `PLIRON_XPACK_LIMIT=N` (debug): apply only the first N xpack
        // packs process-wide — with `PLIRON_OPT_FNS` naming one function,
        // a bisect over N finds the one bad pack.
        if let Some(lim) = xpack_limit()
            && XPACK_APPLIED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= lim
        {
            return total;
        }
        let n = apply_pair(
            func, &insts, emit_at, &root, vt, &kept, n_rows, &sink, &dead, &extracts, &keep,
        );
        for ((_, new), &(v, _, _)) in re_alias.iter_mut().zip(&extracts) {
            *new = func.dfg.resolve_aliases(v).index() as u32;
        }
        // apply_pair removed the `dead` list and every non-`keep` lane
        // inst (sink stores were only repositioned — tombstoning *them*
        // would undercount real uses). Mark the removals so a stale
        // shared snapshot never surfaces them as use sites.
        dead_set.borrow_mut().extend(
            dead.iter().copied().chain(
                kept.iter()
                    .flat_map(|&(_, (la, lb))| [la, lb])
                    .filter(|l| !keep.contains(l)),
            ),
        );
        // Operands that resolved through an extracted value now resolve
        // to the fresh extractlane result — record the post-apply
        // targets so alias-chain users get evicted.
        for &(v, _, _) in &extracts {
            changed_vals.insert(func.dfg.resolve_aliases(v));
        }
        total += n;
        if dbg {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::slp",
                    "xpack APPLY @{emit_at}: {n} rows ({} kept) sink={sink:?} keep={keep:?}",
                    kept.len()
                )
            };
        }
        // Evict failed pairs whose span the apply edited (inst moved or
        // deleted inside, or emit landed inside), whose endpoint moved,
        // or whose operands/results had uses or aliases change. `affected`
        // = values transitively feeding a changed inst: plans consult
        // use-sets along the whole consumer chain, so a lane result is
        // stale whenever any downstream user moved, died, or re-aliased.
        if !failed.is_empty() {
            changed_pos.sort_unstable();
            changed_pos.dedup();
            let mut affected: FxHashSet<Value> = FxHashSet::default();
            let mut stack: Vec<Value> = changed_vals.iter().copied().collect();
            while let Some(v) = stack.pop() {
                if !affected.insert(v) {
                    continue;
                }
                if let ValueDef::Result(i, _) = func.dfg.value_def(v) {
                    for &a in func.dfg.inst_args(i) {
                        stack.push(func.dfg.resolve_aliases(a));
                    }
                }
            }
            let hit = |i: Inst| {
                func.dfg
                    .inst_args(i)
                    .iter()
                    .any(|&v| affected.contains(&func.dfg.resolve_aliases(v)))
                    || func
                        .dfg
                        .inst_results(i)
                        .iter()
                        .any(|v| affected.contains(v))
            };
            failed.retain(|&(x, y), &mut (a, b)| {
                if changed_insts.contains(&x) || changed_insts.contains(&y) {
                    return false;
                }
                let i = changed_pos.partition_point(|&d| d <= a);
                if i < changed_pos.len() && changed_pos[i] < b {
                    return false;
                }
                !(hit(x) || hit(y))
            });
        }
        // apply_pair moved/added insts — extend the snapshot
        // incrementally (new insts into `extra`, re-aliased operand
        // classes into `covers`) instead of a whole-function rebuild.
        if let Some(us) = uses.as_mut() {
            us.note_apply(func, &re_alias);
        }
    }
}

/// All scalar values a pack's emitted insts will read.
fn pack_vals(p: &Pack, func: &Function, out: &mut FxHashSet<Value>) {
    match p {
        Pack::Splat(v) | Pack::Scalar(v) | Pack::Vec(v) => {
            out.insert(func.dfg.resolve_aliases(*v));
        }
        Pack::VConst(_) | Pack::ConstScalar(_, _) => {}
        Pack::Load { base, .. }
        | Pack::Stride4U8ToU16 { base, .. }
        | Pack::FcvtU32x4ToU16x8 { base, .. }
        | Pack::FpromoteF16 { base, .. } => {
            out.insert(func.dfg.resolve_aliases(*base));
        }
        Pack::Op { args, .. } => {
            for a in args {
                pack_vals(a, func, out);
            }
        }
        Pack::Gather(vs) | Pack::U32ByteToU16x8 { vals: vs, .. } => {
            for &v in vs {
                out.insert(func.dfg.resolve_aliases(v));
            }
        }
        Pack::WordBytesF32 { word } => {
            out.insert(func.dfg.resolve_aliases(*word));
        }
        Pack::Dup(_) | Pack::AccParam | Pack::Ref(_) => {}
        Pack::ExtSplat { val, .. } => {
            out.insert(func.dfg.resolve_aliases(*val));
        }
        Pack::Def(_, inner) | Pack::Bitcast { inner, .. } => pack_vals(inner, func, out),
        Pack::Icmp { a, b, .. } | Pack::Fcmp { a, b, .. } => {
            pack_vals(a, func, out);
            pack_vals(b, func, out);
        }
        Pack::Select { cond, t, f } => {
            pack_vals(cond, func, out);
            pack_vals(t, func, out);
            pack_vals(f, func, out);
        }
        Pack::Store2 { data, base, .. } => {
            pack_vals(data, func, out);
            out.insert(func.dfg.resolve_aliases(*base));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectorizes an 8-lane `i16` shift-and-add tree (`((a * b) + 255) >> 8`),
    /// including `Pack::VConst` constants and constant-scalar shift amounts.
    #[test]
    fn packs_i16x8_div255_with_shift_and_vconst() {
        let src = "function %f(i64, i64, i64) {
        block0(v0: i64, v1: i64, v2: i64):
            v10 = iconst.i16 255
            v11 = iconst.i16 8
            v20 = load.i16 notrap v0+0
            v21 = load.i16 notrap v0+2
            v22 = load.i16 notrap v0+4
            v23 = load.i16 notrap v0+6
            v24 = load.i16 notrap v0+8
            v25 = load.i16 notrap v0+10
            v26 = load.i16 notrap v0+12
            v27 = load.i16 notrap v0+14
            v30 = load.i16 notrap v1+0
            v31 = load.i16 notrap v1+2
            v32 = load.i16 notrap v1+4
            v33 = load.i16 notrap v1+6
            v34 = load.i16 notrap v1+8
            v35 = load.i16 notrap v1+10
            v36 = load.i16 notrap v1+12
            v37 = load.i16 notrap v1+14
            v40 = imul v20, v30
            v41 = imul v21, v31
            v42 = imul v22, v32
            v43 = imul v23, v33
            v44 = imul v24, v34
            v45 = imul v25, v35
            v46 = imul v26, v36
            v47 = imul v27, v37
            v50 = iadd v40, v10
            v51 = iadd v41, v10
            v52 = iadd v42, v10
            v53 = iadd v43, v10
            v54 = iadd v44, v10
            v55 = iadd v45, v10
            v56 = iadd v46, v10
            v57 = iadd v47, v10
            v60 = ushr v50, v11
            v61 = ushr v51, v11
            v62 = ushr v52, v11
            v63 = ushr v53, v11
            v64 = ushr v54, v11
            v65 = ushr v55, v11
            v66 = ushr v56, v11
            v67 = ushr v57, v11
            store notrap v60, v2+0
            store notrap v61, v2+2
            store notrap v62, v2+4
            store notrap v63, v2+6
            store notrap v64, v2+8
            store notrap v65, v2+10
            store notrap v66, v2+12
            store notrap v67, v2+14
            return
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 8);
        let text = format!("{func}");
        assert!(text.contains("load.i16x8"), "expected vector load:\n{text}");
        assert!(
            text.contains("splat.i16x8") || text.contains("vconst.i16x8"),
            "expected splat/vconst 255:\n{text}"
        );
        assert!(text.contains("ushr"), "expected vector ushr:\n{text}");
    }

    /// Vectorizes an 8-lane `i16` blend whose lanes interleave stores (needing
    /// the `last_pos` emit fallback) and whose shift counts & constants come
    /// from `loadfwd`-narrowed `ushr(iconst, 16*k)` expressions.
    #[test]
    fn packs_i16x8_narrowed_const_shift_and_last_pos() {
        let src = "function %f(i64, i64, i64) {
            ss0 = explicit_slot 16
        block0(v0: i64, v1: i64, v2: i64):
            v100 = stack_addr.i64 ss0
            v101 = iconst.i64 0x0008000800080008
            v102 = iconst.i64 0x00ff00ff00ff00ff
            v103 = iconst.i64 16
            v104 = iconst.i64 32
            v105 = iconst.i64 48
            v20 = load.i16 notrap v0+0
            v21 = load.i16 notrap v0+2
            v22 = load.i16 notrap v0+4
            v23 = load.i16 notrap v0+6
            v24 = load.i16 notrap v0+8
            v25 = load.i16 notrap v0+10
            v26 = load.i16 notrap v0+12
            v27 = load.i16 notrap v0+14
            v30 = load.i16 notrap v1+0
            v31 = load.i16 notrap v1+2
            v32 = load.i16 notrap v1+4
            v33 = load.i16 notrap v1+6
            v34 = load.i16 notrap v1+8
            v35 = load.i16 notrap v1+10
            v36 = load.i16 notrap v1+12
            v37 = load.i16 notrap v1+14
            ; lane 0 stored BEFORE lanes 1..7 compute their narrowed constants
            v200 = ireduce.i16 v102
            v210 = imul v20, v30
            v220 = iadd v210, v200
            v230 = ushr v220, v101
            store notrap v230, v100+0
            ; lanes 1..7 use narrowed shifts and constants defined mid-span
            v111 = ushr v102, v103
            v201 = ireduce.i16 v111
            v121 = ushr v101, v103
            v211 = imul v21, v31
            v221 = iadd v211, v201
            v231 = ushr v221, v121
            store notrap v231, v100+2
            v112 = ushr v102, v104
            v202 = ireduce.i16 v112
            v122 = ushr v101, v104
            v212 = imul v22, v32
            v222 = iadd v212, v202
            v232 = ushr v222, v122
            store notrap v232, v100+4
            v113 = ushr v102, v105
            v203 = ireduce.i16 v113
            v123 = ushr v101, v105
            v213 = imul v23, v33
            v223 = iadd v213, v203
            v233 = ushr v223, v123
            store notrap v233, v100+6
            v214 = imul v24, v34
            v224 = iadd v214, v200
            v234 = ushr v224, v101
            store notrap v234, v100+8
            v215 = imul v25, v35
            v225 = iadd v215, v201
            v235 = ushr v225, v121
            store notrap v235, v100+10
            v216 = imul v26, v36
            v226 = iadd v216, v202
            v236 = ushr v226, v122
            store notrap v236, v100+12
            v217 = imul v27, v37
            v227 = iadd v217, v203
            v237 = ushr v227, v123
            store notrap v237, v100+14
            v300 = load.i64x2 notrap v100
            store notrap v300, v2
            return
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 8);
        let text = format!("{func}");
        assert!(text.contains("vconst.i16x8"), "expected vconst 255:\n{text}");
        assert!(text.contains("ushr"), "expected vector ushr:\n{text}");
        assert!(!text.contains("insertlane"), "must not gather constants:\n{text}");
    }

    #[test]
    fn packs_stride4_u8_to_i16x8_rgba() {
        let src = "function %f(i64, i64, i64) {
            ss0 = explicit_slot 32
        block0(v0: i64, v1: i64, v2: i64):
            v10 = stack_addr.i64 ss0
            v100 = load.i8 notrap v10+0
            v101 = uextend.i16 v100
            v102 = load.i8 notrap v10+4
            v103 = uextend.i16 v102
            v104 = load.i8 notrap v10+8
            v105 = uextend.i16 v104
            v106 = load.i8 notrap v10+12
            v107 = uextend.i16 v106
            v108 = load.i8 notrap v10+16
            v109 = uextend.i16 v108
            v110 = load.i8 notrap v10+20
            v111 = uextend.i16 v110
            v112 = load.i8 notrap v10+24
            v113 = uextend.i16 v112
            v114 = load.i8 notrap v10+28
            v115 = uextend.i16 v114
            store notrap v101, v1+0
            store notrap v103, v1+2
            store notrap v105, v1+4
            store notrap v107, v1+6
            store notrap v109, v1+8
            store notrap v111, v1+10
            store notrap v113, v1+12
            store notrap v115, v1+14
            ; Alpha channel (chan=3) from raw pointer v0, proven in-bounds by v0+0 load
            v200 = load.i8 notrap v0+0
            v201 = uload8.i16 notrap v0+3
            v202 = uload8.i16 notrap v0+7
            v203 = uload8.i16 notrap v0+11
            v204 = uload8.i16 notrap v0+15
            v205 = uload8.i16 notrap v0+19
            v206 = uload8.i16 notrap v0+23
            v207 = uload8.i16 notrap v0+27
            v208 = uload8.i16 notrap v0+31
            store notrap v201, v2+0
            store notrap v202, v2+2
            store notrap v203, v2+4
            store notrap v204, v2+6
            store notrap v205, v2+8
            store notrap v206, v2+10
            store notrap v207, v2+12
            store notrap v208, v2+14
            return
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 16);
        let text = format!("{func}");
        assert!(text.contains("load.i32x4"), "expected 16-byte pixel loads:\n{text}");
        assert!(text.contains("snarrow"), "expected baseline-SSE2 snarrow:\n{text}");
        assert!(!text.contains("insertlane"), "must not gather RGBA lanes:\n{text}");
    }

    #[test]
    fn packs_stride4_uload8_i32_reduce_to_i16x8() {
        let mut lanes = String::new();
        for i in 0..8 {
            let px = 100 + i * 10;
            lanes.push_str(&format!(
                "            v{px} = uload8.i32 notrap v10+{off}\n            v{px2} = ireduce.i16 v{px}\n            store notrap v{px2}, v1+{st}\n",
                px = px,
                px2 = px + 2,
                off = i * 4,
                st = i * 2,
            ));
        }
        let src = format!("function %f(i64, i64) {{
            ss0 = explicit_slot 64
        block0(v0: i64, v1: i64):
            v10 = stack_addr.i64 ss0
{lanes}            return
        }}");
        let mut func = cranelift_reader::parse_functions(&src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 8, "{func}");
        let text = format!("{func}");
        assert!(text.contains("load.i32x4"), "expected vector pixel loads:\n{text}");
        assert!(!text.contains("insertlane"), "must not gather RGBA lanes:\n{text}");
    }

    /// Packs byte extraction from independent scalar RGBA pixel words —
    /// the block-param form produced by tiny-skia's tail memcpy join — into
    /// two gathered `i32x4`s plus vector shift/mask/narrow.
    #[test]
    fn packs_u32byte_to_u16x8() {
        let mut lanes = String::new();
        for i in 0..8 {
            let p = 20 + i * 10;
            lanes.push_str(&format!(
                "            v{s} = ushr v{w}, v10
            v{r} = ireduce.i8 v{s}
            v{x} = uextend.i16 v{r}
            store notrap v{x}, v1+{off}
",
                s = p,
                w = 100 + i,
                r = p + 1,
                x = p + 2,
                off = i * 2,
            ));
        }
        let src = format!("function %f(i64, i32, i32, i32, i32, i32, i32, i32, i32) {{
        block0(v1: i64, v100: i32, v101: i32, v102: i32, v103: i32, v104: i32, v105: i32, v106: i32, v107: i32):
            v10 = iconst.i32 8
{lanes}            return
        }}");
        let mut func = cranelift_reader::parse_functions(&src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 8, "{func}");
        let text = format!("{func}");
        assert!(text.contains("snarrow"), "expected vector narrow:
{text}");
        assert!(text.contains("ushr"), "expected vector byte shift:
{text}");
    }

    /// Packs Rust's scalar `f32 as u16` lane sequence into two 128-bit
    /// conversion halves plus one unsigned narrow (tiny-skia
    /// `f32x16::save_to_u16x16`). This must not require a 256-bit vector type.
    #[test]
    fn packs_fcvt_u32x4_to_u16x8() {
        let mut lanes = String::new();
        for i in 0..8 {
            let l = 20 + i * 10;
            lanes.push_str(&format!(
                "            v{l} = load.f32 notrap v0+{off}
",
                off = i * 4,
            ));
        }
        for i in 0..8 {
            let l = 20 + i * 10;
            lanes.push_str(&format!(
                "            v{c} = fcvt_to_uint_sat.i32 v{l}
            v{x} = umax v{c}, v10
            v{m} = umin v{x}, v11
            v{r} = ireduce.i16 v{m}
            store notrap v{r}, v1+{st}
",
                c = l + 1,
                x = l + 2,
                m = l + 3,
                r = l + 4,
                st = i * 2,
            ));
        }
        let src = format!("function %f(i64, i64) {{
        block0(v0: i64, v1: i64):
            v10 = iconst.i32 0
            v11 = iconst.i32 0xffff
{lanes}            return
        }}");
        let mut func = cranelift_reader::parse_functions(&src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 8, "{func}");
        let text = format!("{func}");
        assert!(text.contains("load.f32x4"), "expected two f32x4 loads:
{text}");
        assert!(
            text.contains("fcvt_to_uint_sat.i32x4"),
            "expected vector unsigned saturating conversions:
{text}"
        );
        assert!(text.contains("unarrow"), "expected unsigned narrow:
{text}");
        assert!(
            !text.contains("cvttss2si") && !text.contains("insertlane"),
            "must not remain scalar or gather lanes:
{text}"
        );
    }

    /// Loads in a dominating block feeding lanes stored in a later block
    /// (tiny-skia's `scale_1_float` r-channel: loads hoisted to a separate
    /// block by jumpthread/unroll, then SLP fires in the merge block).
    /// Cross-block packing must produce vector loads, not splat+insertlane.
    #[test]
    fn packs_cross_block_i16x8_loads() {
        let src = "function %f(i64, i64) {
        block0(v0: i64, v1: i64):
            v20 = load.i16 notrap v0+0
            v21 = load.i16 notrap v0+2
            v22 = load.i16 notrap v0+4
            v23 = load.i16 notrap v0+6
            v24 = load.i16 notrap v0+8
            v25 = load.i16 notrap v0+10
            v26 = load.i16 notrap v0+12
            v27 = load.i16 notrap v0+14
            jump block1

        block1:
            v10 = iconst.i16 255
            jump block2

        block2:
            v11 = iconst.i16 8
            jump block3

        block3:
            v30 = imul v20, v10
            v31 = imul v21, v10
            v32 = imul v22, v10
            v33 = imul v23, v10
            v34 = imul v24, v10
            v35 = imul v25, v10
            v36 = imul v26, v10
            v37 = imul v27, v10
            v40 = iadd v30, v10
            v41 = iadd v31, v10
            v42 = iadd v32, v10
            v43 = iadd v33, v10
            v44 = iadd v34, v10
            v45 = iadd v35, v10
            v46 = iadd v36, v10
            v47 = iadd v37, v10
            v50 = ushr v40, v11
            v51 = ushr v41, v11
            v52 = ushr v42, v11
            v53 = ushr v43, v11
            v54 = ushr v44, v11
            v55 = ushr v45, v11
            v56 = ushr v46, v11
            v57 = ushr v47, v11
            store notrap v50, v1+0
            store notrap v51, v1+2
            store notrap v52, v1+4
            store notrap v53, v1+6
            store notrap v54, v1+8
            store notrap v55, v1+10
            store notrap v56, v1+12
            store notrap v57, v1+14
            return
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(packed, 8);
        let text = format!("{func}");
        assert!(text.contains("load.i16x8"), "expected vector load:\n{text}");
        assert!(
            !text.contains("insertlane"),
            "must not gather cross-block lanes:\n{text}"
        );
    }

    #[test]
    fn packs_blockparam_i32x4_gathers_across_load_and_const_preds() {
        let src = "function %f(i64, i64, i8) {
        block0(v0: i64, v1: i64, v2: i8):
            v10 = iconst.i32 0
            brif v2, block1, block2(v10, v10, v10, v10)

        block1:
            v20 = load.i32 notrap v0+0
            v21 = load.i32 notrap v0+4
            v22 = load.i32 notrap v0+8
            v23 = load.i32 notrap v0+12
            jump block2(v20, v21, v22, v23)

        block2(v30: i32, v31: i32, v32: i32, v33: i32):
            v40 = splat.i32x4 v30
            v41 = insertlane.i32x4 v40, v31, 1
            v42 = insertlane.i32x4 v41, v32, 2
            v43 = insertlane.i32x4 v42, v33, 3
            v44 = splat.i32x4 v30
            v45 = insertlane.i32x4 v44, v31, 1
            v46 = insertlane.i32x4 v45, v32, 2
            v47 = insertlane.i32x4 v46, v33, 3
            v50 = iadd.i32x4 v43, v47
            store notrap v50, v1+0
            return
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert!(packed >= 2, "expected both i32x4 gathers to vectorize:\n{func}");
        let text = format!("{func}");
        assert!(text.contains("load.i32x4"), "expected predecessor vector load:\n{text}");
        assert!(text.contains("vconst.i32x4"), "expected predecessor vconst:\n{text}");
        assert!(!text.contains("insertlane"), "expected scalar gathers removed:\n{text}");
        assert_eq!(
            func.dfg.num_block_params(
                func.layout.blocks().nth(2).unwrap()
            ),
            1,
            "expected 4 scalar i32 block params replaced by 1 i32x4 block param:\n{text}"
        );
    }

    #[test]
    fn packs_stride4_rgba_across_duplicate_stack_addrs_and_output_stores() {
        // Mirrors Windows x64 `tiny_skia::pipeline::lowp::{load_dst_tail, source_over_rgba_tail}`:
        // lane 0 of R loads from a rematerialized `v20 = stack_addr.i64 ss0` while
        // lanes 1..7 load from `v10 = stack_addr.i64 ss0` (from `block0`), and G
        // unpacks after R's output store to `v0+208` (`v0` entry parameter).
        // Canonicalizing `StackAddr` to `LinBase::Slot(ss0)` and hoisting G's
        // `load.i32x4`s past R's disjoint output store packs both channels onto
        // canonical `v10` at the top of `block1`.
        let mut r_lanes = String::new();
        let mut g_lanes = String::new();
        for i in 0..8 {
            let base = if i == 0 { "v20" } else { "v10" };
            let rld = 100 + i * 2;
            let rrd = rld + 1;
            r_lanes.push_str(&format!(
                "            v{rld} = uload8.i32 notrap {base}+{off}\n            v{rrd} = ireduce.i16 v{rld}\n            store notrap v{rrd}, v21+{st}\n",
                off = i * 4,
                st = i * 2,
            ));
            let gld = 200 + i * 2;
            let grd = gld + 1;
            g_lanes.push_str(&format!(
                "            v{gld} = uload8.i32 notrap v20+{off}\n            v{grd} = ireduce.i16 v{gld}\n            store notrap v{grd}, v22+{st}\n",
                off = i * 4 + 1,
                st = i * 2,
            ));
        }
        let src = format!(
            "function %tail_rgba(i64) {{
            ss0 = explicit_slot 32
            ss1 = explicit_slot 16
            ss2 = explicit_slot 16
        block0(v0: i64):
            v10 = stack_addr.i64 ss0
            jump block1

        block1:
            v20 = stack_addr.i64 ss0
            v21 = stack_addr.i64 ss1
{r_lanes}            v30 = load.i64x2 notrap v21
            store notrap v30, v0+208
            v22 = stack_addr.i64 ss2
{g_lanes}            v31 = load.i64x2 notrap v22
            store notrap v31, v0+240
            return
        }}"
        );
        let mut func = cranelift_reader::parse_functions(&src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let packed = run_stores(&mut func, &mut an, &FxHashSet::default(), true, true);
        assert_eq!(
            packed, 16,
            "expected both R (mixed stack_addrs) and G to SLP-pack:\n{func}"
        );
        let text = format!("{func}");
        assert_eq!(
            text.matches("store notrap").count(),
            4,
            "expected all 16 scalar i16 stores replaced by 2 vector i16x8 stores (+ 2 output stores):\n{text}"
        );
        let first_out_store = text.find("v0+208").expect("output store");
        let last_vec_load = text.rfind("load.i32x4").expect("vector pixel loads");
        assert!(
            last_vec_load < first_out_store,
            "expected G's vector loads hoisted above `store v0+208` onto canonical `v10`:\n{text}"
        );
        assert!(
            text.matches("load.i32x4 notrap v10").count() == 4,
            "expected all 4 vector loads rooted on dominating `v10` for LCSE:\n{text}"
        );
    }
}

// ---- Loop-carried lane accumulators (`PLIRON_SLP_ACC`) ----
//
// `t.0 += p[0] * w; t.1 += p[1] * w; t.2 += p[2] * w; t.3 += p[3] * w` in a
// loop: four header params whose back-edge values are one lane-wise op of
// the param and an operand tree the store-seeded packer can pack (adjacent
// loads, a shared scalar). The group becomes one vector header param, the
// op one vector op, and the operand trees one vector tree; uses of a lane
// past the loop read an `extractlane` placed at the use. Each lane computes
// exactly what it did, in the same order, so float results are bit-exact.
// image's `horizontal_sample` and `filter_symmetric_row` (RGBA sums), as
// LLVM's SLP vectorizer seeds from such PHIs.

fn slp_bytes_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SLP_BYTES", "1"));
    *ON
}

fn acc_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SLP_ACC", "1"));
    *ON
}

fn acc_sel_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SLP_ACC_SEL", "1"));
    *ON
}

fn acc_partial_on() -> bool {
    pliron_cfg::env_is("PLIRON_SLP_ACC_PARTIAL", "1")
}

fn acc_sel_cmp64_on() -> bool {
    pliron_cfg::env_is("PLIRON_SLP_ACC_SEL_CMP64", "1")
}

/// True if `u` is a `Brif` inside `lp.body` whose condition does NOT use
/// `val`, and `val` appears ONLY in the `BlockArg` list of loop-exit
/// destination(s) (`!lp.body.contains(&dest)`), never on any in-loop edge.
fn is_exit_brif_use(func: &Function, lp: &AccLoop, u: Inst, val: Value) -> bool {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[u] else {
        return false;
    };
    if func.dfg.resolve_aliases(arg) == val {
        return false;
    }
    let mut saw_exit = false;
    for bc in blocks {
        let dest = bc.block(&func.dfg.value_lists);
        let uses_val = bc
            .args(&func.dfg.value_lists)
            .any(|ba| matches!(ba, BlockArg::Value(v) if func.dfg.resolve_aliases(v) == val));
        if lp.body.contains(&dest) {
            if uses_val {
                return false;
            }
        } else if uses_val {
            saw_exit = true;
        }
    }
    saw_exit
}

/// Operand positions the accumulator may occupy in a lane op.
fn acc_positions(op: Opcode) -> &'static [usize] {
    match op {
        Opcode::Fadd | Opcode::Iadd | Opcode::Fmul | Opcode::Band | Opcode::Bor | Opcode::Bxor => {
            &[0, 1]
        }
        Opcode::Fsub | Opcode::Isub => &[0],
        Opcode::Fma => &[2],
        _ => &[],
    }
}

#[derive(Clone)]
struct AccLane {
    /// Header param index.
    j: usize,
    p: Value,
    inst: Inst,
    op: Opcode,
    accpos: usize,
    ty: Type,
    block: Block,
}

/// One loop header's shape: the single back edge, the entry edges, and the
/// natural loop's blocks.
pub(crate) struct AccLoop {
    pub(crate) h: Block,
    pub(crate) latch: Inst,
    pub(crate) entries: Vec<Inst>,
    pub(crate) body: FxHashSet<Block>,
}

pub(crate) fn acc_loops(func: &Function, cfg: &cranelift_codegen::flowgraph::ControlFlowGraph, dt: &DominatorTree) -> Vec<AccLoop> {
    let mut out = Vec::new();
    for h in func.layout.blocks() {
        if func.dfg.block_params(h).len() < 2 {
            continue;
        }
        let mut latch = None;
        let mut nback = 0;
        let mut entries = Vec::new();
        let mut ok = true;
        for bp in cfg.pred_iter(h) {
            let op = func.dfg.insts[bp.inst].opcode();
            if !matches!(op, Opcode::Jump | Opcode::Brif) {
                ok = false;
                break;
            }
            let n = func.dfg.insts[bp.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .filter(|bc| bc.block(&func.dfg.value_lists) == h)
                .count();
            if n != 1 {
                ok = false;
                break;
            }
            if dt.block_dominates(h, bp.block) {
                nback += 1;
                latch = Some((bp.block, bp.inst));
            } else {
                entries.push(bp.inst);
            }
        }
        let Some((lb, latch)) = latch else { continue };
        if !ok || nback != 1 || entries.is_empty() {
            continue;
        }
        // Natural loop: blocks that reach the latch without passing `h`.
        let mut body: FxHashSet<Block> = FxHashSet::default();
        body.insert(h);
        let mut work = vec![lb];
        let mut ok = true;
        while let Some(b) = work.pop() {
            if !body.insert(b) {
                continue;
            }
            if body.len() > 4096 {
                ok = false;
                break;
            }
            for bp in cfg.pred_iter(b) {
                if !body.contains(&bp.block) {
                    work.push(bp.block);
                }
            }
        }
        if ok {
            out.push(AccLoop { h, latch, entries, body });
        }
    }
    out
}

/// The `slot`-th value argument of `inst`'s edge to `h`.
pub(crate) fn edge_args(func: &Function, inst: Inst, h: Block) -> Option<Vec<BlockArg>> {
    func.dfg.insts[inst]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .find(|bc| bc.block(&func.dfg.value_lists) == h)
        .map(|bc| bc.args(&func.dfg.value_lists).collect())
}

pub(crate) fn set_edge_args(func: &mut Function, inst: Inst, h: Block, args: Vec<BlockArg>) {
    let dfg = &mut func.dfg;
    for bc in dfg.insts[inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
        if bc.block(&dfg.value_lists) == h {
            *bc = cranelift_codegen::ir::BlockCall::new(h, args, &mut dfg.value_lists);
            return;
        }
    }
}

/// Lanes of `lp` that qualify on their own (op shape and uses).
fn acc_lanes(func: &Function, us: &crate::uses::Uses, lp: &AccLoop) -> Vec<AccLane> {
    let Some(bargs) = edge_args(func, lp.latch, lp.h) else { return Vec::new() };
    let params = func.dfg.block_params(lp.h);
    let inside = |i: Inst| func.layout.inst_block(i).is_some_and(|b| lp.body.contains(&b));
    let sel_on = acc_sel_on();
    let mut out = Vec::new();
    for (j, &p) in params.iter().enumerate() {
        let ty = func.dfg.value_type(p);
        if ty.is_vector() || !(ty.is_int() || ty.is_float()) || !matches!(ty.bytes(), 4 | 8) {
            continue;
        }
        let Some(BlockArg::Value(a)) = bargs.get(j).copied() else { continue };
        let a = func.dfg.resolve_aliases(a);
        let Some(ValueDef::Result(inst, 0)) = func.dfg.try_value_def(a) else { continue };
        if func.dfg.inst_results(inst).len() != 1 || !inside(inst) {
            continue;
        }
        let op = func.dfg.insts[inst].opcode();
        let block = func.layout.inst_block(inst).unwrap();
        let accpos = if sel_on && op == Opcode::Select {
            // `p` may be read multiple times inside `block` (e.g. `select` +
            // `fadd`/`bitcast` in the packed tree); exact containment in
            // `ctx.tree` is verified in `acc_plan`. Exit-only `brif` edges out
            // of `lp.body` are split into a cold exit trampoline in `acc_apply`.
            let mut in_block = false;
            let mut bad_p = false;
            for &(_, u) in us.sites(p) {
                if !inside(u) || is_exit_brif_use(func, lp, u, p) {
                    continue;
                }
                if func.layout.inst_block(u) == Some(block) && u != lp.latch {
                    in_block = true;
                } else {
                    bad_p = true;
                    break;
                }
            }
            if !in_block || bad_p {
                continue;
            }
            usize::MAX
        } else {
            let args: Vec<Value> = func
                .dfg
                .inst_args(inst)
                .iter()
                .map(|&v| func.dfg.resolve_aliases(v))
                .collect();
            let Some(&ap) = acc_positions(op)
                .iter()
                .find(|&&k| args.get(k) == Some(&p))
            else {
                continue;
            };
            if args.iter().filter(|&&v| v == p).count() != 1 {
                continue;
            }
            // `p`: read by the lane op, otherwise only past the loop (or on an
            // exit-only `brif` edge when `PLIRON_SLP_ACC_SEL=1`).
            if us.sites(p).iter().any(|&(_, u)| {
                u != inst && inside(u) && !(sel_on && is_exit_brif_use(func, lp, u, p))
            }) {
                continue;
            }
            ap
        };
        // `a`: passed on the back edge (slot `j`), otherwise only past the loop
        // (or on an exit-only `brif` edge / extra back-edge shadow slots when
        // `PLIRON_SLP_ACC_SEL=1`, e.g. `licm` store-promotion copies).
        let mut on_latch = 0;
        let mut bad = false;
        for &(_, u) in us.sites(a) {
            if u == lp.latch {
                on_latch += 1;
            } else if inside(u) && !(sel_on && is_exit_brif_use(func, lp, u, a)) {
                bad = true;
            }
        }
        let latch_ok = if sel_on {
            // `a` must not be the `brif` condition or appear on `lp.latch`'s
            // non-`lp.h` branch arm (only in `lp.latch`'s edge to `lp.h`).
            match func.dfg.insts[lp.latch] {
                InstructionData::Jump { .. } => true,
                InstructionData::Brif { arg, blocks, .. } => {
                    func.dfg.resolve_aliases(arg) != a
                        && blocks.iter().all(|bc| {
                            bc.block(&func.dfg.value_lists) == lp.h
                                || !bc.args(&func.dfg.value_lists).any(|ba| {
                                    matches!(ba, BlockArg::Value(v) if func.dfg.resolve_aliases(v) == a)
                                })
                        })
                }
                _ => false,
            }
        } else {
            func.dfg
                .inst_values(lp.latch)
                .filter(|&v| func.dfg.resolve_aliases(v) == a)
                .count()
                == 1
        };
        if bad || on_latch == 0 || !latch_ok {
            continue;
        }
        out.push(AccLane { j, p, inst, op, accpos, ty, block });
    }
    out
}

enum AccKind {
    Op {
        cols: Vec<(usize, Pack)>,
    },
    /// `PLIRON_SLP_ACC_SEL`: full packed select tree rooted at `lanes`, plus
    /// every `p`-dependent scalar inst in `ctx.tree` (including `l.inst`) that
    /// must be removed when `l.p` is dropped from `lp.h`.
    Select {
        root: Pack,
        drop_insts: Vec<Inst>,
    },
}

/// A packed group, ready to emit.
struct AccPlan {
    lanes: Vec<AccLane>,
    kind: AccKind,
    vt: Type,
    emit: Inst,
}

fn acc_plan(
    func: &Function,
    dt: &DominatorTree,
    an: &crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    lp: &AccLoop,
    lanes: &[AccLane],
    x64: bool,
    cmp64: bool,
) -> Option<AccPlan> {
    let dead_set = std::cell::RefCell::new(FxHashSet::default());
    let us = Uses {
        shared: an.uses(func),
        dead: &dead_set,
        extra: FxHashMap::default(),
        covers: FxHashMap::default(),
        snap: func.dfg.num_insts(),
    };
    let inside = |i: Inst| func.layout.inst_block(i).is_some_and(|b| lp.body.contains(&b));
    let mut ps_iso = None;
    let mut s = 0;
    while s < lanes.len() {
        let ty = lanes[s].ty;
        let mut done = None;
        for &bytes in &[16u32, 8u32] {
            if x64 && bytes != 16 {
                continue;
            }
            let n = (bytes / ty.bytes()) as usize;
            if n < 2 || s + n > lanes.len() {
                continue;
            }
            let g = &lanes[s..s + n];
            if !g.iter().all(|l| {
                l.ty == ty && l.op == g[0].op && l.accpos == g[0].accpos && l.block == g[0].block
            }) {
                continue;
            }
            if g.iter().enumerate().any(|(i, a)| {
                g[i + 1..].iter().any(|b| b.inst == a.inst)
            }) {
                continue;
            }
            let block = g[0].block;
            let insts: Vec<Inst> = func.layout.block_insts(block).collect();
            let mut pos = PosMap::new(func);
            pos.load(&insts);
            let emit = g.iter().map(|l| pos_at(&pos, l.inst)).max().unwrap();
            let ps: Vec<Value> = g.iter().map(|l| l.p).collect();
            let is_sel = g[0].op == Opcode::Select;
            let mut ctx = Ctx {
                func,
                domtree: dt,
                pos: &pos,
                insts: &insts,
                block,
                emit,
                min_load: usize::MAX,
                uses: &us,
                members: FxHashSet::default(),
                tloads: Vec::new(),
                tree: FxHashSet::default(),
                na,
                ps_iso: &mut ps_iso,
                slot_derived: FxHashMap::default(),
                acc_params: is_sel.then_some(ps.as_slice()),
                cmp64: cmp64 || (is_sel && acc_sel_cmp64_on()),
                allow_fpromote_f16: false,
                w256_f32: false,
                used_acc_param: false,
                memo: is_sel.then(Vec::new),
            };
            let kind = if is_sel {
                let roots: Vec<Value> = g
                    .iter()
                    .map(|l| func.dfg.first_result(l.inst))
                    .collect();
                let Some(root) = ctx.pack(&roots, 0) else {
                    continue;
                };
                if !ctx.used_acc_param || matches!(root, Pack::Gather(_)) {
                    continue;
                }
                let (nops, ngath) = pack_ops_gathers(&root);
                if nops < 2 || (ngath > 0 && nops < ngath * 3) {
                    continue;
                }
                // Compute `D`: every inst in `ctx.tree` (sorted in block layout
                // order) that transitively depends on any `l.p`. Every in-loop
                // non-exit use of every `l.p` must lie in `D`, and every
                // non-root inst in `D` must have ALL its uses (anywhere in the
                // function) inside `D` so removing `l.p` and `D` leaves zero
                // dangling uses.
                let mut tree_in_blk: Vec<(usize, Inst)> = ctx
                    .tree
                    .iter()
                    .filter_map(|&i| pos_get(&pos, i).map(|p| (p, i)))
                    .collect();
                tree_in_blk.sort_unstable_by_key(|&(p, _)| p);
                let p_set: FxHashSet<Value> = ps.iter().copied().collect();
                let root_set: FxHashSet<Inst> = g.iter().map(|l| l.inst).collect();
                let mut d_set: FxHashSet<Inst> = FxHashSet::default();
                let mut d_vals: FxHashSet<Value> = FxHashSet::default();
                let mut drop_insts: Vec<Inst> = Vec::new();
                let mut pure_ok = true;
                for (_, i) in tree_in_blk {
                    let dep = func.dfg.inst_args(i).iter().any(|&v| {
                        let rv = func.dfg.resolve_aliases(v);
                        p_set.contains(&rv) || d_vals.contains(&rv)
                    });
                    if dep {
                        let op = func.dfg.insts[i].opcode();
                        if op.can_load()
                            || op.can_store()
                            || op.is_call()
                            || op.can_trap()
                            || op.other_side_effects()
                        {
                            pure_ok = false;
                            break;
                        }
                        d_set.insert(i);
                        drop_insts.push(i);
                        for &r in func.dfg.inst_results(i) {
                            d_vals.insert(func.dfg.resolve_aliases(r));
                        }
                    }
                }
                if !pure_ok || !root_set.iter().all(|i| d_set.contains(i)) {
                    continue;
                }
                let p_uses_ok = g.iter().all(|l| {
                    us.shared.sites(l.p).iter().all(|&(_, u)| {
                        d_set.contains(&u) || !inside(u) || is_exit_brif_use(func, lp, u, l.p)
                    })
                });
                if !p_uses_ok {
                    continue;
                }
                let d_uses_ok = drop_insts.iter().all(|&i| {
                    root_set.contains(&i)
                        || func.dfg.inst_results(i).iter().all(|&r| {
                            us.shared
                                .sites(func.dfg.resolve_aliases(r))
                                .iter()
                                .all(|&(_, u)| d_set.contains(&u))
                        })
                });
                if !d_uses_ok {
                    continue;
                }
                // Soundness guard: no emitted scalar leaf (`Gather`/`Splat`/
                // `ExtSplat`/`Load` base) may read a deleted `l.p` or any
                // result of `drop_insts`.
                let mut leaf_vals: FxHashSet<Value> = FxHashSet::default();
                pack_vals(&root, func, &mut leaf_vals);
                if leaf_vals
                    .iter()
                    .any(|v| p_set.contains(v) || d_vals.contains(v))
                {
                    continue;
                }
                AccKind::Select { root, drop_insts }
            } else {
                let nargs = func.dfg.inst_args(g[0].inst).len();
                let mut cols = Vec::new();
                let mut nops = 1;
                let mut ngath = 0;
                for q in 0..nargs {
                    if q == g[0].accpos {
                        continue;
                    }
                    let col: Vec<Value> = g
                        .iter()
                        .map(|l| func.dfg.resolve_aliases(func.dfg.inst_args(l.inst)[q]))
                        .collect();
                    let Some(pk) = ctx.pack(&col, 0) else {
                        cols.clear();
                        break;
                    };
                    if matches!(pk, Pack::Gather(_)) {
                        cols.clear();
                        break;
                    }
                    let (o, gth) = pack_ops_gathers(&pk);
                    nops += o;
                    ngath += gth;
                    cols.push((q, pk));
                }
                if cols.len() + 1 != nargs || (ngath > 0 && nops < ngath * 3) {
                    continue;
                }
                AccKind::Op { cols }
            };
            // The merged loads read at `emit`: nothing between the earliest
            // packed load and there may write what they read.
            let mut ok = true;
            if ctx.min_load != usize::MAX {
                let tloads = ctx.tloads.clone();
                for pp in ctx.min_load + 1..emit {
                    let i = insts[pp];
                    if !writer(func, i) {
                        continue;
                    }
                    let Some((il, isz, true)) = ctx.inst_lin(i) else {
                        ok = false;
                        break;
                    };
                    for &(li, lp_pos, ref la, le) in &tloads {
                        if lp_pos < pp && !ctx.mem_disjoint(i, &il, isz, li, la, le) {
                            ok = false;
                        }
                    }
                    if !ok {
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let Some(vt) = ty.by(n as u32) else { continue };
            done = Some(AccPlan {
                lanes: g.to_vec(),
                kind,
                vt,
                emit: insts[emit],
            });
            break;
        }
        if done.is_some() {
            return done;
        }
        s += 1;
    }
    None
}

fn acc_apply(func: &mut Function, us: &crate::uses::Uses, lp: &AccLoop, plan: AccPlan) {
    let AccPlan {
        lanes,
        kind,
        vt,
        emit,
    } = plan;
    let h = lp.h;
    let pv = func.dfg.append_block_param(h, vt);
    // Vector operand trees and the vector op, ahead of the last lane op.
    let (va, drop_insts): (Value, Vec<Inst>) = match kind {
        AccKind::Op { cols } => {
            let mut cur = FuncCursor::new(func).at_inst(emit);
            let nargs = cur.func.dfg.inst_args(lanes[0].inst).len();
            let mut ops: Vec<Value> = Vec::with_capacity(nargs);
            let mut ci = 0;
            for q in 0..nargs {
                if q == lanes[0].accpos {
                    ops.push(pv);
                } else {
                    let v = emit_pack(&mut cur, vt, &cols[ci].1, None);
                    debug_assert_eq!(cols[ci].0, q);
                    ci += 1;
                    ops.push(v);
                }
            }
            let va = emit_op(&mut cur, lanes[0].op, &ops);
            let drops = lanes.iter().map(|l| l.inst).collect();
            (va, drops)
        }
        AccKind::Select { root, drop_insts } => {
            let mut cur = FuncCursor::new(func).at_inst(emit);
            let mut memo = Some(Vec::new());
            let va = emit_pack_inner(&mut cur, vt, &root, None, Some(pv), &mut memo);
            (va, drop_insts)
        }
    };
    // Lane reads past the loop. Uses on an exit-only `brif` edge inside
    // `lp.body` are split into a single shared cold exit trampoline block per
    // `(brif, branch_slot)` so `extractlane` never executes inside the loop.
    let mut exit_tramps: FxHashMap<(Inst, usize), (Block, Inst)> = FxHashMap::default();
    let mut fix = |func: &mut Function, old: Value, vec: Value, k: u8, skip: &[Inst]| {
        let mut sites: Vec<Inst> = us.sites(old).iter().map(|&(_, u)| u).collect();
        sites.sort();
        sites.dedup();
        for u in sites {
            if skip.contains(&u) || func.layout.inst_block(u).is_none() {
                continue;
            }
            let in_loop = func
                .layout
                .inst_block(u)
                .is_some_and(|b| lp.body.contains(&b));
            if in_loop {
                for slot in 0..2 {
                    if let Some(&(_, jump_inst)) = exit_tramps.get(&(u, slot)) {
                        if func.dfg.inst_values(jump_inst).any(|v| v == old) {
                            let mut c = FuncCursor::new(func).at_inst(jump_inst);
                            let e = c.ins().extractlane(vec, k);
                            c.func
                                .dfg
                                .map_inst_values(jump_inst, |v| if v == old { e } else { v });
                        }
                        continue;
                    }
                    let exit_target = if let InstructionData::Brif { blocks, .. } = func.dfg.insts[u]
                    {
                        let bc = blocks[slot];
                        let dest = bc.block(&func.dfg.value_lists);
                        let uses_old = bc
                            .args(&func.dfg.value_lists)
                            .any(|ba| matches!(ba, BlockArg::Value(v) if v == old));
                        if !lp.body.contains(&dest) && uses_old {
                            Some((dest, bc.args(&func.dfg.value_lists).collect::<Vec<_>>()))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((old_dest, old_args)) = exit_target {
                        let tramp = func.dfg.make_block();
                        func.layout.append_block(tramp);
                        let jump_inst = {
                            let mut tc = FuncCursor::new(func).at_bottom(tramp);
                            tc.ins().jump(old_dest, &old_args)
                        };
                        let new_bc = cranelift_codegen::ir::BlockCall::new(
                            tramp,
                            [],
                            &mut func.dfg.value_lists,
                        );
                        if let InstructionData::Brif { blocks, .. } = &mut func.dfg.insts[u] {
                            blocks[slot] = new_bc;
                        }
                        exit_tramps.insert((u, slot), (tramp, jump_inst));
                        let mut c = FuncCursor::new(func).at_inst(jump_inst);
                        let e = c.ins().extractlane(vec, k);
                        c.func
                            .dfg
                            .map_inst_values(jump_inst, |v| if v == old { e } else { v });
                    }
                }
            } else {
                let mut c = FuncCursor::new(func).at_inst(u);
                let e = c.ins().extractlane(vec, k);
                c.func.dfg.map_inst_values(u, |v| if v == old { e } else { v });
            }
        }
    };
    for (k, l) in lanes.iter().enumerate() {
        let a = func.dfg.first_result(l.inst);
        fix(func, l.p, pv, k as u8, &drop_insts);
        fix(func, a, va, k as u8, &[lp.latch]);
    }
    // Entry edges: the initial vector from the lanes' initial values.
    for &ei in &lp.entries {
        let Some(mut args) = edge_args(func, ei, h) else { continue };
        let inits: Vec<Value> = lanes
            .iter()
            .map(|l| match args[l.j] {
                BlockArg::Value(v) => func.dfg.resolve_aliases(v),
                _ => unreachable!("acc lane entry arg"),
            })
            .collect();
        let mut c = FuncCursor::new(func).at_inst(ei);
        let iv = if inits.iter().all(|&v| v == inits[0]) {
            c.ins().splat(vt, inits[0])
        } else if let Some(bytes) = pack_vconst(c.func, &inits) {
            let ch = c
                .func
                .dfg
                .constants
                .insert(cranelift_codegen::ir::ConstantData::from(bytes.as_slice()));
            c.ins().vconst(vt, ch)
        } else if let Some(t) = (acc_init_on() && inits.len() == vt.lane_count() as usize)
            .then(|| init_tree(c.func, &inits, 3))
            .flatten()
            .filter(|t| !matches!(t, ITree::Splat(_)))
        {
            emit_itree(c.func, ei, vt, &t)
        } else {
            let mut v = c.ins().splat(vt, inits[0]);
            for (k, &x) in inits.iter().enumerate().skip(1) {
                v = c.ins().insertlane(v, x, k as u8);
            }
            v
        };
        args.push(BlockArg::Value(iv));
        set_edge_args(func, ei, h, args);
    }
    {
        let mut args = edge_args(func, lp.latch, h).unwrap();
        args.push(BlockArg::Value(va));
        set_edge_args(func, lp.latch, h, args);
    }
    // Drop the scalar lanes' params and edge slots, then all `p`-dependent
    // lane ops (in reverse order so no dead def briefly lingers).
    let drop: FxHashSet<usize> = lanes.iter().map(|l| l.j).collect();
    // If `lp.latch` also passes a lane's `a_k` into a kept shadow param slot
    // (`m != l.j`), materialize `extractlane(va, k)` right before `lp.latch`
    // for those kept slots before removing `l.inst`.
    let lane_a: Vec<Value> = lanes
        .iter()
        .map(|l| func.dfg.first_result(l.inst))
        .collect();
    let old: Vec<Value> = func.dfg.detach_block_params(h).as_slice(&func.dfg.value_lists).to_vec();
    for (k, &v) in old.iter().enumerate() {
        if drop.contains(&k) {
            continue;
        }
        let vty = func.dfg.value_type(v);
        let nv = func.dfg.append_block_param(h, vty);
        func.dfg.change_to_alias(v, nv);
    }
    let mut latch_ext: Vec<Option<Value>> = vec![None; lanes.len()];
    for &e in &lp.entries {
        let args: Vec<BlockArg> = edge_args(func, e, h)
            .unwrap()
            .into_iter()
            .enumerate()
            .filter(|(k, _)| !drop.contains(k))
            .map(|(_, a)| a)
            .collect();
        set_edge_args(func, e, h, args);
    }
    {
        let raw = edge_args(func, lp.latch, h).unwrap();
        let mut args: Vec<BlockArg> = Vec::with_capacity(raw.len());
        for (slot, ba) in raw.into_iter().enumerate() {
            if drop.contains(&slot) {
                continue;
            }
            if let BlockArg::Value(v) = ba
                && let Some(lane_idx) = lane_a.iter().position(|&av| av == v)
            {
                let ex = *latch_ext[lane_idx].get_or_insert_with(|| {
                    let mut c = FuncCursor::new(func).at_inst(lp.latch);
                    c.ins().extractlane(va, lane_idx as u8)
                });
                args.push(BlockArg::Value(ex));
            } else {
                args.push(ba);
            }
        }
        set_edge_args(func, lp.latch, h, args);
    }
    for &i in drop_insts.iter().rev() {
        func.layout.remove_inst(i);
        func.dfg.clear_results(i);
    }
}

/// `PLIRON_SLP_ACC`: pack loop-carried lane accumulators. At most 16 groups
/// per function; the CFG does not change, so one CFG/domtree serves all.
/// `PLIRON_SLP_ACC_INIT`: the initial vector of an accumulator group whose
/// lanes are one tree of lane-wise ops over adjacent loads and shared
/// scalars (`c[k] * hc`, image's `filter_symmetric_row`) is that tree on
/// vectors (`ldr q; fmul v, v, s[0]`), not `splat` + `insertlane` of the
/// scalar results.
fn acc_init_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SLP_ACC_INIT", "1"));
    *ON
}

enum ITree {
    Splat(Value),
    /// Adjacent loads `base + off + k * w`; the vector load goes ahead of
    /// `at`, the last of them, with no writer between the first and `at`.
    Load { at: Inst, base: Value, off: i64, flags: MemFlagsData },
    Op(Opcode, Vec<ITree>),
}

/// `base + k` through up to four constant adds.
fn split_const_addr(func: &Function, mut v: Value, mut off: i64) -> Option<(Value, i64)> {
    for _ in 0..4 {
        let Some(d) = func.dfg.value_def(v).inst() else { break };
        let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[d] else { break };
        let (a, b) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        let (r, k) = match (iconst_val(func, a), iconst_val(func, b)) {
            (_, Some(k)) => (a, k),
            (Some(k), None) => (b, k),
            _ => break,
        };
        off = off.checked_add(k)?;
        v = r;
    }
    i32::try_from(off).is_ok().then_some((v, off))
}

fn init_tree(func: &Function, vals: &[Value], depth: u32) -> Option<ITree> {
    if vals.iter().all(|&v| v == vals[0]) {
        return Some(ITree::Splat(vals[0]));
    }
    if depth == 0 {
        return None;
    }
    let defs: Vec<Inst> = vals.iter().map(|&v| func.dfg.value_def(v).inst()).collect::<Option<_>>()?;
    let op = func.dfg.insts[defs[0]].opcode();
    if defs.iter().any(|&d| func.dfg.insts[d].opcode() != op || func.dfg.inst_results(d).len() != 1) {
        return None;
    }
    let lt = func.dfg.value_type(vals[0]);
    match op {
        Opcode::Load => {
            let w = i64::from(lt.bytes());
            let mut acc: Vec<(Value, i64, MemFlagsData)> = Vec::new();
            for &d in &defs {
                let InstructionData::Load { arg, offset, flags, .. } = func.dfg.insts[d] else { return None };
                let fl = func.dfg.mem_flags[flags];
                if fl.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big) {
                    return None;
                }
                let (b, o) = split_const_addr(func, func.dfg.resolve_aliases(arg), i64::from(i32::from(offset)))?;
                acc.push((b, o, fl));
            }
            let (base, off, flags) = acc[0];
            if acc.iter().enumerate().any(|(k, a)| a.0 != base || a.1 != off + k as i64 * w || a.2 != flags) {
                return None;
            }
            let blk = func.layout.inst_block(defs[0])?;
            if defs.iter().any(|&d| func.layout.inst_block(d) != Some(blk)) {
                return None;
            }
            let first = *defs.iter().min_by(|a, b| func.layout.pp_cmp(**a, **b))?;
            let last = *defs.iter().max_by(|a, b| func.layout.pp_cmp(**a, **b))?;
            let mut i = first;
            let mut steps = 0;
            while i != last {
                if writer(func, i) {
                    return None;
                }
                steps += 1;
                if steps > 64 {
                    return None;
                }
                i = func.layout.next_inst(i)?;
            }
            Some(ITree::Load { at: last, base, off, flags })
        }
        Opcode::Fadd | Opcode::Fsub | Opcode::Fmul | Opcode::Iadd | Opcode::Isub | Opcode::Imul
        | Opcode::Band | Opcode::Bor | Opcode::Bxor => {
            let mut kids = Vec::with_capacity(2);
            for j in 0..2 {
                let col: Vec<Value> = defs
                    .iter()
                    .map(|&d| func.dfg.resolve_aliases(func.dfg.inst_args(d)[j]))
                    .collect();
                kids.push(init_tree(func, &col, depth - 1)?);
            }
            Some(ITree::Op(op, kids))
        }
        _ => None,
    }
}

fn emit_itree(func: &mut Function, ei: Inst, vt: Type, t: &ITree) -> Value {
    match t {
        ITree::Splat(v) => FuncCursor::new(func).at_inst(ei).ins().splat(vt, *v),
        ITree::Load { at, base, off, flags } => {
            FuncCursor::new(func).at_inst(*at).ins().load(vt, wide_flags(*flags), *base, *off as i32)
        }
        ITree::Op(op, kids) => {
            let a = emit_itree(func, ei, vt, &kids[0]);
            let b = emit_itree(func, ei, vt, &kids[1]);
            let mut c = FuncCursor::new(func).at_inst(ei);
            match op {
                Opcode::Fadd => c.ins().fadd(a, b),
                Opcode::Fsub => c.ins().fsub(a, b),
                Opcode::Fmul => c.ins().fmul(a, b),
                Opcode::Iadd => c.ins().iadd(a, b),
                Opcode::Isub => c.ins().isub(a, b),
                Opcode::Imul => c.ins().imul(a, b),
                Opcode::Band => c.ins().band(a, b),
                Opcode::Bor => c.ins().bor(a, b),
                _ => c.ins().bxor(a, b),
            }
        }
    }
}

fn run_acc(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    x64: bool,
    cmp64: bool,
) -> usize {
    let loops = {
        let (cfg, dt) = an.cfg_dt(func);
        acc_loops(func, cfg, dt)
    };
    if loops.is_empty() {
        return 0;
    }
    func.dfg.resolve_all_aliases();
    let mut n = 0;
    for lp in &loops {
        for _ in 0..4 {
            if n >= 16 {
                return n;
            }
            let plan = {
                an.cfg_dt(func);
                let an_ref = &*an;
                let us = an_ref.uses(func);
                let lanes = acc_lanes(func, &us, lp);
                if lanes.len() < 2 {
                    None
                } else {
                    acc_plan(func, an_ref.domtree(), an_ref, na, lp, &lanes, x64, cmp64)
                        .map(|p| (p, us))
                }
            };
            let Some((plan, us)) = plan else { break };
            if pliron_cfg::env_is("PLIRON_XPACK_DEBUG", "1") {
                tracing::debug!(target: "pliron::slp", "slpacc: {} lanes at {}", plan.lanes.len(), lp.h);
            }
            acc_apply(func, &us, lp, plan);
            // The next group may take a param this one re-created as an
            // alias: its outside uses must name the param itself.
            func.dfg.resolve_all_aliases();
            an.invalidate(func);
            n += 1;
        }
        if acc_partial_on() && n < 16 {
            for _ in 0..4 {
                if n >= 16 {
                    return n;
                }
                if !run_acc_partial_loop(func, an, na, lp) {
                    break;
                }
                func.dfg.resolve_all_aliases();
                an.invalidate(func);
                n += 1;
            }
        }
    }
    n
}

// ---- `PLIRON_SLP_ACC_PARTIAL`: partial-width `i16x8` Paeth-style byte loops ----

struct PaethLane {
    a_j: usize,
    c_j: usize,
    /// Optional strength-reduced shadow param `s = imul(c, 3)`.
    shadow_j: Option<usize>,
    curr_ld: Inst,
    curr_arg: Value,
    curr_imm: i64,
    curr_lin: Lin,
    curr_flags: MemFlagsData,
    prev_ld: Inst,
    prev_arg: Value,
    prev_imm: i64,
    prev_lin: Lin,
    prev_flags: MemFlagsData,
    /// Optional separate reload of `prev` feeding `c_next` on the back edge.
    prev_ld2: Option<(Inst, Value, i64, MemFlagsData)>,
    st: Inst,
}

/// Match `uload8.{i16,i32}` (optionally wrapped in `ireduce.i16`) or
/// `uextend.i16(load.i8)`. Returns `(load_inst, val_arg, imm_off, flags, opt_wrap)`.
fn match_u8_to_i16_load(
    func: &Function,
    blk: Block,
    v: Value,
) -> Option<(Inst, Value, i64, MemFlagsData, Option<Inst>)> {
    use cranelift_codegen::ir::Endianness;
    let v = func.dfg.resolve_aliases(v);
    if func.dfg.value_type(v) != cranelift_codegen::ir::types::I16 {
        return None;
    }
    let ValueDef::Result(inst, 0) = func.dfg.try_value_def(v)? else {
        return None;
    };
    if func.layout.inst_block(inst) != Some(blk) {
        return None;
    }
    let check_ld = |li: Inst| -> Option<(Inst, Value, i64, MemFlagsData)> {
        match func.dfg.insts[li] {
            InstructionData::Load {
                opcode,
                arg,
                offset,
                flags,
            } if matches!(opcode, Opcode::Uload8 | Opcode::Load) => {
                let fl = func.dfg.mem_flags[flags];
                if !fl.notrap() || fl.explicit_endianness() == Some(Endianness::Big) {
                    return None;
                }
                if opcode == Opcode::Load
                    && func.dfg.value_type(func.dfg.first_result(li))
                        != cranelift_codegen::ir::types::I8
                {
                    return None;
                }
                Some((
                    li,
                    func.dfg.resolve_aliases(arg),
                    i64::from(i32::from(offset)),
                    fl,
                ))
            }
            _ => None,
        }
    };
    match func.dfg.insts[inst] {
        InstructionData::Load {
            opcode: Opcode::Uload8,
            ..
        } => {
            let (li, arg, off, fl) = check_ld(inst)?;
            Some((li, arg, off, fl, None))
        }
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => {
            let arg = func.dfg.resolve_aliases(arg);
            let ValueDef::Result(li, 0) = func.dfg.try_value_def(arg)? else {
                return None;
            };
            if func.layout.inst_block(li) != Some(blk) {
                return None;
            }
            if func.dfg.insts[li].opcode() != Opcode::Uload8 {
                return None;
            }
            let (li, a, off, fl) = check_ld(li)?;
            Some((li, a, off, fl, Some(inst)))
        }
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => {
            let arg = func.dfg.resolve_aliases(arg);
            let ValueDef::Result(li, 0) = func.dfg.try_value_def(arg)? else {
                return None;
            };
            if func.layout.inst_block(li) != Some(blk) {
                return None;
            }
            if func.dfg.insts[li].opcode() != Opcode::Load {
                return None;
            }
            let (li, a, off, fl) = check_ld(li)?;
            Some((li, a, off, fl, Some(inst)))
        }
        _ => None,
    }
}

/// True if `v` is proven to fit in `0..=255` on entry to the loop.
fn proven_u8_i16(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if let Some(k) = const_int(func, v, 4) {
        return (0..=255).contains(&(k as u16));
    }
    let Some(ValueDef::Result(inst, 0)) = func.dfg.try_value_def(v) else {
        return false;
    };
    match func.dfg.insts[inst] {
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => func.dfg.value_type(func.dfg.resolve_aliases(arg)) == cranelift_codegen::ir::types::I8,
        InstructionData::Load {
            opcode: Opcode::Uload8,
            ..
        } => true,
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => {
            let arg = func.dfg.resolve_aliases(arg);
            matches!(
                func.dfg.try_value_def(arg),
                Some(ValueDef::Result(li, 0)) if func.dfg.insts[li].opcode() == Opcode::Uload8
            )
        }
        _ => false,
    }
}

fn match_imul3_i16(func: &Function, v: Value) -> Option<(Value, Inst)> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(inst, 0) = func.dfg.try_value_def(v)? else {
        return None;
    };
    let InstructionData::Binary {
        opcode: Opcode::Imul,
        args: [x, y],
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
    if const_int(func, y, 4).map(|k| k as u16) == Some(3) {
        Some((x, inst))
    } else if const_int(func, x, 4).map(|k| k as u16) == Some(3) {
        Some((y, inst))
    } else {
        None
    }
}

/// Match `icmp` equivalent to `lhs >= rhs` (returning `true`) or `lhs < rhs`
/// (returning `false`) for signed `i16`.
fn match_icmp_sge(func: &Function, blk: Block, v: Value, lhs: Value, rhs: Value) -> Option<(Inst, bool)> {
    use cranelift_codegen::ir::condcodes::IntCC;
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(inst, 0) = func.dfg.try_value_def(v)? else {
        return None;
    };
    if func.layout.inst_block(inst) != Some(blk) {
        return None;
    }
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [a, b],
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    match cond {
        IntCC::SignedGreaterThanOrEqual if a == lhs && b == rhs => Some((inst, true)),
        IntCC::SignedLessThanOrEqual if a == rhs && b == lhs => Some((inst, true)),
        IntCC::SignedLessThan if a == lhs && b == rhs => Some((inst, false)),
        IntCC::SignedGreaterThan if a == rhs && b == lhs => Some((inst, false)),
        _ => None,
    }
}

/// Match `icmp` equivalent to `lhs <= rhs` (returning `true`) or `lhs > rhs`
/// (returning `false`) for signed `i16`.
fn match_icmp_sle(func: &Function, blk: Block, v: Value, lhs: Value, rhs: Value) -> Option<(Inst, bool)> {
    use cranelift_codegen::ir::condcodes::IntCC;
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(inst, 0) = func.dfg.try_value_def(v)? else {
        return None;
    };
    if func.layout.inst_block(inst) != Some(blk) {
        return None;
    }
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [a, b],
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    match cond {
        IntCC::SignedLessThanOrEqual if a == lhs && b == rhs => Some((inst, true)),
        IntCC::SignedGreaterThanOrEqual if a == rhs && b == lhs => Some((inst, true)),
        IntCC::SignedGreaterThan if a == lhs && b == rhs => Some((inst, false)),
        IntCC::SignedLessThan if a == rhs && b == lhs => Some((inst, false)),
        _ => None,
    }
}

fn match_paeth_channel(
    func: &Function,
    us: &crate::uses::Uses,
    lp: &AccLoop,
    bargs: &[BlockArg],
    params: &[Value],
    param_idx: &FxHashMap<Value, usize>,
    a_j: usize,
) -> Option<PaethLane> {
    use cranelift_codegen::ir::Endianness;
    let h = lp.h;
    let a_p = params[a_j];
    if func.dfg.value_type(a_p) != cranelift_codegen::ir::types::I16 {
        return None;
    }
    let Some(BlockArg::Value(a_next)) = bargs.get(a_j).copied() else {
        return None;
    };
    let a_next = func.dfg.resolve_aliases(a_next);
    let ValueDef::Result(a_next_inst, 0) = func.dfg.try_value_def(a_next)? else {
        return None;
    };
    if func.layout.inst_block(a_next_inst) != Some(h) {
        return None;
    }
    let InstructionData::Unary {
        opcode: Opcode::Uextend,
        arg: out_u8,
    } = func.dfg.insts[a_next_inst]
    else {
        return None;
    };
    let out_u8 = func.dfg.resolve_aliases(out_u8);
    if func.dfg.value_type(out_u8) != cranelift_codegen::ir::types::I8 {
        return None;
    }
    let ValueDef::Result(out_inst, 0) = func.dfg.try_value_def(out_u8)? else {
        return None;
    };
    if func.layout.inst_block(out_inst) != Some(h) {
        return None;
    }
    let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args: [oa0, oa1],
    } = func.dfg.insts[out_inst]
    else {
        return None;
    };
    let (oa0, oa1) = (func.dfg.resolve_aliases(oa0), func.dfg.resolve_aliases(oa1));
    // Try both operand orders for `curr_ld + ireduce.i8(sel2)`.
    let (curr_val, pred_u8) = {
        let is_red = |v: Value| {
            matches!(
                func.dfg.try_value_def(v),
                Some(ValueDef::Result(i, 0))
                    if func.layout.inst_block(i) == Some(h)
                        && func.dfg.insts[i].opcode() == Opcode::Ireduce
            )
        };
        if is_red(oa1) {
            (oa0, oa1)
        } else if is_red(oa0) {
            (oa1, oa0)
        } else {
            return None;
        }
    };
    let ValueDef::Result(curr_ld, 0) = func.dfg.try_value_def(curr_val)? else {
        return None;
    };
    if func.layout.inst_block(curr_ld) != Some(h) {
        return None;
    }
    let InstructionData::Load {
        opcode: Opcode::Load,
        arg: curr_arg,
        offset: curr_off,
        flags: curr_fl_id,
    } = func.dfg.insts[curr_ld]
    else {
        return None;
    };
    let curr_flags = func.dfg.mem_flags[curr_fl_id];
    if !curr_flags.notrap() || curr_flags.explicit_endianness() == Some(Endianness::Big) {
        return None;
    }
    let curr_arg = func.dfg.resolve_aliases(curr_arg);
    let curr_imm = i64::from(i32::from(curr_off));
    let (ck, co) = lin(func, curr_arg)?;
    let curr_lin = (ck, co + curr_imm);

    // `out_u8` must feed `a_next_inst` and one matching `store.i8` (and nothing else).
    let mut st_opt = None;
    for &(_, u) in us.sites(out_u8) {
        if u == a_next_inst {
            continue;
        }
        if st_opt.is_some() || func.layout.inst_block(u) != Some(h) {
            return None;
        }
        let InstructionData::Store {
            opcode: Opcode::Store,
            args: [sv, sa],
            offset: soff,
            flags: sfl_id,
        } = func.dfg.insts[u]
        else {
            return None;
        };
        let sfl = func.dfg.mem_flags[sfl_id];
        if !sfl.notrap()
            || sfl.explicit_endianness() == Some(Endianness::Big)
            || func.dfg.resolve_aliases(sv) != out_u8
        {
            return None;
        }
        let (sk, so) = lin(func, func.dfg.resolve_aliases(sa))?;
        if (sk, so + i64::from(i32::from(soff))) != curr_lin {
            return None;
        }
        st_opt = Some(u);
    }
    let st = st_opt?;

    // Unpack `ireduce.i8(sel2)`.
    let ValueDef::Result(pred_inst, 0) = func.dfg.try_value_def(pred_u8)? else {
        return None;
    };
    let InstructionData::Unary {
        opcode: Opcode::Ireduce,
        arg: sel2_v,
    } = func.dfg.insts[pred_inst]
    else {
        return None;
    };
    let sel2_v = func.dfg.resolve_aliases(sel2_v);
    let ValueDef::Result(sel2_inst, 0) = func.dfg.try_value_def(sel2_v)? else {
        return None;
    };
    if func.layout.inst_block(sel2_inst) != Some(h) {
        return None;
    }
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: [c2_v, t2_v, f2_v],
    } = func.dfg.insts[sel2_inst]
    else {
        return None;
    };
    let (c2_v, t2_v, f2_v) = (
        func.dfg.resolve_aliases(c2_v),
        func.dfg.resolve_aliases(t2_v),
        func.dfg.resolve_aliases(f2_v),
    );
    // Find `(max_ab, sel1)` from `sel2` (handling inverted compare polarity).
    let try_sel2 = |max_ab: Value, sel1_v: Value, expect_sle: bool| -> Option<(
        Inst,
        Inst,
        Value,
        usize,
        Value,
        Value,
        Inst,
        Inst,
        Inst,
        Inst,
        Inst,
        Inst,
        Value,
        i64,
        MemFlagsData,
        Option<Inst>,
        Option<(usize, Value, Inst)>,
    )> {
        let ValueDef::Result(max_inst, 0) = func.dfg.try_value_def(max_ab)? else {
            return None;
        };
        if func.layout.inst_block(max_inst) != Some(h) {
            return None;
        }
        let InstructionData::Binary {
            opcode: Opcode::Smax,
            args: [mx0, mx1],
        } = func.dfg.insts[max_inst]
        else {
            return None;
        };
        let (mx0, mx1) = (func.dfg.resolve_aliases(mx0), func.dfg.resolve_aliases(mx1));
        let b_val = if mx0 == a_p {
            mx1
        } else if mx1 == a_p {
            mx0
        } else {
            return None;
        };
        let ValueDef::Result(sel1_inst, 0) = func.dfg.try_value_def(sel1_v)? else {
            return None;
        };
        if func.layout.inst_block(sel1_inst) != Some(h) {
            return None;
        }
        let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: [c1_v, t1_v, f1_v],
        } = func.dfg.insts[sel1_inst]
        else {
            return None;
        };
        let (c1_v, t1_v, f1_v) = (
            func.dfg.resolve_aliases(c1_v),
            func.dfg.resolve_aliases(t1_v),
            func.dfg.resolve_aliases(f1_v),
        );
        // `sel1 = select(p >= max, min, c)` (or flipped polarity).
        let (min_ab, c_p, expect_sge) = if let Some(&_) = param_idx.get(&f1_v) {
            (t1_v, f1_v, true)
        } else if let Some(&_) = param_idx.get(&t1_v) {
            (f1_v, t1_v, false)
        } else {
            return None;
        };
        let c_j = *param_idx.get(&c_p)?;
        if c_j == a_j || func.dfg.value_type(c_p) != cranelift_codegen::ir::types::I16 {
            return None;
        }
        let ValueDef::Result(min_inst, 0) = func.dfg.try_value_def(min_ab)? else {
            return None;
        };
        if func.layout.inst_block(min_inst) != Some(h) {
            return None;
        }
        let InstructionData::Binary {
            opcode: Opcode::Smin,
            args: [mn0, mn1],
        } = func.dfg.insts[min_inst]
        else {
            return None;
        };
        let (mn0, mn1) = (func.dfg.resolve_aliases(mn0), func.dfg.resolve_aliases(mn1));
        if !((mn0 == a_p && mn1 == b_val) || (mn0 == b_val && mn1 == a_p)) {
            return None;
        }
        // Extract `p_val` from `c2_v` (`p <= min` or `p > min`).
        let ValueDef::Result(cmp2_inst, 0) = func.dfg.try_value_def(c2_v)? else {
            return None;
        };
        if func.layout.inst_block(cmp2_inst) != Some(h) {
            return None;
        }
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            args: [ca, cb],
            ..
        } = func.dfg.insts[cmp2_inst]
        else {
            return None;
        };
        let (ca, cb) = (func.dfg.resolve_aliases(ca), func.dfg.resolve_aliases(cb));
        let p_val = if cb == min_ab {
            ca
        } else if ca == min_ab {
            cb
        } else {
            return None;
        };
        let (cmp2_i, pol2) = match_icmp_sle(func, h, c2_v, p_val, min_ab)?;
        if pol2 != expect_sle {
            return None;
        }
        let (cmp1_i, pol1) = match_icmp_sge(func, h, c1_v, p_val, max_ab)?;
        if pol1 != expect_sge {
            return None;
        }
        // `p_val = isub(c3, iadd(a_p, b_val))`.
        let ValueDef::Result(p_inst, 0) = func.dfg.try_value_def(p_val)? else {
            return None;
        };
        if func.layout.inst_block(p_inst) != Some(h) {
            return None;
        }
        let InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [c3_v, sum_v],
        } = func.dfg.insts[p_inst]
        else {
            return None;
        };
        let (c3_v, sum_v) = (func.dfg.resolve_aliases(c3_v), func.dfg.resolve_aliases(sum_v));
        let ValueDef::Result(sum_inst, 0) = func.dfg.try_value_def(sum_v)? else {
            return None;
        };
        if func.layout.inst_block(sum_inst) != Some(h) {
            return None;
        }
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [sa0, sa1],
        } = func.dfg.insts[sum_inst]
        else {
            return None;
        };
        let (sa0, sa1) = (func.dfg.resolve_aliases(sa0), func.dfg.resolve_aliases(sa1));
        if !((sa0 == a_p && sa1 == b_val) || (sa0 == b_val && sa1 == a_p)) {
            return None;
        }
        // `c3_v` is either `imul(c_p, 3)` inside `h` or a shadow param `s_p`.
        let mut c3_inst_opt = None;
        let mut shadow = None;
        if let Some((x, mi)) = match_imul3_i16(func, c3_v)
            && x == c_p
            && func.layout.inst_block(mi) == Some(h)
        {
            c3_inst_opt = Some(mi);
        } else if let Some(&s_j) = param_idx.get(&c3_v) {
            if s_j == a_j || s_j == c_j {
                return None;
            }
            let Some(BlockArg::Value(s_next)) = bargs.get(s_j).copied() else {
                return None;
            };
            let Some(BlockArg::Value(c_next_chk)) = bargs.get(c_j).copied() else {
                return None;
            };
            let c_next_chk = func.dfg.resolve_aliases(c_next_chk);
            let (sx, s_next_inst) = match_imul3_i16(func, s_next)?;
            if sx != c_next_chk || func.layout.inst_block(s_next_inst) != Some(h) {
                return None;
            }
            // Verify every entry edge satisfies `s_init == c_init * 3`.
            for &ei in &lp.entries {
                let eargs = edge_args(func, ei, h)?;
                let (BlockArg::Value(si), BlockArg::Value(ci)) = (eargs[s_j], eargs[c_j]) else {
                    return None;
                };
                let (si, ci) = (func.dfg.resolve_aliases(si), func.dfg.resolve_aliases(ci));
                let ok_const = match (const_int(func, si, 4), const_int(func, ci, 4)) {
                    (Some(sv), Some(cv)) => (sv as u16) == (cv as u16).wrapping_mul(3),
                    _ => false,
                };
                let ok_mul = match_imul3_i16(func, si).is_some_and(|(x, _)| x == ci);
                if !ok_const && !ok_mul {
                    return None;
                }
            }
            shadow = Some((s_j, c3_v, s_next_inst));
        } else {
            return None;
        }
        let (prev_ld, prev_arg, prev_imm, prev_flags, prev_wrap) =
            match_u8_to_i16_load(func, h, b_val)?;
        Some((
            sel1_inst, cmp1_i, c_p, c_j, max_ab, min_ab, max_inst, min_inst, cmp2_i, p_inst,
            sum_inst, prev_ld, prev_arg, prev_imm, prev_flags, prev_wrap, shadow,
        ))
    };

    let (
        sel1_inst,
        cmp1_i,
        c_p,
        c_j,
        _max_ab,
        _min_ab,
        max_inst,
        min_inst,
        cmp2_i,
        p_inst,
        sum_inst,
        prev_ld,
        prev_arg,
        prev_imm,
        prev_flags,
        prev_wrap,
        shadow,
    ) = try_sel2(t2_v, f2_v, true).or_else(|| try_sel2(f2_v, t2_v, false))?;

    let (pk, po) = lin(func, prev_arg)?;
    let prev_lin = (pk, po + prev_imm);

    // Match `c_next` on `lp.latch`: either `b_val` itself or a matching reload.
    let Some(BlockArg::Value(c_next)) = bargs.get(c_j).copied() else {
        return None;
    };
    let c_next = func.dfg.resolve_aliases(c_next);
    let b_val = func.dfg.first_result(prev_wrap.unwrap_or(prev_ld));
    let mut prev_ld2 = None;
    let mut extra_tree = Vec::new();
    if c_next != b_val {
        let (l2, a2, o2, fl2, w2) = match_u8_to_i16_load(func, h, c_next)?;
        let (k2, ko2) = lin(func, a2)?;
        if (k2, ko2 + o2) != prev_lin {
            return None;
        }
        prev_ld2 = Some((l2, a2, o2, fl2));
        extra_tree.push(l2);
        if let Some(w) = w2 {
            extra_tree.push(w);
        }
    }

    // Verify entry range soundness (`a_init`, `c_init` in `0..=255`).
    for &ei in &lp.entries {
        let eargs = edge_args(func, ei, h)?;
        let (BlockArg::Value(ai), BlockArg::Value(ci)) = (eargs[a_j], eargs[c_j]) else {
            return None;
        };
        if !proven_u8_i16(func, ai) || !proven_u8_i16(func, ci) {
            return None;
        }
    }

    // Collect every inst belonging exclusively to this channel.
    let mut tree = vec![
        curr_ld,
        prev_ld,
        sum_inst,
        p_inst,
        min_inst,
        max_inst,
        cmp1_i,
        cmp2_i,
        sel1_inst,
        sel2_inst,
        pred_inst,
        out_inst,
        a_next_inst,
    ];
    if let Some(w) = prev_wrap {
        tree.push(w);
    }
    if let Some(mi) = {
        // Re-check whether `c3` was an in-block `imul(c_p, 3)` (not a shadow param).
        if shadow.is_none() {
            let InstructionData::Binary {
                args: [c3_v, _], ..
            } = func.dfg.insts[p_inst]
            else {
                return None;
            };
            match_imul3_i16(func, c3_v).map(|(_, mi)| mi)
        } else {
            None
        }
    } {
        tree.push(mi);
    }
    if let Some((_, _, s_next_inst)) = shadow {
        tree.push(s_next_inst);
    }
    tree.extend(extra_tree);

    let tree_set: FxHashSet<Inst> = tree.iter().copied().collect();
    // Helper: is `u` a completely dead pure inst (safe to ignore / removed by DCE)?
    let is_dead_pure = |u: Inst| -> bool {
        let op = func.dfg.insts[u].opcode();
        !op.can_load()
            && !op.can_store()
            && !op.is_call()
            && !op.can_trap()
            && !op.other_side_effects()
            && !op.is_branch()
            && !op.is_return()
            && func
                .dfg
                .inst_results(u)
                .iter()
                .all(|&r| us.sites(func.dfg.resolve_aliases(r)).is_empty())
    };
    // Verify `a_p`, `c_p`, and `shadow.s_p` have NO uses outside `tree_set`.
    for &p in &[Some(a_p), Some(c_p), shadow.map(|x| x.1)] {
        let Some(p) = p else { continue };
        if us.sites(p)
            .iter()
            .any(|&(_, u)| !tree_set.contains(&u) && !is_dead_pure(u))
        {
            return None;
        }
    }
    // Verify no result of `tree` escapes outside `tree_set` (except `a_next`,
    // `c_next`, `s_next` on `lp.latch`'s exact slots).
    let s_next_val = shadow.map(|(_, _, si)| func.dfg.first_result(si));
    let latch_slot_ok = |val: Value, want_slot: usize| -> bool {
        match func.dfg.insts[lp.latch] {
            InstructionData::Jump { .. } => true,
            InstructionData::Brif { arg, blocks, .. } => {
                func.dfg.resolve_aliases(arg) != val
                    && blocks.iter().all(|bc| {
                        if bc.block(&func.dfg.value_lists) == h {
                            bc.args(&func.dfg.value_lists)
                                .enumerate()
                                .all(|(k, ba)| {
                                    k == want_slot
                                        || !matches!(ba, BlockArg::Value(v) if func.dfg.resolve_aliases(v) == val)
                                })
                        } else {
                            !bc.args(&func.dfg.value_lists).any(|ba| {
                                matches!(ba, BlockArg::Value(v) if func.dfg.resolve_aliases(v) == val)
                            })
                        }
                    })
            }
            _ => false,
        }
    };
    for &ti in &tree {
        for &r in func.dfg.inst_results(ti) {
            let rv = func.dfg.resolve_aliases(r);
            for &(_, u) in us.sites(rv) {
                if tree_set.contains(&u) || is_dead_pure(u) {
                    continue;
                }
                if u == st && rv == out_u8 {
                    continue;
                }
                if u == lp.latch {
                    if rv == a_next && latch_slot_ok(rv, a_j) {
                        continue;
                    }
                    if rv == c_next && latch_slot_ok(rv, c_j) {
                        continue;
                    }
                    if let Some((_, _, _)) = shadow
                        && Some(rv) == s_next_val
                        && latch_slot_ok(rv, shadow.unwrap().0)
                    {
                        continue;
                    }
                }
                return None;
            }
        }
    }

    Some(PaethLane {
        a_j,
        c_j,
        shadow_j: shadow.map(|x| x.0),
        curr_ld,
        curr_arg,
        curr_imm,
        curr_lin,
        curr_flags,
        prev_ld,
        prev_arg,
        prev_imm,
        prev_lin,
        prev_flags,
        prev_ld2,
        st,
    })
}

fn load_nbytes_i8x16(
    cur: &mut FuncCursor,
    n: usize,
    zero_v16: Value,
    base: Value,
    off: i32,
    flags: MemFlagsData,
) -> Value {
    use cranelift_codegen::ir::{Endianness, types};
    let fl = wide_flags(flags);
    let mut bfl = MemFlagsData::new();
    bfl.set_endianness(Endianness::Little);
    match n {
        2 => {
            let w = cur.ins().load(types::I16, fl, base, off);
            let v = cur.ins().insertlane(zero_v16, w, 0);
            cur.ins().bitcast(types::I8X16, bfl, v)
        }
        4 => {
            let w = cur.ins().load(types::I32, fl, base, off);
            let z = cur.ins().bitcast(types::I32X4, bfl, zero_v16);
            let v = cur.ins().insertlane(z, w, 0);
            cur.ins().bitcast(types::I8X16, bfl, v)
        }
        8 => {
            let w = cur.ins().load(types::I64, fl, base, off);
            let z = cur.ins().bitcast(types::I64X2, bfl, zero_v16);
            let v = cur.ins().insertlane(z, w, 0);
            cur.ins().bitcast(types::I8X16, bfl, v)
        }
        _ => unreachable!("partial paeth width must be 2, 4, or 8"),
    }
}

fn store_nbytes_i8x16(
    cur: &mut FuncCursor,
    n: usize,
    out_i8: Value,
    base: Value,
    off: i32,
    flags: MemFlagsData,
) {
    use cranelift_codegen::ir::{Endianness, types};
    let fl = wide_flags(flags);
    let mut bfl = MemFlagsData::new();
    bfl.set_endianness(Endianness::Little);
    let w = match n {
        2 => {
            let v = cur.ins().bitcast(types::I16X8, bfl, out_i8);
            cur.ins().extractlane(v, 0)
        }
        4 => {
            let v = cur.ins().bitcast(types::I32X4, bfl, out_i8);
            cur.ins().extractlane(v, 0)
        }
        8 => {
            let v = cur.ins().bitcast(types::I64X2, bfl, out_i8);
            cur.ins().extractlane(v, 0)
        }
        _ => unreachable!("partial paeth width must be 2, 4, or 8"),
    };
    cur.ins().store(fl, w, base, off);
}

fn run_acc_partial_loop(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    na: &FxHashSet<Value>,
    lp: &AccLoop,
) -> bool {
    // Restrict to single-block natural loops (e.g. `png::filter::unfilter`
    // 2/3/4/6/8-bpp Paeth loops).
    if lp.body.len() != 1 {
        return false;
    }
    let h = lp.h;
    let chosen: Option<(Vec<PaethLane>, bool)> = {
        an.cfg_dt(func);
        let an_ref = &*an;
        let us = an_ref.uses(func);
        let Some(bargs) = edge_args(func, lp.latch, h) else {
            return false;
        };
        let params: Vec<Value> = func.dfg.block_params(h).to_vec();
        let param_idx: FxHashMap<Value, usize> = params
            .iter()
            .enumerate()
            .map(|(i, &p)| (p, i))
            .collect();
        let mut cands = Vec::new();
        for a_j in 0..params.len() {
            if let Some(l) = match_paeth_channel(func, &us, lp, &bargs, &params, &param_idx, a_j) {
                cands.push(l);
            }
        }
        if cands.len() < 2 {
            return false;
        }
        let insts: Vec<Inst> = func.layout.block_insts(h).collect();
        let mut pos = PosMap::new(func);
        pos.load(&insts);
        let dead_set = std::cell::RefCell::new(FxHashSet::default());
        let us_ctx = Uses {
            shared: us.clone(),
            dead: &dead_set,
            extra: FxHashMap::default(),
            covers: FxHashMap::default(),
            snap: func.dfg.num_insts(),
        };
        let mut ps_iso = None;
        let mut ctx = Ctx {
            func,
            domtree: an_ref.domtree(),
            pos: &pos,
            insts: &insts,
            block: h,
            emit: insts.len().saturating_sub(1),
            min_load: usize::MAX,
            uses: &us_ctx,
            members: FxHashSet::default(),
            tloads: Vec::new(),
            tree: FxHashSet::default(),
            na,
            ps_iso: &mut ps_iso,
            slot_derived: FxHashMap::default(),
            acc_params: None,
            cmp64: false,
            allow_fpromote_f16: false,
            w256_f32: false,
            used_acc_param: false,
            memo: None,
        };
        // Group by `(curr_lin.0, prev_lin.0)` and sort by `curr_lin.1`.
        let mut by_base: Vec<(
            (SmallVec<[(LinBase, i64); 8]>, SmallVec<[(LinBase, i64); 8]>),
            Vec<usize>,
        )> = Vec::new();
        for (i, l) in cands.iter().enumerate() {
            if let Some((_, idxs)) = by_base
                .iter_mut()
                .find(|(k, _)| k.0 == l.curr_lin.0 && k.1 == l.prev_lin.0)
            {
                idxs.push(i);
            } else {
                by_base.push(((l.curr_lin.0.clone(), l.prev_lin.0.clone()), vec![i]));
            }
        }
        by_base.sort_by_key(|(_, idxs)| std::cmp::Reverse(idxs.len()));
        let mut pick: Option<(Vec<usize>, bool)> = None;
        for (_, mut idxs) in by_base {
            idxs.sort_by_key(|&i| cands[i].curr_lin.1);
            // Find maximal contiguous runs stepping +1 on both `curr` and `prev`.
            let mut rs = 0;
            while rs < idxs.len() {
                let mut re = rs + 1;
                while re < idxs.len() {
                    let prev = &cands[idxs[re - 1]];
                    let cur = &cands[idxs[re]];
                    if cur.curr_lin.1 == prev.curr_lin.1 + 1
                        && cur.prev_lin.1 == prev.prev_lin.1 + 1
                    {
                        re += 1;
                    } else {
                        break;
                    }
                }
                let run = &idxs[rs..re];
                let rlen = run.len();
                let (start, width) = if rlen >= 8 {
                    (0, 8)
                } else if rlen >= 4 {
                    (0, 4)
                } else if rlen == 3 {
                    // For 3-bpp, leave byte 0 scalar at offset +0 and pack bytes 1..3.
                    (1, 2)
                } else if rlen >= 2 {
                    (0, 2)
                } else {
                    rs = re;
                    continue;
                };
                let g = &run[start..start + width];
                // Ensure distinct header params and distinct insts across lanes.
                let mut seen_p = FxHashSet::default();
                let mut uniq = true;
                for &idx in g {
                    let l = &cands[idx];
                    if !seen_p.insert(l.a_j)
                        || !seen_p.insert(l.c_j)
                        || l.shadow_j.is_some_and(|sj| !seen_p.insert(sj))
                    {
                        uniq = false;
                        break;
                    }
                }
                if !uniq {
                    rs = re;
                    continue;
                }
                let g0 = &cands[g[0]];
                if i32::try_from(g0.curr_imm).is_err() || i32::try_from(g0.prev_imm).is_err() {
                    rs = re;
                    continue;
                }
                let member_stores: FxHashSet<Inst> = g.iter().map(|&i| cands[i].st).collect();
                let curr_min = g.iter().map(|&i| pos_at(&pos, cands[i].curr_ld)).min().unwrap();
                let prev_min = g.iter().map(|&i| pos_at(&pos, cands[i].prev_ld)).min().unwrap();
                let st_max = g.iter().map(|&i| pos_at(&pos, cands[i].st)).max().unwrap();
                // Lane 0's address values must dominate the merged load/store points.
                if !ctx.avail_at(g0.curr_arg, curr_min) || !ctx.avail_at(g0.prev_arg, prev_min) {
                    rs = re;
                    continue;
                }
                if !ctx.avail_at(g0.curr_arg, st_max) {
                    rs = re;
                    continue;
                }
                let w = width as i64;
                let entry_blk = func.layout.entry_block();
                let is_na_entry = |v: Value| -> bool {
                    na.contains(&v)
                        && matches!(
                            func.dfg.try_value_def(v),
                            Some(ValueDef::Param(b, _)) if Some(b) == entry_blk
                        )
                };
                // True if `t` is manifestly a non-pointer integer offset (either
                // a compile-time constant or an `h` param initialized to a
                // constant / stepped by constant `iadd`, or `imul(such_param, k)`).
                let is_int_iv = |v: Value| -> bool {
                    if iconst_val(func, v).is_some() {
                        return true;
                    }
                    let check_param = |p: Value| -> bool {
                        if !matches!(func.dfg.try_value_def(p), Some(ValueDef::Param(b, _)) if b == h)
                        {
                            return false;
                        }
                        let Some(pj) = params.iter().position(|&x| x == p) else {
                            return false;
                        };
                        let entry_const = lp.entries.iter().all(|&ei| {
                            edge_args(func, ei, h)
                                .and_then(|a| a.get(pj).copied())
                                .is_some_and(|ba| match ba {
                                    BlockArg::Value(ev) => iconst_val(func, ev).is_some(),
                                    _ => false,
                                })
                        });
                        if !entry_const {
                            return false;
                        }
                        let Some(BlockArg::Value(lv)) = bargs.get(pj).copied() else {
                            return false;
                        };
                        let lv = func.dfg.resolve_aliases(lv);
                        matches!(
                            func.dfg.try_value_def(lv).and_then(|d| d.inst()),
                            Some(li) if matches!(
                                func.dfg.insts[li],
                                InstructionData::Binary { opcode: Opcode::Iadd, args: [x, y] }
                                if (func.dfg.resolve_aliases(x) == p && iconst_val(func, y).is_some())
                                    || (func.dfg.resolve_aliases(y) == p && iconst_val(func, x).is_some())
                            )
                        )
                    };
                    if check_param(v) {
                        return true;
                    }
                    if let Some(li) = func.dfg.try_value_def(v).and_then(|d| d.inst())
                        && let InstructionData::Binary {
                            opcode: Opcode::Imul,
                            args: [x, y],
                        } = func.dfg.insts[li]
                    {
                        let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                        return (check_param(x) && iconst_val(func, y).is_some())
                            || (check_param(y) && iconst_val(func, x).is_some());
                    }
                    false
                };
                let na_entry_base = |l: &Lin| -> Option<Value> {
                    let mut base = None;
                    for &(ref b, c) in &l.0 {
                        if let LinBase::Val(v) = *b {
                            if is_na_entry(v) && c == 1 {
                                if base.is_some() {
                                    return None;
                                }
                                base = Some(v);
                            } else if is_int_iv(v) {
                                continue;
                            } else {
                                return None;
                            }
                        } else {
                            return None;
                        }
                    }
                    base
                };
                let mut paeth_disjoint =
                    |ctx: &mut Ctx, ia: Inst, la: &Lin, sa: i64, ib: Inst, lb: &Lin, sb: i64| -> bool {
                        if ctx.mem_disjoint(ia, la, sa, ib, lb, sb) {
                            return true;
                        }
                        // Two distinct `noalias` entry-block pointer parameters
                        // indexed by pure integer IV offsets cannot alias each
                        // other (even when `may_overlap` is conservative on
                        // distinct `Root::V`s).
                        if let (Some(va), Some(vb)) = (na_entry_base(la), na_entry_base(lb))
                            && va != vb
                        {
                            return true;
                        }
                        false
                    };
                // Check non-member writers between `min(curr_min, prev_min)` and `st_max`.
                let mut ok = true;
                for pp in curr_min.min(prev_min)..=st_max {
                    let wi = insts[pp];
                    if !writer(func, wi) || member_stores.contains(&wi) {
                        continue;
                    }
                    let Some((wl, wsz, true)) = ctx.inst_lin(wi) else {
                        ok = false;
                        break;
                    };
                    if pp >= curr_min
                        && !paeth_disjoint(&mut ctx, wi, &wl, wsz, g0.curr_ld, &g0.curr_lin, w)
                    {
                        ok = false;
                        break;
                    }
                    if pp >= prev_min
                        && pp <= g.iter().map(|&i| pos_at(&pos, cands[i].prev_ld)).max().unwrap()
                        && !paeth_disjoint(&mut ctx, wi, &wl, wsz, g0.prev_ld, &g0.prev_lin, w)
                    {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    rs = re;
                    continue;
                }
                // Determine whether `b_vec` can be reused directly for `c_next_vec`.
                let mut reuse_prev = true;
                for &idx in g {
                    if let Some((l2, _, _, _)) = cands[idx].prev_ld2 {
                        let p2 = pos_at(&pos, l2);
                        for pp in prev_min..=p2 {
                            let wi = insts[pp];
                            if !writer(func, wi) {
                                continue;
                            }
                            let Some((wl, wsz, true)) = ctx.inst_lin(wi) else {
                                reuse_prev = false;
                                break;
                            };
                            if !paeth_disjoint(&mut ctx, wi, &wl, wsz, g0.prev_ld, &g0.prev_lin, w) {
                                reuse_prev = false;
                                break;
                            }
                        }
                    }
                }
                if !reuse_prev {
                    // Reload `prev` safely after the stores; verify lane 0 reload
                    // address dominates and no non-member writer sits inside the reload span.
                    let (p2_min, p2_max) = g
                        .iter()
                        .filter_map(|&i| cands[i].prev_ld2.map(|x| pos_at(&pos, x.0)))
                        .fold((usize::MAX, 0usize), |(mn, mx), p| (mn.min(p), mx.max(p)));
                    let Some((_, a2_0, o2_0, _)) = cands[g[0]].prev_ld2 else {
                        rs = re;
                        continue;
                    };
                    if i32::try_from(o2_0).is_err() || !ctx.avail_at(a2_0, p2_max) {
                        rs = re;
                        continue;
                    }
                    let mut reload_ok = true;
                    for pp in p2_min..=p2_max {
                        let wi = insts[pp];
                        if !writer(func, wi) {
                            continue;
                        }
                        let Some((wl, wsz, true)) = ctx.inst_lin(wi) else {
                            reload_ok = false;
                            break;
                        };
                        if !ctx.mem_disjoint(wi, &wl, wsz, g0.prev_ld, &g0.prev_lin, w) {
                            reload_ok = false;
                            break;
                        }
                    }
                    if !reload_ok {
                        rs = re;
                        continue;
                    }
                }
                pick = Some((g.to_vec(), reuse_prev));
                break;
            }
            if pick.is_some() {
                break;
            }
        }
        let Some((g_idxs, reuse_prev)) = pick else {
            return false;
        };
        let mut chosen_lanes = Vec::with_capacity(g_idxs.len());
        let g_set: FxHashSet<usize> = g_idxs.into_iter().collect();
        // Preserve offset order (`g_idxs` order).
        let mut tmp: Vec<(usize, PaethLane)> = cands
            .into_iter()
            .enumerate()
            .filter(|(i, _)| g_set.contains(i))
            .collect();
        tmp.sort_by_key(|(_, l)| l.curr_lin.1);
        for (_, l) in tmp {
            chosen_lanes.push(l);
        }
        Some((chosen_lanes, reuse_prev))
    };

    let Some((lanes, reuse_prev)) = chosen else {
        return false;
    };
    let n = lanes.len();
    let vt = cranelift_codegen::ir::types::I16X8;

    // Emit constants in the preheader when there is a single entry edge so
    // `splat(0)` / `splat(3)` are hoisted out of the loop immediately.
    let (zero_v16, three_v16) = {
        let mut cur = if lp.entries.len() == 1 {
            FuncCursor::new(func).at_inst(lp.entries[0])
        } else {
            FuncCursor::new(func).at_top(h)
        };
        let z = cur.ins().iconst(cranelift_codegen::ir::types::I16, 0);
        let t = cur.ins().iconst(cranelift_codegen::ir::types::I16, 3);
        (cur.ins().splat(vt, z), cur.ins().splat(vt, t))
    };

    let a_pv = func.dfg.append_block_param(h, vt);
    let c_pv = func.dfg.append_block_param(h, vt);

    // Emit packed `curr` and `prev` loads at their lane-0 positions, then the
    // vector Paeth body + packed `store` right before the last scalar store.
    let l0 = &lanes[0];
    let curr_i8 = {
        let mut cur = FuncCursor::new(func).at_inst(l0.curr_ld);
        load_nbytes_i8x16(&mut cur, n, zero_v16, l0.curr_arg, l0.curr_imm as i32, l0.curr_flags)
    };
    let b_vec = {
        let mut cur = FuncCursor::new(func).at_inst(l0.prev_ld);
        if n == 8 {
            cur.ins().uload8x8(wide_flags(l0.prev_flags), l0.prev_arg, l0.prev_imm as i32)
        } else {
            let v8 = load_nbytes_i8x16(
                &mut cur,
                n,
                zero_v16,
                l0.prev_arg,
                l0.prev_imm as i32,
                l0.prev_flags,
            );
            cur.ins().uwiden_low(v8)
        }
    };
    let last_st = lanes
        .iter()
        .map(|l| l.st)
        .max_by(|a, b| func.layout.pp_cmp(*a, *b))
        .unwrap();
    let a_next_vec = {
        use cranelift_codegen::ir::condcodes::IntCC;
        let mut cur = FuncCursor::new(func).at_inst(last_st);
        let c3 = cur.ins().imul(c_pv, three_v16);
        let sum_ab = cur.ins().iadd(a_pv, b_vec);
        let p = cur.ins().isub(c3, sum_ab);
        let mn = cur.ins().smin(a_pv, b_vec);
        let mx = cur.ins().smax(a_pv, b_vec);
        // `sel1 = select(p >= mx, mn, c)` == `bitselect(mx > p, c, mn)`.
        let gt_mx_p = cur.ins().icmp(IntCC::SignedGreaterThan, mx, p);
        let sel1 = cur.ins().bitselect(gt_mx_p, c_pv, mn);
        // `sel2 = select(p <= mn, mx, sel1)` == `bitselect(p > mn, sel1, mx)`.
        let gt_p_mn = cur.ins().icmp(IntCC::SignedGreaterThan, p, mn);
        let sel2 = cur.ins().bitselect(gt_p_mn, sel1, mx);
        let pred_i8 = cur.ins().unarrow(sel2, sel2);
        let out_i8 = cur.ins().iadd(curr_i8, pred_i8);
        store_nbytes_i8x16(
            &mut cur,
            n,
            out_i8,
            l0.curr_arg,
            l0.curr_imm as i32,
            l0.curr_flags,
        );
        cur.ins().uwiden_low(out_i8)
    };
    let c_next_vec = if reuse_prev {
        b_vec
    } else {
        let (l2_0, a2_0, o2_0, fl2_0) = l0.prev_ld2.expect("reload required when !reuse_prev");
        let last_l2 = lanes
            .iter()
            .filter_map(|l| l.prev_ld2.map(|x| x.0))
            .max_by(|a, b| func.layout.pp_cmp(*a, *b))
            .unwrap_or(l2_0);
        let mut cur = FuncCursor::new(func).at_inst(last_l2);
        if n == 8 {
            cur.ins().uload8x8(wide_flags(fl2_0), a2_0, o2_0 as i32)
        } else {
            let v8 = load_nbytes_i8x16(&mut cur, n, zero_v16, a2_0, o2_0 as i32, fl2_0);
            cur.ins().uwiden_low(v8)
        }
    };

    // Helper to build the initial `i16x8` vector for an entry edge (padding
    // unused upper lanes with 0).
    let build_init = |func: &mut Function, ei: Inst, inits: &[Value]| -> Value {
        let mut c = FuncCursor::new(func).at_inst(ei);
        if inits.len() == 8 && inits.iter().all(|&v| v == inits[0]) {
            c.ins().splat(vt, inits[0])
        } else if inits.iter().all(|&v| const_int(c.func, v, 4).is_some()) {
            let mut bytes = [0u8; 16];
            for (k, &v) in inits.iter().enumerate() {
                let b = (const_int(c.func, v, 4).unwrap() as u16).to_le_bytes();
                bytes[2 * k..2 * k + 2].copy_from_slice(&b);
            }
            if bytes.iter().all(|&x| x == 0) {
                let z = c.ins().iconst(cranelift_codegen::ir::types::I16, 0);
                c.ins().splat(vt, z)
            } else {
                let ch = c
                    .func
                    .dfg
                    .constants
                    .insert(cranelift_codegen::ir::ConstantData::from(&bytes[..]));
                c.ins().vconst(vt, ch)
            }
        } else {
            let mut v = if inits.iter().all(|&x| x == inits[0]) {
                c.ins().splat(vt, inits[0])
            } else {
                let z = c.ins().iconst(cranelift_codegen::ir::types::I16, 0);
                let mut acc = c.ins().splat(vt, z);
                for (k, &x) in inits.iter().enumerate() {
                    acc = c.ins().insertlane(acc, x, k as u8);
                }
                acc
            };
            if inits.len() == 1 {
                v = c.ins().splat(vt, inits[0]);
            }
            v
        }
    };

    for &ei in &lp.entries {
        let Some(mut args) = edge_args(func, ei, h) else {
            continue;
        };
        let a_inits: Vec<Value> = lanes
            .iter()
            .map(|l| match args[l.a_j] {
                BlockArg::Value(v) => func.dfg.resolve_aliases(v),
                _ => unreachable!("paeth a_j entry arg"),
            })
            .collect();
        let c_inits: Vec<Value> = lanes
            .iter()
            .map(|l| match args[l.c_j] {
                BlockArg::Value(v) => func.dfg.resolve_aliases(v),
                _ => unreachable!("paeth c_j entry arg"),
            })
            .collect();
        let a_iv = build_init(func, ei, &a_inits);
        let c_iv = build_init(func, ei, &c_inits);
        args.push(BlockArg::Value(a_iv));
        args.push(BlockArg::Value(c_iv));
        set_edge_args(func, ei, h, args);
    }
    {
        let mut args = edge_args(func, lp.latch, h).unwrap();
        args.push(BlockArg::Value(a_next_vec));
        args.push(BlockArg::Value(c_next_vec));
        set_edge_args(func, lp.latch, h, args);
    }

    // Drop the scalar `a`, `c`, and optional `shadow` params from `h`.
    let mut drop: FxHashSet<usize> = FxHashSet::default();
    for l in &lanes {
        drop.insert(l.a_j);
        drop.insert(l.c_j);
        if let Some(sj) = l.shadow_j {
            drop.insert(sj);
        }
    }
    let old: Vec<Value> = func
        .dfg
        .detach_block_params(h)
        .as_slice(&func.dfg.value_lists)
        .to_vec();
    for (k, &v) in old.iter().enumerate() {
        if drop.contains(&k) {
            continue;
        }
        let vty = func.dfg.value_type(v);
        let nv = func.dfg.append_block_param(h, vty);
        func.dfg.change_to_alias(v, nv);
    }
    for &e in &lp.entries {
        let args: Vec<BlockArg> = edge_args(func, e, h)
            .unwrap()
            .into_iter()
            .enumerate()
            .filter(|(k, _)| !drop.contains(k))
            .map(|(_, a)| a)
            .collect();
        set_edge_args(func, e, h, args);
    }
    {
        let args: Vec<BlockArg> = edge_args(func, lp.latch, h)
            .unwrap()
            .into_iter()
            .enumerate()
            .filter(|(k, _)| !drop.contains(k))
            .map(|(_, a)| a)
            .collect();
        set_edge_args(func, lp.latch, h, args);
    }

    // Remove the scalar stores (dead ALU / loads are swept by
    // `remove_dead_insts` in `run_inner`).
    for l in &lanes {
        func.layout.remove_inst(l.st);
    }
    if pliron_cfg::env_is("PLIRON_XPACK_DEBUG", "1") {
        tracing::debug!(target: "pliron::slp", "slpacc_partial: {} paeth lanes at {}", n, h);
    }
    true
}
