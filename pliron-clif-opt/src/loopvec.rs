//! Elementwise loop vectorization on CLIF (a minimal LLVM loop-vectorizer):
//! `dst[i] = f(src[i], ..)` loops whose only side effects are contiguous
//! affine loads/stores of one element type become 128-bit vector loops with
//! the original loop kept as the scalar epilogue. Runtime checks (trip-count
//! order, bounds guards, range overlap) guard the fast path, as in loopidiom.
//!
//! The scalar loop is never removed: it runs the `iters % VF` tail. Insts the
//! vector loop doesn't replicate simply stay there, so the only body members
//! that can disqualify a loop are side-effecting ops (calls, traps, other
//! memory ops) and stored values that aren't lane-wise replicable.
//!
//! Integer reductions (`s += a[i]`, `s ^= ..`, `s = max(s, a[i])`) are
//! handled the same way: the accumulator becomes a lane-wise vector of
//! partial sums folded back to a scalar on loop exit. Only associative +
//! commutative ops qualify — float `fadd`/`fmul` reductions would reorder
//! rounding and are left scalar, as LLVM requires `reassoc` for them.
//!
//! `PLIRON_VEC=0` disables it; `PLIRON_VEC_DEBUG` logs conversions.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, ConstantData, Endianness, Function, Immediate, Inst, InstBuilder,
    InstructionData, MemFlagsData, Opcode, Type, Value, ValueDef, types,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::loadfwd::{self, Root};
use crate::loopidiom::{
    Count, Edge, Info, Ins, Param, Pred, body_deadend, count, deepest_first, def_block, edge_args,
    edge_dest, emit, gather, guard_dead, guard_pred, iconst, ins_eval, never_taken, outv,
    param_kinds, trips_idx, trips_ptr,
};
use crate::proots;

/// Loops analyzed per function (`PLIRON_LOOPVEC_LOOPS` — state-machine
/// fns like miniz's `decompress` have 40+; parents burn budget).
const MAX_LOOPS: usize = 16;
/// Conversions per function (`PLIRON_LOOPVEC_CONV`). image's
/// `cast_pixels_by_layout` has one loop per colour layout in each `match`
/// arm: the first four arms took the budget, the hot RGBA -> RGB copy
/// (`cast_pixels_from_subpixels`) stayed scalar.
const MAX_CONV: usize = 4;
/// Sanity bound on insts scanned per loop.
const MAX_OPS: usize = 64;
/// Largest byte stride a lane-gather stream may step — `movd`+`pinsrd`
/// lane inserts cost ~2 insts/lane regardless of distance, so the bound
/// is a page-locality sanity cap, not a codegen limit (matmul-256's
/// 1024-byte column stride is the motivating case).
const MAX_GATHER: i64 = 2048;

macro_rules! why {
    ($f:expr; $($t:tt)*) => {{
        pliron_cfg::remark!("loopvec", $f, "loop"; $($t)*);
        if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG) {
            if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::loopvec", "vec bail {}: {}", $f, format_args!($($t)*)) };
        }
        return None;
    }};
}

/// Vector lanes for a 128-bit stream of `t`.
fn vf_of(t: Type) -> Option<u32> {
    match t {
        types::I8 => Some(16),
        types::I16 => Some(8),
        types::I32 | types::F32 => Some(4),
        types::I64 | types::F64 => Some(2),
        _ => None,
    }
}

/// Opcodes replicated lane-wise into the vector loop. Scalar icmp/fcmp feed a
/// vector bitselect; shifts take a splatted amount. Integer div/rem have no
/// NEON lowering and `imul` isn't native on 64-bit lanes — those keep the
/// loop scalar.
fn vec_op_ok(op: Opcode, elem: Type) -> bool {
    use Opcode::*;
    match op {
        Iadd | Isub | Band | Bor | Bxor | Ineg | Bnot | Smin | Smax | Umin | Umax | Fadd | Fsub
        | Fmul | Fdiv | Fmin | Fmax | Fneg | Fabs | Sqrt | Fma | Select | Icmp | Fcmp => true,
        Imul => elem.bits() <= 32,
        // No backend lowers vector mulhi; emit_val expands it to
        // widen+imul+uzp2 (`smull`/`smull2`+`uzp2` on aarch64), which needs
        // a doubled product vector — i64 lanes are out.
        Smulhi | Umulhi => elem.bits() <= 32,
        Ishl | Ushr | Sshr => true,
        // `(b as i8).unsigned_abs()` (png's `sum_buffer`): NEON `abs`,
        // SSSE3 `pabsb`, wasm `i8x16.abs`.
        Iabs => elem.is_int() && iabs_on(),
        // aarch64 `frinta` (C `round`), `PLIRON_VEC_NARROWLD`: one vector op.
        A64Frinta => elem.is_float() && narrowld_on(),
        _ => false,
    }
}

/// `PLIRON_VEC_LAST`: header param `p` (index `j`) is a "last value": every
/// latch passes the same value `x`, defined by an instruction of the loop
/// body whose block dominates every latch (computed on every trip), and no
/// instruction of the loop reads `p`. Returns `x` and its definition.
fn last_value(func: &Function, dt: &DominatorTree, info: &Info, p: Value, j: usize) -> Option<(Value, Inst)> {
    let mut x = None;
    for &e in &info.latches {
        let a = *edge_args(func, e).get(j)?;
        if a == p || x.is_some_and(|y| y != a) {
            return None;
        }
        x = Some(a);
    }
    let x = x?;
    let ValueDef::Result(xi, _) = func.dfg.value_def(x) else { return None };
    let xb = func.layout.inst_block(xi)?;
    if !info.body.contains(&xb) || func.dfg.value_type(x) != func.dfg.value_type(p) {
        return None;
    }
    // Computed on every trip that reaches a latch: `x`'s block dominates
    // them (a path from the header to a latch around it, prefixed by the
    // loop's entry, would be a path from the function entry).
    for &e in &info.latches {
        if !dt.block_dominates(xb, func.layout.inst_block(e.inst)?) {
            return None;
        }
    }
    for &b in &info.body {
        for i in func.layout.block_insts(b) {
            if func.dfg.inst_args(i).iter().any(|&a| func.dfg.resolve_aliases(a) == p) {
                return None;
            }
            let n = func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .len();
            for slot in 0..n {
                let e = Edge { inst: i, slot };
                let to = edge_dest(func, e);
                // Only the latches pass `p`, back into its own slot.
                if edge_args(func, e).iter().enumerate().any(|(k, &a)| a == p && !(to == info.h && k == j)) {
                    return None;
                }
            }
        }
    }
    Some((x, xi))
}

/// A constant trip count; with `PLIRON_VEC_TRIPLIN=1` also a difference of
/// two offsets of one value (`chunks_exact(32)`'s `(p + 32) - p`).
/// `PLIRON_VEC_TRIPLIN_CFG=1` (opt-in): forward single-predecessor block
/// params when evaluating constant trip counts in `SHORTUNROLL`.
fn triplin_cfg_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_TRIPLIN_CFG", "1"));
    *ON
}

fn trip_eval(func: &Function, iters: &Ins) -> Option<i64> {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_TRIPLIN", "1"));
    if *ON {
        crate::loopidiom::ins_eval_lin(func, iters)
    } else {
        ins_eval(func, iters)
    }
}

/// `PLIRON_VEC_PHIROOT=1`: stream roots that are loop or join parameters are
/// followed to the object every incoming value is based on.
fn phiroot_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_PHIROOT", "1"));
    *ON
}

/// `PLIRON_VEC_LAST=1`: a header parameter that every latch sets to one
/// lane value and that nothing in the loop reads (the loop's last element,
/// read past the loop) is carried as the last lane of that value.
fn last_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_LAST", "1"));
    *ON
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Based {
    Obj(Root),
    /// A parameter on the walk's stack: agrees with whatever the others say.
    Cyc,
    Unknown,
}

/// The object `v` is based on: a `noalias` value or a stack slot, through
/// `iadd` (the one operand that is based on an object; an add of two based
/// values is unknown), `isub` of a non-pointer, and block parameters whose
/// every incoming value is based on the same object or carries the
/// parameter itself. `chunks_exact_mut(32)` keeps its chunk pointer in an
/// outer loop's parameter, `output + bpp` on entry and `p + 32` on the back
/// edge: the parameter is still `output`'s memory, and a `&mut [u8]`
/// parameter is `noalias`, so it is disjoint from `current`'s.
fn based_obj(
    func: &Function,
    facts: &proots::Facts,
    na: &FxHashSet<Value>,
    v: Value,
    stack: &mut Vec<Value>,
    budget: &mut u32,
) -> Based {
    if na.contains(&v) {
        return Based::Obj(Root::V(v));
    }
    let v = func.dfg.resolve_aliases(v);
    if na.contains(&v) {
        return Based::Obj(Root::V(v));
    }
    if *budget == 0 {
        return Based::Unknown;
    }
    *budget -= 1;
    match func.dfg.value_def(v) {
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::StackAddr { stack_slot, .. } => Based::Obj(Root::S(stack_slot)),
            InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                let a = based_obj(func, facts, na, args[0], stack, budget);
                let b = based_obj(func, facts, na, args[1], stack, budget);
                match (a, b) {
                    (Based::Obj(r), Based::Unknown) | (Based::Unknown, Based::Obj(r)) => Based::Obj(r),
                    (Based::Cyc, Based::Unknown) | (Based::Unknown, Based::Cyc) => Based::Cyc,
                    _ => Based::Unknown,
                }
            }
            InstructionData::Binary { opcode: Opcode::Isub, args } => {
                match based_obj(func, facts, na, args[1], stack, budget) {
                    Based::Unknown => based_obj(func, facts, na, args[0], stack, budget),
                    _ => Based::Unknown,
                }
            }
            _ => Based::Unknown,
        },
        ValueDef::Param(b, _) => {
            if Some(b) == func.layout.entry_block() || facts.blocked.contains(&v) {
                return Based::Unknown;
            }
            if stack.contains(&v) {
                return Based::Cyc;
            }
            let Some(ins) = facts.detail.get(&v) else { return Based::Unknown };
            stack.push(v);
            let mut out = Based::Cyc;
            for &(_, _, _, a) in ins {
                if func.dfg.resolve_aliases(a) == v {
                    continue;
                }
                match (based_obj(func, facts, na, a, stack, budget), out) {
                    (Based::Cyc, _) => {}
                    (Based::Obj(r), Based::Cyc) => out = Based::Obj(r),
                    (Based::Obj(r), Based::Obj(o)) if r == o => {}
                    _ => {
                        out = Based::Unknown;
                        break;
                    }
                }
            }
            stack.pop();
            out
        }
        _ => Based::Unknown,
    }
}

/// `PLIRON_VEC_NARROWLD=1`: a loop whose lane values share one width but
/// whose accesses differ (an extending `uload8.i32` next to a `store.f32`,
/// image's `u8 -> f32` channel expansion) vectorizes at that width: narrow
/// streams load `vf` elements into one register and widen, and the int/float
/// conversions between same-width lanes are lane ops.
pub(crate) fn narrowld_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_NARROWLD", "1"));
    *ON
}

/// `PLIRON_VEC_ILV=1`: strided streams of one stride whose fields sit side
/// by side (`rgb[0..3] = rgba[0..3]`, a pixel's channels) form an
/// interleave group: `S` contiguous vector loads deinterleaved by shuffles,
/// field vectors interleaved by shuffles into `S` contiguous stores (LLVM's
/// interleaved access groups, `ld3`/`st3` on aarch64).
pub(crate) fn ilv_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_ILV", "1"));
    *ON
}

/// Interleave group (`PLIRON_VEC_ILV`): streams `S` elements apart per
/// iteration whose addresses differ by whole elements, field `f` at
/// `f * eb` bytes past field 0's.
#[derive(Clone, Debug)]
struct IGroup {
    s: i64,
    /// `(stream, field)`; field 0 is always a member.
    fields: Vec<(usize, i64)>,
    /// Some member is stored (then every field `0..S` is a member).
    store: bool,
}

/// Same-width int/float conversions: lane ops of a mixed loop.
fn is_lane_cvt(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::FcvtFromUint | Opcode::FcvtFromSint | Opcode::FcvtToUintSat | Opcode::FcvtToSintSat
    )
}

/// `store (ireduce x)` in a mixed loop: the lanes are `x`'s, the access
/// narrower (image's `f32 -> u8` clamp: `ireduce.i8 (umin (umax ..))`).
/// Returns `x`.
fn narrow_store_src(func: &Function, v: Value) -> Option<Value> {
    let v = func.dfg.resolve_aliases(v);
    let d = func.dfg.value_def(v).inst()?;
    let InstructionData::Unary { opcode: Opcode::Ireduce, arg } = func.dfg.insts[d] else {
        return None;
    };
    let x = func.dfg.resolve_aliases(arg);
    let (xt, vt) = (func.dfg.value_type(x), func.dfg.value_type(v));
    (xt.is_int() && !xt.is_vector() && xt.bits() > vt.bits() && xt.bits() <= 64).then_some(x)
}

/// The low `eb` bytes of each of `v`'s first `vf` lanes, packed: one
/// shuffle, then the low `vf * eb` bytes as a scalar (or the vector when
/// that is all 16). Truncation, as `ireduce` lane by lane.
fn narrow_lanes(pos: &mut FuncCursor, v: Value, eb: i64, vf: i64) -> Value {
    let vt = pos.func.dfg.value_type(v);
    let lb = i64::from(vt.lane_bits() / 8);
    let le = MemFlagsData::new().with_endianness(Endianness::Little);
    let b8 = if vt == types::I8X16 { v } else { pos.ins().bitcast(types::I8X16, le, v) };
    let mut m = vec![0u8; 16];
    for k in 0..vf {
        for j in 0..eb {
            m[(k * eb + j) as usize] = (k * lb + j) as u8;
        }
    }
    let imm = pos.func.dfg.immediates.push(ConstantData::from(m.as_slice()));
    let sh = pos.ins().shuffle(b8, b8, imm);
    let bytes = vf * eb;
    if bytes == 16 {
        return sh;
    }
    let it = Type::int((bytes * 8) as u16).unwrap();
    let wt = it.by((16 / bytes) as u32).unwrap();
    let w = pos.ins().bitcast(wt, le, sh);
    pos.ins().extractlane(w, 0)
}

/// `PLIRON_VEC_IABS=1`: `iabs` is a lane op.
fn iabs_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_IABS", "1"));
    *ON
}

/// One affine memory stream: `addr = base + iv*rate` in iv units (`base`
/// contains `Val(iv)`), or the iv itself (`direct`, pointer-iv loops stepping
/// one element per iteration). `neg` marks a descending stream (`rate < 0`,
/// e.g. `src[n-1-i]`): the vector body loads the contiguous block whose
/// lanes run opposite to iteration order and reverses them.
struct Stream {
    base: Ins,
    /// Entry-side base value for alias-root analysis.
    root_val: Value,
    direct: bool,
    neg: bool,
    /// Elements advanced per scalar iteration. `1` (and `neg`'s -1 case)
    /// is a contiguous vector load; a `stride >= 2` gather emits per-lane
    /// scalar loads `stride*ebytes` apart joined by `insertlane` — LLVM's
    /// `movd`+`pinsrd` idiom for column/strided streams (matmul's `b[k][j]`).
    stride: i64,
    /// Access bytes per element. `elem`'s size, except for a narrow stream
    /// of a `PLIRON_VEC_NARROWLD` loop: an extending load (`uload8.i32`)
    /// whose lanes are widened to `elem` after a `vf * eb`-byte load.
    eb: i64,
    /// Sign-extending narrow load (`sload*`).
    sext: bool,
}

enum VPred {
    Cmp(IntCC, Ins, Ins),
    Aligned(Ins, i64),
    /// `[a, a+len)` and `[b, b+len)` don't overlap and neither wraps. The
    /// bools mark descending streams: their touched range ends at `a(iv0)`
    /// rather than starting there. The i64s carry each stream's element
    /// stride: a strided (lane-gather) stream's hull is `iters*stride` wide.
    /// (Byte stride per iteration: element stride times access bytes.)
    Pair(Ins, bool, i64, Ins, bool, i64),
}

/// One scalar reduction lifted to a vector accumulator: header param `idx`,
/// updated `acc = acc ⊕ delta` on the (single) latch.
struct Reduc {
    idx: usize,
    op: Opcode,
    delta: Value,
    /// Scalar accumulator type (equals `elem` unless `widen` is set).
    aty: Type,
    /// `Some(..)` when the delta widens element lanes to `aty` (u8→u64 sums
    /// etc.) — the vector body widens before accumulating.
    widen: Option<Widen>,
    /// `Some(..)` for `acc = select(c, acc ⊕ d, acc)`: the delta is masked
    /// lane-wise by `c` (inverted when `d` sat on the select's false arm).
    cond: Option<Cond>,
    /// The `acc = acc ⊕ delta` inst (bounds the load's legal uses).
    upd: Inst,
    /// Extra insts allowed to read `acc` (the min/max icmp, or the
    /// conditional update's `acc ⊕ d` plus any nested selects).
    aux: Vec<Inst>,
    /// Vector width in bits the accumulator lanes live at (set to the
    /// plan's final `vb` once wide-vector caps are decided).
    vb: u32,
    /// `op` can't reorder lanes (float `fadd`/`fmul`/`fma` — no `reassoc`):
    /// loads and the delta are still vectorized, but lanes fold into a
    /// scalar `acc` in iteration order via `extractlane`.
    ordered: bool,
    /// `Some(rhs)` for `PLIRON_LOOPVEC_FMA=1`: `acc = fma(delta, rhs, acc)`
    /// (exact ordered lane-wise `fma` reduction).
    fma_rhs: Option<Value>,
    /// `Some(k)` for `band(band(acc, k), d)` (`PLIRON_LOOPVEC_BAND1=1`): the
    /// constant mask commutes to the final scalar reduction fold.
    post_mask: Option<i64>,
    /// `PLIRON_VEC_LAST`: the parameter is the last iteration's `delta`
    /// (`ordered`; each vector group takes its last lane, `op` unused).
    last: bool,
    /// `PLIRON_VEC_BITPACK`: `acc |= (pred as aty) << shift` where `pred` is
    /// a lane bool and `shift` steps ±1 per iteration.
    bitpack: Option<BitPack>,
}

/// Bit-packing OR reduction: `acc |= (pred as aty) << shift`, with `shift`
/// stepping `dir` (+1 LSB-first or -1 MSB-first) per scalar iteration.
struct BitPack {
    /// True when `r.delta` is in `masks` (emits 0/-1 lanes directly); false
    /// when it is in `bools` (needs `band 1; ineg` normalization).
    is_mask: bool,
    /// +1 for ascending (`s0 + t`), -1 for descending (`s0 - t`).
    dir: i64,
    /// Shift amount at scalar iteration `t = 0`.
    shift0: Ins,
    /// True when `dir == 1` and `shift(t) == iv(t)` directly (can reuse `ivv`).
    is_iv: bool,
}

/// A conditional-update predicate, planned to evaluate per lane: `insts` are
/// the in-body insts of the mask/data tree to re-emit at element lanes.
/// The delta applies where every `cs` term holds (nested `select` levels
/// AND — `lo <= i && i <= hi` range checks).
struct Cond {
    cs: Vec<CondTerm>,
    insts: FxHashSet<Inst>,
}

/// One term of a `Cond`: the lane mask is `band`ed across terms.
struct CondTerm {
    c: Value,
    /// `c` sat on the select's false arm — `bnot` its lane value.
    invert: bool,
    /// `c` is a plain flag, not a mask — wrap its lane value in `icmp ne 0`.
    needs_ne: bool,
}

enum Widen {
    /// `delta = (x as acc_ty) & mask` — `delta` holds the extend's operand
    /// (or the extending-load result itself). When `mask` can be reproduced
    /// at element width (always for unsigned lanes; reproducible above-element
    /// bits for signed lanes), emission applies it to each element lane
    /// *before* the widening sum — bitwise-and does not distribute over the
    /// pairwise adds.
    Add { signed: bool, mask: Option<i64> },
    /// `delta = (a as acc_ty) * (b as acc_ty)` — a widening dot product,
    /// which aarch64 folds to `sdot`/`usdot` through the pairwise-add tree.
    /// `a`/`b` are the elem-typed lane values being extended.
    Mul {
        sa: bool,
        sb: bool,
        a: Value,
        b: Value,
        /// Products pass through a `2*w == 64` level: the last-level adds
        /// chain onto per-half accumulators (the `uaddw`/`saddw` fold).
        chain: bool,
    },
    /// `delta = (pred as acc_ty)` where `pred` is a lane bool (an icmp/fcmp
    /// mask, a 0/1 constant, or a bitwise/select tree over them — `bools`).
    /// The count is `sum(pred & 1)`: `band 1` normalizes 0/-1 mask lanes to
    /// 0/1 before the unsigned widening sum (`iter.filter(p).count()`).
    Cnt,
}

impl Reduc {
    /// Vector accumulator type: `vb` bits of `aty` lanes.
    fn vty(&self) -> Type {
        self.aty.by(self.vb / self.aty.bits()).unwrap()
    }
    /// Lanes in the accumulator vector.
    fn lanes(&self) -> i64 {
        (self.vb / self.aty.bits()) as i64
    }
    /// Vector accumulators per unroll group. Widening reductions whose
    /// last-level adds chain onto the accumulator split them across this
    /// many accs — each `uaddw`-style add gets its own register so the
    /// dependency chain stays depth-1 instead of serial per group.
    fn split(&self) -> usize {
        if self.ordered || self.bitpack.is_some() {
            return 1;
        }
        match &self.widen {
            Some(Widen::Add { .. }) | Some(Widen::Cnt) => 2,
            Some(Widen::Mul { chain: true, .. }) => 4,
            _ => 1,
        }
    }
}

/// A lane value affine in the counted iv, `coeff*iv + off` with
/// |coeff| = 1, carried through the vector loop as a `vt` parameter
/// instead of being recomputed per group.
struct IvAff {
    /// The scalar loop value the vector replaces (a `can_vec` member).
    res: Value,
    /// Lane slope sign: +1 for `iv + off` / `iv - off`, -1 for `off - iv`.
    coeff: i64,
    /// Loop-invariant offset expression (from `affine`).
    off: Ins,
}

/// First-order recurrence (`PLIRON_VEC_FOR=1`): a `Param::Other` header param
/// whose backedge value on every latch is the same pure lane-wise expression
/// `next` (no dependence on this or any other `Param::Other`). In vector form
/// a `vt` register carries the previous vector's lanes, and each group forms
/// `[prev[vf-1], next[0], ..., next[vf-2]]` via one 128-bit `shuffle`.
struct ForParam {
    idx: usize,
    param: Value,
    next: Value,
}

struct Plan {
    /// Vector groups per iteration: `UNROLL`, or 1 for the remainder loop
    /// `PLIRON_VEC_REM` builds in front of a converted loop's scalar tail.
    unroll: usize,
    entry: Edge,
    h: Block,
    body: FxHashSet<Block>,
    entry_args: Vec<Value>,
    /// Header param index of the counted iv.
    iv_idx: usize,
    /// Scalar accumulators vectorized lane-wise (empty for store loops).
    reducs: Vec<Reduc>,
    /// First-order recurrence header params (`PLIRON_VEC_FOR=1`).
    for_params: Vec<ForParam>,
    iv: Value,
    iv_ty: Type,
    iv0: Value,
    step: i64,
    /// Scalar iteration count expression (iv units of `step`, i.e. iters).
    iters: Ins,
    /// Do-while form: the body runs before the exit test, so the scalar
    /// epilogue must be entered only with ≥1 iteration left (`nm` is then
    /// rounded down from `iters-1`).
    post_tested: bool,
    preds: Vec<VPred>,
    kinds: Vec<Param>,
    /// Params lifted to `Step` by `upgrade_lagged`, with the value their
    /// latch feeds (`q(t+1) = bv(p(t))`). Their resume value is the
    /// deferred `bv(p(nm-1))`, not `entry + s*nm`.
    lagged: FxHashMap<usize, Value>,
    /// `proots` interior-param aliases — `bv` may route through params
    /// the coeff walk resolved via this map (populated iff `lagged` is).
    alias: VMap<Value>,
    elem: Type,
    vt: Type,
    vf: i64,
    /// Memory ops in layout order (per-stream program order matters).
    mems: Vec<(Inst, usize)>,
    loads: Vec<(Inst, usize)>,
    streams: Vec<Stream>,
    /// Scalar values replicable lane-wise (load results + pure op results).
    can_vec: FxHashSet<Value>,
    /// Values replicable to all-ones/all-zeros lane masks (icmp/fcmp, and
    /// bitwise ops and `mask_select`s over them).
    masks: FxHashSet<Value>,
    /// Lane bools: values whose vector form is ≡ the scalar form mod 2 —
    /// masks ({0,-1} lanes), {0,1} constants, and band/bor/bxor/select trees
    /// over them. Only counted (`band 1` then unsigned-widen), never read
    /// as data.
    bools: FxHashSet<Value>,
    /// Cond-tree insts a conditional reduction may vectorize past the
    /// `can_vec` gate (`emit_val` drops their widening casts).
    extra_vec: FxHashSet<Inst>,
    /// Lane-wise early-exit tests: `brif` on a body-local condition. The
    /// vector body checks `vany_true`/`vall_true` per group and on a hit
    /// resumes the scalar loop at the group's first lane — the scalar body
    /// then re-finds the exact lane and takes the real exit edge with its
    /// original args.
    early: Vec<(Value, bool)>,
    /// Shared lane-reversal immediate for descending streams (one pool
    /// entry, not one per emitted shuffle).
    rev_imm: Option<Immediate>,
    has_rev: bool,
    /// No memory streams: the iv itself is the lane stream. Each group's
    /// `vmap` seeds `iv` with `splat(base) + iota*step`.
    iv_stream: bool,
    /// Lane values `coeff*iv + off` (|coeff| = 1) carried as vector
    /// params on the vector header: initialized at `splat(coeff*iv0+off)
    /// ± iota`, stepped `coeff*UNROLL*vf*step` per outer iteration. One
    /// `iadd` per group replaces per-group splat+iota+op emission
    /// (`PLIRON_VECIV=0` disables).
    iv_affines: Vec<IvAff>,
    /// The counting exit's target when it takes no args: the epilogue can
    /// jump straight to it when the vector count consumed every iteration
    /// (`rem == 0`), letting a post-tested loop use the full `iters & -K`
    /// vector count instead of leaving a forced scalar group.
    exit_bare: Option<Block>,
    /// The counting exit edge (`PLIRON_VEC_XARGS`: split when it carries
    /// args, so `exit_bare` can take it).
    exit_edge: Edge,
    /// `PLIRON_VRANGE` — emit `band`ed range-check compare pairs as
    /// `~((x < lo) | (x > hi))` with the sign flips explicit.
    vrange: bool,
    /// `PLIRON_VEC_NARROWLD` loop: lane values share `elem`'s width but
    /// not its type (an `i32` load widened next to `f32` math).
    mixed: bool,
    /// `PLIRON_VEC_ILV` interleave groups, and each stream's
    /// `(group, field)`.
    igroups: Vec<IGroup>,
    ig_of: Vec<Option<(usize, i64)>>,
    /// The vector count leaves at least one iteration to the scalar loop:
    /// a load group without its last fields reads past the last
    /// iteration's accesses, up to the next iteration's first.
    keep_last: bool,
    /// Emission state: a load group's wide vectors per `(group, base,
    /// offset)`, and the source lanes of every vector built by shuffling
    /// loaded vectors (stores compose through them).
    icache: core::cell::RefCell<FxHashMap<(usize, Value, i64), Vec<Value>>>,
    lanemap: core::cell::RefCell<FxHashMap<Value, Vec<(Value, u8)>>>,
}

fn is_pure_const_def(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(di, _) = func.dfg.value_def(v) else {
        return false;
    };
    matches!(
        func.dfg.insts[di].opcode(),
        Opcode::Iconst | Opcode::F32const | Opcode::F64const
    )
}

fn bodyconst_on() -> bool {
    crate::env_is("PLIRON_LOOPVEC_BODYCONST", "1")
}

/// Re-emit a pure `Iconst`/`F32const`/`F64const` at `pos` so a cloned exit
/// block (`vx`) never references a constant sitting inside the scalar body.
fn remat_pure_const(pos: &mut FuncCursor, a: Value) -> Option<Value> {
    let r = pos.func.dfg.resolve_aliases(a);
    let ValueDef::Result(di, _) = pos.func.dfg.value_def(r) else {
        return None;
    };
    let ty = pos.func.dfg.value_type(r);
    match pos.func.dfg.insts[di] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(pos.ins().iconst(ty, imm.bits())),
        InstructionData::UnaryIeee32 {
            opcode: Opcode::F32const,
            imm,
        } => Some(pos.ins().f32const(imm)),
        InstructionData::UnaryIeee64 {
            opcode: Opcode::F64const,
            imm,
        } => Some(pos.ins().f64const(imm)),
        _ => None,
    }
}

/// `v` as `coeff*iv + off`, with `off` lifted to an `Ins` expr over values
/// visible outside the loop (pure in-body arithmetic is re-expressed, e.g.
/// `isub(bound-1, iv)` → coeff -1). `None` when `v` isn't affine in `iv` or
/// the invariant part isn't liftable.
fn affine(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    cnt: &Count,
    v: Value,
    depth: u8,
) -> Option<(i64, Ins)> {
    if depth > 8 {
        return None;
    }
    let iv = cnt.iv;
    let v = func.dfg.resolve_aliases(v);
    if v == iv {
        return Some((1, Ins::K(0)));
    }
    if let Some(k) = iconst(func, v) {
        return Some((0, Ins::K(k)));
    }
    if let Some(o) = outv(func, info, kinds, v) {
        return Some((0, Ins::Val(o)));
    }
    // Rematable const-like insts are invariant even when a def was sunk
    // into the loop body (splink/constdedup/egraph remat): `emit` clones
    // them at the insertion cursor, so `Ins::Val(v)` is still sound.
    if let ValueDef::Result(i, _) = func.dfg.value_def(v)
        && matches!(
            func.dfg.insts[i].opcode(),
            Opcode::F32const
                | Opcode::F64const
                | Opcode::Vconst
                | Opcode::SymbolValue
                | Opcode::FuncAddr
        )
    {
        return Some((0, Ins::Val(v)));
    }
    // So is a `stack_addr` sunk into the body (a stack buffer's base, as
    // `cast_pixels`' `[f32; 1024]`): `loopidiom::emit` clones it too.
    if narrowld_on()
        && let ValueDef::Result(i, _) = func.dfg.value_def(v)
        && func.dfg.insts[i].opcode() == Opcode::StackAddr
    {
        return Some((0, Ins::Val(v)));
    }
    // A `Step` param is affine in the iv: `p(t) = entry + s*t` with `t`
    // the iteration count, i.e. `p = entry + (s/step)*(iv - iv0)` — this
    // is the same shape `stream_base`'s direct param check produces.
    if let ValueDef::Param(b, j) = func.dfg.value_def(v)
        && b == info.h
        && let Param::Step(s) = kinds[j]
        && s % cnt.step == 0
    {
        let rate = s / cnt.step;
        return Some((
            rate,
            Ins::Sub(
                Box::new(Ins::Val(info.entry_args[j])),
                Box::new(Ins::Mul(
                    Box::new(Ins::K(rate)),
                    Box::new(Ins::Val(cnt.iv0)),
                )),
            ),
        ));
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    if !func
        .layout
        .inst_block(i)
        .is_some_and(|b| info.body.contains(&b))
    {
        return None;
    }
    let d = depth + 1;
    let (ca, cb, mk) = match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            let (ca, oa) = affine(func, info, kinds, cnt, a, d)?;
            let (cb, ob) = affine(func, info, kinds, cnt, b, d)?;
            (ca, cb, Ins::Add(Box::new(oa), Box::new(ob)))
        }
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [a, b],
        } => {
            let (ca, oa) = affine(func, info, kinds, cnt, a, d)?;
            let (cb, ob) = affine(func, info, kinds, cnt, b, d)?;
            (ca, cb.wrapping_neg(), Ins::Sub(Box::new(oa), Box::new(ob)))
        }
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args: [a, b],
        } => {
            let (ca, oa) = affine(func, info, kinds, cnt, a, d)?;
            let (cb, ob) = affine(func, info, kinds, cnt, b, d)?;
            if ca != 0 && cb != 0 {
                return None;
            }
            if ca == 0 && cb == 0 {
                (0, 0, Ins::Mul(Box::new(oa), Box::new(ob)))
            } else if ca != 0 {
                let m = ins_k(&ob)?;
                (
                    ca.wrapping_mul(m),
                    0,
                    Ins::Mul(Box::new(oa), Box::new(Ins::K(m))),
                )
            } else {
                let m = ins_k(&oa)?;
                (
                    0,
                    cb.wrapping_mul(m),
                    Ins::Mul(Box::new(ob), Box::new(Ins::K(m))),
                )
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } => {
            let (ca, oa) = affine(func, info, kinds, cnt, a, d)?;
            let s = iconst(func, b)?;
            if !(0..64).contains(&s) {
                return None;
            }
            let m = 1i64 << s;
            (
                ca.wrapping_mul(m),
                0,
                Ins::Mul(Box::new(oa), Box::new(Ins::K(m))),
            )
        }
        InstructionData::Unary {
            opcode: Opcode::Ineg,
            arg,
        } => {
            let (ca, oa) = affine(func, info, kinds, cnt, arg, d)?;
            (
                0,
                ca.wrapping_neg(),
                Ins::Sub(Box::new(Ins::K(0)), Box::new(oa)),
            )
        }
        // Pointer-width extension of an index expr: read at target width.
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => return affine(func, info, kinds, cnt, arg, d),
        _ => return None,
    };
    Some((ca.wrapping_add(cb), mk))
}

/// `e` evaluates to a literal constant.
fn ins_k(e: &Ins) -> Option<i64> {
    match e {
        Ins::K(k) => Some(*k),
        _ => None,
    }
}

/// Leftmost non-iv leaf of `e` — the stream's base value for alias analysis.
fn root_leaf(e: &Ins, iv: Value) -> Option<Value> {
    match e {
        Ins::Val(v) if *v != iv => Some(*v),
        Ins::Add(a, b)
        | Ins::Sub(a, b)
        | Ins::SatSub(a, b)
        | Ins::Mul(a, b)
        | Ins::And(a, b)
        | Ins::Div(a, b) => root_leaf(a, iv).or_else(|| root_leaf(b, iv)),
        _ => None,
    }
}

/// `addr` as `root + c` through constant `iadd`s.
fn split_const(func: &Function, addr: Value) -> (Value, i64) {
    let mut v = func.dfg.resolve_aliases(addr);
    let mut c = 0i64;
    for _ in 0..4 {
        let ValueDef::Result(i, _) = func.dfg.value_def(v) else { break };
        let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[i] else { break };
        let (a, b) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        if let Some(k) = iconst(func, b) {
            c = c.wrapping_add(k);
            v = a;
        } else if let Some(k) = iconst(func, a) {
            c = c.wrapping_add(k);
            v = b;
        } else {
            break;
        }
    }
    (v, c)
}

/// `PLIRON_VEC_ILV`: the interleave groups of a loop's strided streams,
/// each stream's `(group, field)`, and whether the vector count must leave
/// the last iteration to the scalar loop. A strided stream outside a group
/// keeps the lane gather when that applies (a load of 4+ byte elements),
/// else the loop is refused.
#[allow(clippy::type_complexity)]
fn interleave_groups(
    func: &Function,
    streams: &[Stream],
    saddr: &[Value],
    loads: &[(Inst, usize)],
    stores: &[(Inst, usize)],
    mems: &[(Inst, usize)],
    ebytes: i64,
) -> Result<(Vec<IGroup>, Vec<Option<(usize, i64)>>, bool), &'static str> {
    let mut ig_of: Vec<Option<(usize, i64)>> = vec![None; streams.len()];
    let mut groups: Vec<IGroup> = Vec::new();
    let mut keep_last = false;
    // (root, stride) -> members (stream, byte offset)
    let mut by: Vec<((Value, i64), Vec<(usize, i64)>)> = Vec::new();
    for (j, st) in streams.iter().enumerate() {
        if st.stride <= 1 {
            continue;
        }
        if st.neg || st.eb != ebytes {
            return Err("descending or narrow strided stream");
        }
        let (r, c) = split_const(func, saddr[j]);
        match by.iter_mut().find(|(k, _)| *k == (r, st.stride)) {
            Some((_, m)) => m.push((j, c)),
            None => by.push(((r, st.stride), vec![(j, c)])),
        }
    }
    let stored: FxHashSet<usize> = stores.iter().map(|&(_, j)| j).collect();
    let loaded: FxHashSet<usize> = loads.iter().map(|&(_, j)| j).collect();
    for ((_, sx), mut m) in by {
        m.sort_by_key(|&(_, c)| c);
        let c0 = m[0].1;
        let is_store = m.iter().any(|(j, _)| stored.contains(j));
        let ok = (2..=4).contains(&sx)
            && m.iter().all(|&(_, c)| (c - c0) % ebytes == 0 && (c - c0) / ebytes < sx)
            && m.windows(2).all(|w| w[0].1 != w[1].1);
        if !ok {
            // A lone strided load the lane gather takes.
            if !is_store && m.len() == 1 && ebytes >= 4 {
                continue;
            }
            return Err("fields do not fit one stride");
        }
        let fields: Vec<(usize, i64)> = m.iter().map(|&(j, c)| (j, (c - c0) / ebytes)).collect();
        if is_store {
            // Every field written (a gap would clobber it with junk), and
            // nothing read back after a store: the group stores at its last
            // member's place.
            if fields.len() as i64 != sx || !fields.iter().all(|(j, _)| stored.contains(j)) {
                return Err("store group with a gap");
            }
            if fields.iter().any(|(j, _)| loaded.contains(j)) {
                return Err("store group read in place");
            }
        } else if fields.last().unwrap().1 < sx - 1 {
            keep_last = true;
        }
        let gi = groups.len();
        for &(j, f) in &fields {
            ig_of[j] = Some((gi, f));
        }
        groups.push(IGroup { s: sx, fields, store: is_store });
    }
    // A store group stores at its last member's place; the loads it then
    // passes are of other streams, which loopvec proves disjoint (in-place
    // groups are refused above).
    let _ = mems;
    Ok((groups, ig_of, keep_last))
}

/// `addr` as a stream: (base expr mentioning `Val(cnt.iv)`, entry-side root
/// value, direct-iv flag, descending flag, element stride). `None` if not
/// affine at a multiple of `ebytes`/iter. A stride ≥ 2 stream is only
/// formed when `gather` is set (loads — a strided store would need
/// scatter) and `MAX_GATHER` bounds the per-vector span.
fn stream_base(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    cnt: &Count,
    addr: Value,
    ebytes: i64,
    gather: bool,
) -> Option<(Ins, Value, bool, bool, i64)> {
    let a = func.dfg.resolve_aliases(addr);
    if a == cnt.iv {
        return (cnt.step == ebytes).then_some((Ins::Val(cnt.iv), cnt.iv0, true, false, 1));
    }
    let params = func.dfg.block_params(info.h).to_vec();
    for (j, &p) in params.iter().enumerate() {
        if a == p {
            // A pointer param stepping s bytes/iter: contiguous iff s == e,
            // and `entry + s*iters = C + (s/step)*iv` needs step | s.
            let Param::Step(s) = kinds[j] else {
                return None;
            };
            let mut stride = 1;
            if s != ebytes && s != -ebytes {
                if !(gather && s > ebytes && s % ebytes == 0 && s <= MAX_GATHER) {
                    return None;
                }
                stride = s / ebytes;
            }
            if s % cnt.step != 0 {
                return None;
            }
            let rate = s / cnt.step;
            let neg = rate < 0;
            let c = Ins::Sub(
                Box::new(Ins::Val(info.entry_args[j])),
                Box::new(Ins::Mul(
                    Box::new(Ins::K(rate)),
                    Box::new(Ins::Val(cnt.iv0)),
                )),
            );
            let expr = Ins::Add(
                Box::new(c),
                Box::new(Ins::Mul(Box::new(Ins::K(rate)), Box::new(Ins::Val(cnt.iv)))),
            );
            return Some((expr, info.entry_args[j], false, neg, stride));
        }
    }
    let (k, off) = affine(func, info, kinds, cnt, a, 0)?;
    let mut stride = 1;
    if k * cnt.step != ebytes && k * cnt.step != -ebytes {
        // Strided-gather stream: `k*step` bytes/iter, a whole-element
        // multiple ≥ 2 of the access width (columns, every-nth walks).
        if !(gather
            && k * cnt.step > ebytes
            && (k * cnt.step) % ebytes == 0
            && k * cnt.step <= MAX_GATHER)
        {
            return None;
        }
        stride = k * cnt.step / ebytes;
    }
    let neg = k * cnt.step < 0;
    let expr = Ins::Add(
        Box::new(off.clone()),
        Box::new(Ins::Mul(Box::new(Ins::Val(cnt.iv)), Box::new(Ins::K(k)))),
    );
    Some((
        expr,
        root_leaf(&off, cnt.iv).unwrap_or(cnt.iv0),
        false,
        neg,
        stride,
    ))
}

/// `v` as `Σ coeff·param + const`: add `mul`·(param coeffs of `v`) into
/// `out`; invariant terms (constants, out-of-loop values, `Inv` params)
/// contribute nothing and always succeed. `None` when `v` reads a value
/// that isn't affine over the loop's params (a load, `Other` param,
/// interior-block param, non-affine op, …).
fn param_coeffs(
    func: &Function,
    ps: &VMap<Value>,
    info: &Info,
    kinds: &[Param],
    v: Value,
    mul: i64,
    out: &mut FxHashMap<usize, i64>,
    depth: u8,
) -> Option<()> {
    if depth > 8 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    // Rematable const-like insts are loop-invariant even when a def was
    // sunk into the body (splink/constdedup): they carry no param
    // coefficient. rustc's zip headers recompute `sym + iv*K` with the
    // symbol rematerialized inside the loop — without this the lagged
    // param feeding it back never upgrades.
    if is_const(func, v) {
        return Some(());
    }
    match func.dfg.value_def(v) {
        ValueDef::Param(b, j) if b == info.h => match kinds[j] {
            Param::Step(_) => {
                *out.entry(j).or_insert(0) += mul;
                Some(())
            }
            Param::Inv => Some(()),
            Param::Other => None,
        },
        // Params of other blocks: invariant when defined outside the loop,
        // non-affine when carried inside it — except a param every in-edge
        // feeds the same value (`proots::alias`), which is just that value.
        ValueDef::Param(b, _) if !info.body.contains(&b) => Some(()),
        ValueDef::Param(..) => param_coeffs(
            func,
            ps,
            info,
            kinds,
            ps.get(&v).copied()?,
            mul,
            out,
            depth + 1,
        ),
        ValueDef::Result(i, _)
            if func
                .layout
                .inst_block(i)
                .is_some_and(|b| info.body.contains(&b)) =>
        {
            let d = depth + 1;
            match func.dfg.insts[i] {
                InstructionData::Binary {
                    opcode,
                    args: [a, b],
                } => match opcode {
                    Opcode::Iadd => {
                        param_coeffs(func, ps, info, kinds, a, mul, out, d)?;
                        param_coeffs(func, ps, info, kinds, b, mul, out, d)
                    }
                    Opcode::Isub => {
                        param_coeffs(func, ps, info, kinds, a, mul, out, d)?;
                        // Modular like the `imul` arm: `-i64::MIN` (fuzz seed
                        // 4895) wraps to itself, as the CLIF value does.
                        param_coeffs(func, ps, info, kinds, b, mul.wrapping_neg(), out, d)
                    }
                    Opcode::Imul => {
                        if let Some(k) = iconst(func, b) {
                            param_coeffs(func, ps, info, kinds, a, mul.wrapping_mul(k), out, d)
                        } else if let Some(k) = iconst(func, a) {
                            param_coeffs(func, ps, info, kinds, b, mul.wrapping_mul(k), out, d)
                        } else {
                            None
                        }
                    }
                    Opcode::Ishl => {
                        let k = iconst(func, b)?;
                        if !(0..32).contains(&k) {
                            return None;
                        }
                        param_coeffs(func, ps, info, kinds, a, mul.wrapping_shl(k as u32), out, d)
                    }
                    _ => None,
                },
                InstructionData::Unary { opcode, arg } => match opcode {
                    Opcode::Ineg => param_coeffs(func, ps, info, kinds, arg, -mul, out, d),
                    Opcode::Uextend | Opcode::Sextend => {
                        param_coeffs(func, ps, info, kinds, arg, mul, out, d)
                    }
                    _ => None,
                },
                _ => None,
            }
        }
        _ => Some(()),
    }
}

/// A `Param::Other` whose latches all pass back the same affine function of
/// `Step` params is itself a `Step` param one iteration deferred:
/// `q(t+1) = C + Σ aᵢ·pᵢ(t)` gives `q(t+1) - q(t) = Σ aᵢ·sᵢ` — rustc's
/// bounds-check index and next-iteration pointer precomputation arrive in
/// this form (`prev ← cur`, `q ← f(p)` computed a step early, matmul's
/// k-loop). Upgrade the kind so the loop reads as linear; the feed `bv`
/// is recorded in `lagged` so the epilogue can emit the true deferred
/// value `bv(p(nm-1))` rather than `entry + s*nm` — the two only agree
/// when `entry` is itself the recurrence's value (`f(entry) - s`), which
/// rustc's dead zip-header fields don't guarantee.
fn upgrade_lagged(
    func: &Function,
    ps: &VMap<Value>,
    info: &Info,
    kinds: &mut Vec<Param>,
    lagged: &mut FxHashMap<usize, Value>,
) {
    for _ in 0..kinds.len() {
        let mut changed = false;
        for j in 0..kinds.len() {
            if !matches!(kinds[j], Param::Other) {
                continue;
            }
            // All latches must pass back the same value.
            let mut it = info.latches.iter().map(|&e| {
                func.dfg
                    .resolve_aliases(*edge_args(func, e).get(j).unwrap_or(&Value::from_u32(0)))
            });
            let Some(bv) = it.next() else { continue };
            if !it.all(|v| v == bv) {
                continue;
            }
            let mut cs: FxHashMap<usize, i64> = FxHashMap::default();
            if param_coeffs(func, ps, info, kinds, bv, 1, &mut cs, 0).is_none() || cs.is_empty() {
                continue;
            }
            // A feed over an already-lifted param would need that param's
            // deferred value a step deeper — leave it `Other` instead.
            if cs.keys().any(|i| lagged.contains_key(i)) {
                continue;
            }
            let step: i64 = cs
                .iter()
                .map(|(&i, &c)| {
                    c.wrapping_mul(match kinds[i] {
                        Param::Step(s) => s,
                        _ => unreachable!(),
                    })
                })
                .sum();
            if step == 0 {
                continue;
            }
            kinds[j] = Param::Step(step);
            lagged.insert(j, bv);
            changed = true;
        }
        if !changed {
            break;
        }
    }
}

/// Acc-resolution context for one `Param::Other` header param `p`: the
/// accumulator may reach a use or a latch through interior block params
/// (`if c { acc += d }` keeps its merge phi inside the loop; iterator
/// chains forward `acc` through forwarder-block params). `like` is the
/// `proots` fixpoint of interior params provably carrying `p` on every
/// reachable in-edge, and `pass` collects edge terminators that deliver
/// an acc value, so both sets can answer the "is `acc` read here" checks.
struct AccCx<'f> {
    func: &'f Function,
    facts: &'f proots::Facts,
    info: &'f Info,
    p: Value,
    like: FxHashSet<Value>,
    blocked: FxHashSet<Value>,
    pass: FxHashSet<Inst>,
    seen: FxHashSet<Value>,
}

impl<'f> AccCx<'f> {
    fn new(func: &'f Function, facts: &'f proots::Facts, info: &'f Info, p: Value) -> Self {
        let interior = info
            .body
            .iter()
            .filter(|&&b| b != info.h)
            .flat_map(|&b| func.dfg.block_params(b).iter().copied());
        AccCx {
            func,
            facts,
            info,
            p,
            like: proots::like_map(facts, interior, p),
            blocked: facts.blocked.iter().copied().collect(),
            pass: FxHashSet::default(),
            seen: FxHashSet::default(),
        }
    }

    /// `v` always carries the acc: `p` itself, or an interior param in
    /// the fixpoint `like` set. Also walks `v`'s interior-param edge
    /// graph so `pass` sees the same terminators the old recursive
    /// descent visited (a superset is fine — `pass` only excuses
    /// branch-arg reads; the receiving param's own uses are checked
    /// separately).
    fn is_acc(&mut self, v: Value) -> bool {
        let v = self.func.dfg.resolve_aliases(v);
        self.collect_pass(v);
        v == self.p || self.like.contains(&v)
    }

    /// Record the edge terminators feeding every interior param
    /// reachable from `v` through `facts`' edge graph, memoized by
    /// `seen`. Params with an opaque in-edge arg (`blocked`) are not
    /// descended, matching the old `in_args` bail.
    fn collect_pass(&mut self, v: Value) {
        let ValueDef::Param(b, _) = self.func.dfg.value_def(v) else {
            return;
        };
        if b == self.info.h
            || !self.info.body.contains(&b)
            || self.blocked.contains(&v)
            || !self.seen.insert(v)
        {
            return;
        }
        let args = self.facts.detail.get(&v).cloned().unwrap_or_default();
        for (i, .., a) in args {
            self.pass.insert(i);
            self.collect_pass(a);
        }
    }

    /// Decompose the value fed to `p` on one latch into leaf arms: `p`
    /// itself (a pass leaf) or the result of an update inst, reached
    /// through interior phis that merge pass/update paths. Each leaf
    /// records the edge delivering it — (terminator, slot, source) — for
    /// the gating-brif mask analysis. Values that are neither `p` nor
    /// interior params arrive as opaque leaves; the caller classifies
    /// them (`ValueDef::Result` → update inst, else bail).
    fn acc_leaves(
        &mut self,
        v: Value,
        e: (Inst, usize, Block),
        depth: u8,
        out: &mut Vec<(Value, (Inst, usize, Block))>,
    ) {
        let v = self.func.dfg.resolve_aliases(v);
        if v == self.p || self.like.contains(&v) {
            out.push((self.p, e));
            return;
        }
        if depth > 8 {
            out.push((v, e));
            return;
        }
        let ValueDef::Param(b, _) = self.func.dfg.value_def(v) else {
            out.push((v, e));
            return;
        };
        if b == self.info.h || !self.info.body.contains(&b) || self.blocked.contains(&v) {
            out.push((v, e));
            return;
        }
        let args = self.facts.detail.get(&v).cloned().unwrap_or_default();
        if args.is_empty() {
            out.push((v, e));
            return;
        }
        for (inst, slot, src, a) in args {
            self.pass.insert(inst);
            self.acc_leaves(a, (inst, slot, src), depth + 1, out);
        }
    }
}

/// `e` is an early-exit test usable lane-wise: a `brif` on a body-local
/// scalar condition (icmp/fcmp replicability is checked against `masks`
/// once the body scan finishes). Returns (cond value, exits-when-true).
fn early_cond(func: &Function, info: &Info, e: Edge) -> Option<(Value, bool)> {
    let InstructionData::Brif { arg, .. } = func.dfg.insts[e.inst] else {
        return None;
    };
    let c = func.dfg.resolve_aliases(arg);
    if !def_block(func, c).is_some_and(|b| info.body.contains(&b)) {
        return None;
    }
    Some((c, e.slot == 0))
}

/// Can `v` be splat-emitted at `elem` lanes? `emit_val` adjusts int
/// scalars to lane width (reduce/extend — sound for mask operands and
/// trunc-commuting ops), but nothing crosses the int/float divide:
/// an `i64` scalar in an `f64` loop would emit `icmp.f64x2` — or, for
/// data operands, silently truncate the value.
fn splat_lane_ok(func: &Function, v: Value, elem: Type) -> bool {
    let t = func.dfg.value_type(v);
    t == elem || (t.is_int() && elem.is_int())
}

/// `v` is a splattable loop-invariant operand: defined outside the loop, an
/// `Inv` param (its entry value), or a constant.
fn is_splat(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    cache: &mut FxHashMap<Value, bool>,
    v: Value,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if let Some(&r) = cache.get(&v) {
        return r;
    }
    let r = outv(func, info, kinds, v).is_some() || is_const(func, v);
    cache.insert(v, r);
    r
}

/// `select(c, x, y)` is a lane mask: `c` is a mask and each arm is a mask or
/// the constant 0 or 1 (a scalar compare result is 0/1, its lane -1/0).
fn mask_select(func: &Function, masks: &FxHashSet<Value>, args: &[Value; 3]) -> bool {
    let is_mask = |a: Value| masks.contains(&func.dfg.resolve_aliases(a));
    is_mask(args[0])
        && args[1..]
            .iter()
            .all(|&a| is_mask(a) || matches!(iconst(func, a), Some(0 | 1)))
}

/// The mask `m` when `v` is `band(m, 1)` (a lane is nonzero exactly where
/// `m` is set, so an early-exit test can use `m` as is), else `v`.
fn mask_under_band1(func: &Function, masks: &FxHashSet<Value>, v: Value) -> Value {
    let v = func.dfg.resolve_aliases(v);
    if let Some(i) = func.dfg.value_def(v).inst()
        && let InstructionData::Binary { opcode: Opcode::Band, args } = func.dfg.insts[i]
    {
        let (a, b) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        if masks.contains(&a) && iconst(func, b) == Some(1) {
            return a;
        }
        if masks.contains(&b) && iconst(func, a) == Some(1) {
            return b;
        }
    }
    v
}

/// `v` is a `bor` tree over `icmp eq x, k` leaves all on the same operand
/// with ≥4 distinct constants inside a 64-bit window — the shape
/// `bittab::flat` folds into a single masked `ushr`/`band` test (~2 insts
/// per byte in the scalar loop). Vectorizing such a scan only adds the
/// aligned-window preamble and a fatter per-chunk test: with a ~free scalar
/// predicate the early-exit resume machinery rarely pays for itself.
fn eqchain_testable(func: &Function, v: Value) -> bool {
    fn k_of(func: &Function, v: Value) -> Option<i64> {
        let di = func.dfg.resolved_value_def(v).inst()?;
        if let InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } = func.dfg.insts[di]
        {
            Some(imm.bits())
        } else {
            None
        }
    }
    let mut x = None;
    let mut ks: Vec<u64> = Vec::new();
    let mut stack = vec![func.dfg.resolve_aliases(v)];
    while let Some(v) = stack.pop() {
        let Some(di) = func.dfg.value_def(v).inst() else {
            return false;
        };
        match func.dfg.insts[di] {
            InstructionData::Binary {
                opcode: Opcode::Bor,
                args,
            } => {
                stack.push(func.dfg.resolve_aliases(args[0]));
                stack.push(func.dfg.resolve_aliases(args[1]));
            }
            InstructionData::IntCompare {
                cond: IntCC::Equal,
                args,
                ..
            } => {
                let (a, c) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                );
                let (xv, k) = match (k_of(func, a), k_of(func, c)) {
                    (None, Some(k)) => (a, k),
                    (Some(k), None) => (c, k),
                    _ => return false,
                };
                let bits = func.dfg.value_type(xv).bits();
                if bits > 64 {
                    return false;
                }
                let kv = if bits == 64 {
                    k as u64
                } else {
                    (k as u64) & ((1u64 << bits) - 1)
                };
                if kv >= 64 {
                    return false;
                }
                match x {
                    None => x = Some(xv),
                    Some(e) if e == xv => {}
                    _ => return false,
                }
                ks.push(kv);
            }
            _ => return false,
        }
    }
    if ks.len() < 4 {
        return false;
    }
    ks.sort_unstable();
    ks.dedup();
    ks.len() >= 4 && ks.last().unwrap() - ks.first().unwrap() < 64
}

fn is_const(func: &Function, v: Value) -> bool {
    match func.dfg.resolved_value_def(v) {
        ValueDef::Result(i, _) => matches!(
            func.dfg.insts[i].opcode(),
            // These may be defined in-body (splink sinks consts into use
            // blocks); every consumer remats them at its cursor.
            Opcode::Iconst
                | Opcode::F32const
                | Opcode::F64const
                | Opcode::Vconst
                | Opcode::SymbolValue
                | Opcode::FuncAddr
        ),
        _ => false,
    }
}

/// Decompose the inst feeding a latch-carried acc arg into
/// `(op, delta, aux, conds)`:
/// - `acc ⊕ d` for a whitelisted associative binary (or `fadd`/`fmul`),
///   unconditional (`conds` empty);
/// - `select(icmp acc cc d, ...)` — the ifconv-flattened min/max, whose
///   compare joins `aux` (insts allowed to read `acc`);
/// - `select(c, acc ⊕ d, acc)` — a conditional update, masked lane-wise.
///   The update arm may itself be a conditional select of the same acc:
///   `select(c1, select(c2, acc+d, acc), acc)` counts only lanes passing
///   BOTH tests (the `lo <= i && i <= hi` range-check `ifconv` produces
///   from `RangeInclusive::contains`), so `conds` accumulates one
///   `(cond, invert)` term per level, ANDed.
///
/// `acc` operands resolve through `cx`: an update inst may read an
/// interior param that provably forwards `p`.
fn upd_decomp(
    cx: &mut AccCx,
    i: Inst,
    depth: usize,
) -> Option<(Opcode, Value, Vec<Inst>, Vec<(Value, bool)>)> {
    // Bound the select nesting — each level speculates another mask.
    if depth > 4 {
        return None;
    }
    let func = cx.func;
    let reduc_ok = |op: Opcode| {
        matches!(
            op,
            Opcode::Iadd
                | Opcode::Imul
                | Opcode::Band
                | Opcode::Bor
                | Opcode::Bxor
                | Opcode::Smin
                | Opcode::Smax
                | Opcode::Umin
                | Opcode::Umax
        )
    };
    match func.dfg.insts[i] {
        InstructionData::Binary { opcode, args }
            if reduc_ok(opcode) || matches!(opcode, Opcode::Fadd | Opcode::Fmul) =>
        {
            let (x, y) = (
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
            );
            let (xa, ya) = (cx.is_acc(x), cx.is_acc(y));
            if xa && !ya {
                return Some((opcode, y, vec![], vec![]));
            }
            if ya && !xa {
                return Some((opcode, x, vec![], vec![]));
            }
            // `PLIRON_LOOPVEC_BAND1=1`: see through `band(acc, K)` masking on
            // `Opcode::Band` reductions (`acc &= cond` on Rust `bool`). By
            // bitwise independence & associativity, `((init & K) & d0) & K ...`
            // equals `(init & d0 & d1 & ...) & K` for any `init`, `d_i`, `K`.
            if opcode == Opcode::Band && !xa && !ya && crate::env_is("PLIRON_LOOPVEC_BAND1", "1") {
                for (cand, other) in [(x, y), (y, x)] {
                    if let ValueDef::Result(mi, 0) = func.dfg.value_def(cand)
                        && let InstructionData::Binary {
                            opcode: Opcode::Band,
                            args: margs,
                        } = func.dfg.insts[mi]
                    {
                        let (mx, my) = (
                            func.dfg.resolve_aliases(margs[0]),
                            func.dfg.resolve_aliases(margs[1]),
                        );
                        let is_k = (cx.is_acc(mx) && iconst(func, my).is_some())
                            || (cx.is_acc(my) && iconst(func, mx).is_some());
                        if is_k {
                            return Some((opcode, other, vec![mi], vec![]));
                        }
                    }
                }
            }
            return None;
        }
        InstructionData::Ternary {
            opcode: Opcode::Fma,
            args,
        } if pliron_cfg::env_is("PLIRON_LOOPVEC_FMA", "1") => {
            let (a, b, c) = (
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
                func.dfg.resolve_aliases(args[2]),
            );
            if cx.is_acc(c) && !cx.is_acc(a) && !cx.is_acc(b) {
                return Some((Opcode::Fma, a, vec![], vec![]));
            }
            return None;
        }
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => {
            let c = func.dfg.resolve_aliases(args[0]);
            let (x, y) = (
                func.dfg.resolve_aliases(args[1]),
                func.dfg.resolve_aliases(args[2]),
            );
            if let ValueDef::Result(ci, _) = func.dfg.value_def(c)
                && let InstructionData::IntCompare {
                    cond, args: cargs, ..
                } = func.dfg.insts[ci]
            {
                let (a, b) = (
                    func.dfg.resolve_aliases(cargs[0]),
                    func.dfg.resolve_aliases(cargs[1]),
                );
                // Both the icmp and the select pair `acc` with the
                // same single delta value.
                let (aa, ba) = (cx.is_acc(a), cx.is_acc(b));
                let (xa, ya) = (cx.is_acc(x), cx.is_acc(y));
                let (da, dx) = (if aa { b } else { a }, if xa { y } else { x });
                if aa != ba && xa != ya && da == dx && !cx.is_acc(da) {
                    let d = da;
                    // `select(a cc b, x, y)`: picking the same operand
                    // the comparison favors is min, the other is max.
                    // The acc may reach either side through a forwarding
                    // param, so compare acc-sides, not raw values.
                    use cranelift_codegen::ir::condcodes::IntCC as CC;
                    let x_is_a = xa == aa;
                    let op = match (cond, x_is_a) {
                        (CC::UnsignedLessThan | CC::UnsignedLessThanOrEqual, true)
                        | (CC::UnsignedGreaterThanOrEqual | CC::UnsignedGreaterThan, false) => {
                            Opcode::Umin
                        }
                        (CC::UnsignedGreaterThanOrEqual | CC::UnsignedGreaterThan, true)
                        | (CC::UnsignedLessThan | CC::UnsignedLessThanOrEqual, false) => {
                            Opcode::Umax
                        }
                        (CC::SignedLessThan | CC::SignedLessThanOrEqual, true)
                        | (CC::SignedGreaterThanOrEqual | CC::SignedGreaterThan, false) => {
                            Opcode::Smin
                        }
                        (CC::SignedGreaterThanOrEqual | CC::SignedGreaterThan, true)
                        | (CC::SignedLessThan | CC::SignedLessThanOrEqual, false) => Opcode::Smax,
                        _ => return None,
                    };
                    return Some((op, d, vec![ci], vec![]));
                }
            }
            // `select(c, acc ⊕ d, acc)`: `acc ⊕ (d & mask(c))` per
            // lane. Only zero-identity ops compose this way. `c` may
            // not read `acc` (checked in `cond_tree`). The update arm
            // may nest another conditional select — the delta then
            // needs every level's mask (see `upd_decomp`'s doc).
            let (xa, ya) = (cx.is_acc(x), cx.is_acc(y));
            let (inner, invert) = if ya && !xa {
                (x, false)
            } else if xa && !ya {
                (y, true)
            } else {
                return None;
            };
            let ValueDef::Result(ii, _) = func.dfg.value_def(inner) else {
                return None;
            };
            let (op, d, mut aux, mut conds) = upd_decomp(cx, ii, depth + 1)?;
            // Only zero-identity ops mask this way — a nested min/max
            // or fadd select can't be a conditional update's inner.
            if !matches!(op, Opcode::Iadd | Opcode::Bor | Opcode::Bxor)
                || cx.is_acc(d)
                || cx.is_acc(c)
            {
                return None;
            }
            aux.push(ii);
            conds.push((c, invert));
            Some((op, d, aux, conds))
        }
        _ => None,
    }
}

/// Can `from` reach `to` along terminator edges without passing through
/// `avoid`? Bounded — past the visit cap answers true (treat as unsafe).
fn reaches_avoiding(func: &Function, from: Block, to: Block, avoid: Block) -> bool {
    if from == avoid {
        return false;
    }
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![from];
    while let Some(b) = stack.pop() {
        if b == to {
            return true;
        }
        if !seen.insert(b) || b == avoid {
            continue;
        }
        if seen.len() > 4096 {
            return true;
        }
        if let Some(t) = func.layout.last_inst(b) {
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                stack.push(bc.block(&func.dfg.value_lists));
            }
        }
    }
    false
}

/// Wide-vector capability probed off the function's `TargetIsa` by the
/// caller: `vbits` is the largest lane width the ISA may emit (128 keeps
/// the baseline shape); `fma`/`avx512bw` gate the wide ops that need
/// those flags beyond plain AVX2/AVX512F.
#[derive(Clone, Copy, Default)]
pub struct WideCaps {
    pub vbits: u32,
    pub fma: bool,
    pub avx512bw: bool,
    /// x86-64 without SSSE3 (the baseline target): no `pshufb`, so a byte
    /// or word lane reverse is an SSE2 unpack/shuffle/pack sequence (with
    /// `PLIRON_X64_SSE2SHUF`, on by default) or calls of a software helper.
    pub sse2_only: bool,
    /// Optional override for the vector unroll factor (`0` = default `UNROLL`).
    pub unroll: usize,
    /// `PLIRON_VEC_WASM_BIGU2=1`: cap `unroll` at 2 for heavy multi-stage
    /// widening (`elem*4 <= acc` or `Widen::Mul`) and FOR loops on wasm32,
    /// where `U=2` already saturates ports while cutting bytecode size 30-50%.
    pub big_unroll2: bool,
}

impl WideCaps {
    /// Baseline: 128-bit lanes, nothing extra.
    pub const BASE: Self = Self {
        vbits: 128,
        fma: false,
        avx512bw: false,
        sse2_only: false,
        unroll: 0,
        big_unroll2: false,
    };
}

fn plan(
    func: &Function,
    ps: &VMap<Value>,
    facts: &proots::Facts,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    noalias: &FxHashSet<Value>,
    fname: &str,
    cmp64: bool,
    x64: bool,
    wc: WideCaps,
    unroll: usize,
) -> Option<Plan> {
    let Some(info) = gather(func, cfg, dt, la, lp) else {
        why!(fname; "gather loop {:?}", lp);
    };
    let mut kinds = param_kinds(func, &info);
    let mut lagged: FxHashMap<usize, Value> = FxHashMap::default();
    upgrade_lagged(func, ps, &info, &mut kinds, &mut lagged);
    if pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::loopvec", "vec kinds {} {:?}: {:?}",
                fname,
                info.h,
                kinds
                    .iter()
                    .map(|k| match k {
                        Param::Step(s) => format!("S{s}"),
                        Param::Inv => "I".into(),
                        Param::Other => "?".into(),
                    })
                    .collect::<Vec<_>>()
            )
        };
    }
    // A `Param::Other` header param can still be a reduction accumulator:
    // `acc = acc ⊕ delta` for a lane-wise associative+commutative op. Each
    // latch must pass back the *same* update inst (a multi-latch loop with
    // different deltas can't be a single-block vector body), and `acc`'s
    // only in-body use must be that update.
    let mut reducs: Vec<Reduc> = Vec::new();
    let mut for_params: Vec<ForParam> = Vec::new();
    let mut acc_like: FxHashSet<Value> = FxHashSet::default();
    let mut other_ok = true;
    for j in 0..kinds.len() {
        if !matches!(kinds[j], Param::Other) {
            continue;
        }
        let p = func.dfg.block_params(info.h)[j];
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} analyzing, {} latches",
                    info.latches.len()
                )
            };
        }
        // The acc update as a lane op + delta: a whitelisted binary
        // (`acc ⊕ d`), a select-diamond min/max (`select(icmp cc acc d)`,
        // post-`ifconv`), or a conditional update (`select(c, acc ⊕ d, acc)`
        // — `filter`-style folds, masked lane-wise). `aux` is an extra inst
        // allowed to read `acc`; `cond` carries (predicate, invert) for the
        // conditional form.
        if last_on() && let Some((x, xi)) = last_value(func, dt, &info, p, j) {
            reducs.push(Reduc {
                idx: j,
                op: Opcode::Nop,
                delta: x,
                aty: func.dfg.value_type(p),
                widen: None,
                vb: 128,
                cond: None,
                upd: xi,
                aux: Vec::new(),
                ordered: true,
                fma_rhs: None,
                post_mask: None,
                last: true,
                bitpack: None,
            });
            continue;
        }
        let mut cx = AccCx::new(func, facts, &info, p);
        let mut upd: Option<(Inst, Opcode, Value, Vec<Inst>, Vec<(Value, bool)>)> = None;
        // Leaf arms of the value fed back on every latch: `(src, passes
        // acc unchanged, delivering edge)`. A `filter`-style conditional
        // update often keeps its diamond in the CFG: one latch feeds back
        // `acc ⊕ d`, a sibling feeds back `acc` itself — or a merge phi
        // inside the loop collects both, which `acc_leaves` unfolds to
        // the same arm set. The body brif that picked the arm is the
        // update's condition.
        let mut arms: Vec<(Block, bool, (Inst, usize))> = Vec::new();
        let mut leaves: Vec<(Value, (Inst, usize, Block))> = Vec::new();
        let mut ok = true;
        for &e in &info.latches {
            let a = func
                .dfg
                .resolve_aliases(*edge_args(func, e).get(j).unwrap_or(&p));
            let src = func.layout.inst_block(e.inst).unwrap_or(info.h);
            cx.pass.insert(e.inst);
            leaves.clear();
            cx.acc_leaves(a, (e.inst, e.slot, src), 0, &mut leaves);
            for &(lv, (li, ls, lsrc)) in &leaves {
                if lv == p {
                    arms.push((lsrc, true, (li, ls)));
                    continue;
                }
                let ValueDef::Result(i, _) = func.dfg.value_def(lv) else {
                    if pliron_cfg::tracing_on()
                        && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
                    {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} leaf is {:?}", func.dfg.value_def(lv))
                        };
                    }
                    ok = false;
                    break;
                };
                let Some((op, d, aux, cnd)) = upd_decomp(&mut cx, i, 0) else {
                    if pliron_cfg::tracing_on()
                        && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
                    {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} upd_decomp fails {}",
                                func.dfg.display_inst(i)
                            )
                        };
                    }
                    ok = false;
                    break;
                };
                if let Some((pi, po, pd, paux, pc)) = &upd {
                    if !(*pi == i && *po == op && *pd == d && *paux == aux && *pc == cnd) {
                        if pliron_cfg::tracing_on()
                            && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} second update {}",
                                    func.dfg.display_inst(i)
                                )
                            };
                        }
                        ok = false;
                        break;
                    }
                } else {
                    upd = Some((i, op, d, aux, cnd));
                }
                arms.push((lsrc, false, (li, ls)));
            }
            if !ok {
                break;
            }
        }
        if !ok {
            // `PLIRON_VEC_FOR=1`: a non-reduction `Param::Other` whose latches
            // all feed back the same in-body SSA value `nv` (distinct from `p`)
            // is a candidate first-order recurrence (`p_{i+1} = lane_expr(i)`).
            // Acyclicity and lane-wiseness are proven below by checking that
            // `nv` enters `can_vec` *before* `p` itself is added.
            if for_on() && for_params.len() < 2 && !info.latches.is_empty() {
                let first = func.dfg.resolve_aliases(
                    *edge_args(func, info.latches[0]).get(j).unwrap_or(&p),
                );
                let same = first != p
                    && info.latches[1..].iter().all(|&e| {
                        func.dfg
                            .resolve_aliases(*edge_args(func, e).get(j).unwrap_or(&p))
                            == first
                    });
                let pty_ok = {
                    let pt = func.dfg.value_type(p);
                    !pt.is_vector() && pt.bits() <= 64
                };
                let in_body = matches!(func.dfg.value_def(first), ValueDef::Result(ni, _)
                    if func.layout.inst_block(ni).is_some_and(|b| info.body.contains(&b) && !body_deadend(func, &info, b)));
                let used_in_body = info.body.iter().any(|&b| {
                    func.layout.block_insts(b).any(|i| {
                        func.dfg
                            .inst_values(i)
                            .any(|v| func.dfg.resolve_aliases(v) == p)
                    })
                });
                if same && pty_ok && in_body && used_in_body {
                    for_params.push(ForParam {
                        idx: j,
                        param: p,
                        next: first,
                    });
                    continue;
                }
            }
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
            {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} latch args not one update inst")
                };
            }
            other_ok = false;
            continue;
        }
        let Some((ui, op, delta, aux, mut cnd)) = upd else {
            // Every arm passed `acc` through (e.g. behind block
            // params) — effectively invariant, just not recognized.
            kinds[j] = Param::Inv;
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
            {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} reclassified Inv")
                };
            }
            continue;
        };
        if arms.iter().any(|&(_, pass, _)| pass) {
            // The add/pass split must be decided by one brif whose arms
            // dominate the respective leaf edges' sources.
            if !cnd.is_empty() {
                other_ok = false;
                continue;
            }
            // An arm belongs to side `d` when its leaf's source block is
            // dominated by `d`, or when the leaf was delivered on this
            // very brif's edge to `d` (the arm src is the brif block
            // itself — dominance can't see the edge choice).
            let on_side = |t: Inst, d: Block, s: Block, e: (Inst, usize)| {
                dt.block_dominates(d, s)
                    || (e.0 == t
                        && edge_dest(
                            func,
                            Edge {
                                inst: e.0,
                                slot: e.1,
                            },
                        ) == d)
            };
            let gated = |t: Inst, tb: Block, eb: Block| {
                let gc = match func.dfg.insts[t] {
                    InstructionData::Brif { arg, .. } => func.dfg.resolve_aliases(arg),
                    _ => return None,
                };
                if arms
                    .iter()
                    .all(|&(s, pass, e)| on_side(t, if pass { eb } else { tb }, s, e))
                {
                    Some((gc, false))
                } else if arms
                    .iter()
                    .all(|&(s, pass, e)| on_side(t, if pass { tb } else { eb }, s, e))
                {
                    Some((gc, true))
                } else {
                    None
                }
            };
            // The gating brif is usually the header's own (`if c { acc ⊕= d }`
            // loops test at the top); an interior merge puts it deeper.
            // Try every in-body two-way brif in a deterministic order —
            // dominance does the proving.
            let mut cand: Vec<Inst> = info
                .body
                .iter()
                .filter_map(|&b| func.layout.last_inst(b))
                .collect();
            cand.sort_unstable();
            let gc = cand
                .into_iter()
                .filter_map(|t| {
                    let dests = func.dfg.insts[t]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    let [tb, eb] = dests[..] else { return None };
                    let tb = tb.block(&func.dfg.value_lists);
                    let eb = eb.block(&func.dfg.value_lists);
                    // A `brif c, X, X` can't split anything — and would
                    // pass the dominance test vacuously.
                    if tb == eb {
                        return None;
                    }
                    gated(t, tb, eb)
                })
                .next()
                .or_else(|| {
                    // The pass-through edge itself may be an arm of the
                    // gating brif: `if c { acc ⊕= d }` in an interior block
                    // ends `brif c, upd_path, h` — the pass edge is slot 1.
                    // The brif's other dest must dominate every update
                    // arm's source, and there can be only one pass arm.
                    if arms.iter().filter(|&&(_, pass, _)| pass).count() != 1 {
                        return None;
                    }
                    let &(_, _, (i, slot)) = arms.iter().find(|&&(_, pass, _)| pass)?;
                    let InstructionData::Brif { arg, .. } = func.dfg.insts[i] else {
                        return None;
                    };
                    let dests = func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    let [d0, d1] = dests[..] else { return None };
                    let other = if slot == 0 { d1 } else { d0 }.block(&func.dfg.value_lists);
                    // Pass on the true arm means the update fires when the
                    // cond is false — the lane mask needs the inversion.
                    let invert = slot == 0;
                    arms.iter()
                        .all(|&(s, pass, _)| pass || dt.block_dominates(other, s))
                        .then(|| (func.dfg.resolve_aliases(arg), invert))
                });
            let Some(gc) = gc else {
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
                {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} CFG diamond has no gating brif")
                    };
                }
                other_ok = false;
                continue;
            };
            cnd = vec![gc];
        }
        // `acc` may not be read anywhere else in the loop (e.g. an exit
        // test on the accumulator would need the lane-wise partial sums);
        // the select's icmp and the conditional update's inner op are
        // legitimate extra readers, as are insts whose results are dead.
        let mut used: FxHashSet<Value> = FxHashSet::default();
        for &b in &info.body {
            for i in func.layout.block_insts(b) {
                used.extend(
                    func.dfg
                        .inst_args(i)
                        .iter()
                        .map(|&a| func.dfg.resolve_aliases(a)),
                );
            }
        }
        let allowed: FxHashSet<Inst> = [ui]
            .into_iter()
            .chain(aux.iter().copied())
            .chain(cx.pass.iter().copied())
            .collect();
        // `acc` shows up at inst args as `p` or a `like` param carrying it.
        let is_acc_arg = |a: Value| {
            let a = func.dfg.resolve_aliases(a);
            a == p || cx.like.contains(&a)
        };
        // A pure inst whose results are all dead can read `acc` harmlessly
        // (dead insts aren't emitted in the vector body); anything else makes
        // the loop non-vectorizable.
        let bad_use = info
            .body
            .iter()
            .flat_map(|&b| func.layout.block_insts(b))
            .filter(|&i| !body_deadend(func, &info, func.layout.inst_block(i).unwrap()))
            .any(|i| {
                if allowed.contains(&i) || !func.dfg.inst_args(i).iter().any(|&a| is_acc_arg(a)) {
                    return false;
                }
                let op = func.dfg.insts[i].opcode();
                let pure = !(op.can_trap()
                    || op.can_load()
                    || op.can_store()
                    || op.is_call()
                    || op.is_terminator()
                    || op.other_side_effects());
                !(pure
                    && func
                        .dfg
                        .inst_results(i)
                        .iter()
                        .all(|&r| !used.contains(&func.dfg.resolve_aliases(r))))
            });
        if bad_use || reducs.iter().filter(|r| !r.last).count() >= 2 {
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
            {
                for &b in &info.body {
                    for i in func.layout.block_insts(b) {
                        if !allowed.contains(&i)
                            && func.dfg.inst_args(i).iter().any(|&a| is_acc_arg(a))
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} extra use {}",
                                    func.dfg.display_inst(i)
                                )
                            };
                        }
                    }
                }
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::loopvec", "vec reduc?: param {j} extra use")
                };
            }
            other_ok = false;
            continue;
        }
        let ordered = matches!(op, Opcode::Fadd | Opcode::Fmul | Opcode::Fma);
        let fma_rhs = if op == Opcode::Fma {
            let InstructionData::Ternary {
                opcode: Opcode::Fma,
                args,
            } = func.dfg.insts[ui]
            else {
                other_ok = false;
                continue;
            };
            Some(func.dfg.resolve_aliases(args[1]))
        } else {
            None
        };
        if ordered && !cnd.is_empty() {
            // A conditional ordered update can't be masked lane-wise —
            // `select` per lane would still serialize correctly but the
            // plumbing isn't worth it.
            other_ok = false;
            continue;
        }
        // If `upd_decomp` looked through `band(acc, K)` into `aux`, verify
        // that inner masked value is only consumed by `ui` (never escapes or
        // feeds another live op).
        let post_mask: Option<i64> = if op == Opcode::Band {
            let mut mk = None;
            let mut aux_bad = false;
            for &ai in &aux {
                if let InstructionData::Binary {
                    opcode: Opcode::Band,
                    args: [a0, a1],
                } = func.dfg.insts[ai]
                {
                    let (a0, a1) = (func.dfg.resolve_aliases(a0), func.dfg.resolve_aliases(a1));
                    let k = if is_acc_arg(a0) {
                        iconst(func, a1)
                    } else if is_acc_arg(a1) {
                        iconst(func, a0)
                    } else {
                        None
                    };
                    if let Some(k) = k {
                        let mres = func.dfg.first_result(ai);
                        let mres = func.dfg.resolve_aliases(mres);
                        let escaped = info
                            .body
                            .iter()
                            .flat_map(|&b| func.layout.block_insts(b))
                            .any(|other| {
                                other != ui
                                    && func
                                        .dfg
                                        .inst_args(other)
                                        .iter()
                                        .any(|&a| func.dfg.resolve_aliases(a) == mres)
                            });
                        let escaped_out = func.layout.blocks().any(|b| {
                            !info.body.contains(&b)
                                && func.layout.block_insts(b).any(|other| {
                                    func.dfg
                                        .inst_args(other)
                                        .iter()
                                        .any(|&a| func.dfg.resolve_aliases(a) == mres)
                                })
                        });
                        if escaped || escaped_out {
                            aux_bad = true;
                        } else {
                            mk = Some(k);
                        }
                    }
                }
            }
            if aux_bad {
                other_ok = false;
                continue;
            }
            mk
        } else {
            None
        };
        acc_like.extend(cx.like.iter().copied());
        reducs.push(Reduc {
            idx: j,
            op,
            delta,
            aty: func.dfg.value_type(p),
            widen: None,
            vb: 128,
            cond: (!cnd.is_empty()).then(|| Cond {
                cs: cnd
                    .into_iter()
                    .map(|(c, invert)| CondTerm {
                        c,
                        invert,
                        needs_ne: false,
                    })
                    .collect(),
                insts: FxHashSet::default(),
            }),
            upd: ui,
            aux,
            ordered,
            fma_rhs,
            post_mask,
            last: false,
            bitpack: None,
        });
    }
    if !other_ok {
        why!(fname; "non-linear param {:?}", info.h);
    }
    // Interior-block params would need threading through the vector loop —
    // unless every use is a branch arg (CFG diamonds thread the acc through
    // a passthrough block this way; the flat vector body never reads them).
    // Params proven to carry a reduction's acc (`acc_like`) are exempt:
    // the vector accumulator stands in for them and their in-body reads
    // were already confined to the update insts above.
    for &b in &info.body {
        if b == info.h {
            continue;
        }
        for &pv in func.dfg.block_params(b) {
            if acc_like.contains(&pv) {
                continue;
            }
            let bad = info
                .body
                .iter()
                .flat_map(|&bb| func.layout.block_insts(bb))
                .any(|i| {
                    func.dfg
                        .inst_args(i)
                        .iter()
                        .any(|&a| func.dfg.resolve_aliases(a) == pv)
                        && !func.dfg.insts[i].opcode().is_terminator()
                });
            if bad {
                why!(fname; "interior block params {:?}", info.h);
            }
        }
    }
    // The count exit: pre-tested only, so the epilogue may run 0 iterations.
    // `count`'s `store` arg is a body inst used for post-tested detection —
    // pass a real memory op, not the latch terminator (which never dominates
    // its own edge).
    let body_mem = match info
        .body
        .iter()
        .flat_map(|&b| func.layout.block_insts(b))
        .find(|&i| func.dfg.insts[i].opcode().can_load() || func.dfg.insts[i].opcode().can_store())
    {
        Some(i) => i,
        // IV-driven loops (`(lo..=hi).contains(&i)` counts) have no
        // memory op — the lane stream is the iv itself. Any in-body
        // inst serves the post-test dominance probe; the update inst
        // is guaranteed inside the body.
        None => match reducs.first() {
            Some(r) => r.upd,
            None => why!(fname; "no body mem op {:?}", info.h),
        },
    };
    // A count exit is usable when every other exit is provably dead, folds
    // to a runtime pred, or is a lane-wise early-exit test. Prefer the
    // first attempt needing no early exits — a bounds-check exit that
    // `early_cond` accepts may still fold to a pred under a different
    // count choice (and early exits rule out stores/reductions anyway).
    let mut fully_guarded = None;
    let mut with_early = None;
    for &e in &info.exits {
        let Some(c) = count(func, dt, &info, &kinds, e, body_mem, false) else {
            continue;
        };
        let mut ps = Vec::new();
        let mut es = Vec::new();
        let mut ok = true;
        for &e2 in &info.exits {
            if e2 == e || never_taken(func, e2) || guard_dead(func, &c, e2) {
                continue;
            }
            // A duplicate count test on a sibling latch (`filter`-shape
            // loops test the trip bound on every backedge) is covered by
            // the vector loop's group check.
            // `post_tested` isn't compared: it's per-exit (a memory op in
            // the sibling's own latch block, not a trip-count property) —
            // only the chosen exit's value drives the epilogue-entry pred.
            let c2 = count(func, dt, &info, &kinds, e2, body_mem, false);
            if c2.as_ref().is_some_and(|c2| {
                c2.iv == c.iv
                    && c2.base == c.base
                    && c2.bound == c.bound
                    && c2.step == c.step
                    && c2.stay == c.stay
                    && c2.on_next == c.on_next
            }) {
                continue;
            }
            if !guard_pred(func, &info, &kinds, &c, e2, &mut ps) {
                match early_cond(func, &info, e2) {
                    Some(ec) => {
                        if pliron_cfg::tracing_on()
                            && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::loopvec", "vec exit {} -> early_cond {ec:?}",
                                    func.dfg.display_inst(e2.inst)
                                )
                            };
                        }
                        es.push(ec);
                    }
                    None => {
                        if pliron_cfg::tracing_on()
                            && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::loopvec", "vec exit {} uncovered, kills count cand",
                                    func.dfg.display_inst(e2.inst)
                                )
                            };
                        }
                        ok = false;
                        break;
                    }
                }
            }
        }
        if !ok {
            continue;
        }
        if es.is_empty() {
            fully_guarded = Some((e, c, ps));
            break;
        }
        if with_early.is_none() {
            with_early = Some((e, c, ps, es));
        }
    }
    let mut early: Vec<(Value, bool)> = Vec::new();
    let Some((exit, cnt, extra)) = (match (fully_guarded, with_early) {
        (Some((e, c, ps)), _) => Some((e, c, ps)),
        (None, Some((e, c, ps, es))) => {
            early = es;
            Some((e, c, ps))
        }
        (None, None) => None,
    }) else {
        why!(fname; "no counting exit {:?}", info.h);
    };
    // Scan body insts into contiguous affine mem ops and the rest, in layout
    // order — the per-stream program order must be preserved in the vector
    // loop (a store followed by a load on the same stream reads back the new
    // value).
    let mut elem: Option<Type> = None;
    let mut mems: Vec<Inst> = Vec::new();
    let mut other: Vec<Inst> = Vec::new();
    // `PLIRON_VEC_NARROWLD`: per memory inst (access type, lane type,
    // sign-extending) — the lane type is the loaded result's or the stored
    // value's type.
    let narrowld = narrowld_on();
    let mut macc: Vec<(Type, Type, bool)> = Vec::new();
    let mut mixed_seen = false;
    for b in func
        .layout
        .blocks()
        .filter(|b| info.body.contains(b) && !body_deadend(func, &info, *b))
        .collect::<Vec<_>>()
    {
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op.is_terminator() {
                match op {
                    Opcode::Jump => {}
                    Opcode::Brif if info.exits.iter().any(|e| e.inst == i) => {}
                    // A non-exit brif may gate a CFG-diamond conditional
                    // reduction; checked against `reducs[].cond` below.
                    Opcode::Brif => other.push(i),
                    _ => why!(fname; "terminator {}", func.dfg.display_inst(i)),
                }
                continue;
            }
            let t = match func.dfg.insts[i] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    offset,
                    ..
                } if i32::from(offset) == 0 && loadfwd::notrap(func, i) => {
                    func.dfg.value_type(func.dfg.first_result(i))
                }
                // Extending loads (e.g. `a[i] as u64` from `&[u8]` →
                // `uload8.i64`): the element width is the access width; the
                // widened result may only feed a reduction accumulator.
                InstructionData::Load { opcode, offset, .. }
                    if i32::from(offset) == 0 && loadfwd::notrap(func, i) =>
                {
                    match opcode {
                        Opcode::Uload8 | Opcode::Sload8 => types::I8,
                        Opcode::Uload16 | Opcode::Sload16 => types::I16,
                        Opcode::Uload32 | Opcode::Sload32 => types::I32,
                        _ => {
                            other.push(i);
                            continue;
                        }
                    }
                }
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    offset,
                    ..
                } if i32::from(offset) == 0 && loadfwd::notrap(func, i) => {
                    func.dfg.value_type(func.dfg.resolve_aliases(args[0]))
                }
                _ => {
                    other.push(i);
                    continue;
                }
            };
            if vf_of(t).is_none() {
                why!(fname; "elem type {t}");
            }
            let (lt, sx) = match func.dfg.insts[i] {
                InstructionData::Load { opcode, .. } => (
                    func.dfg.value_type(func.dfg.first_result(i)),
                    matches!(opcode, Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32),
                ),
                InstructionData::Store { args, .. } if narrowld => {
                    match narrow_store_src(func, args[0]) {
                        Some(x) => (func.dfg.value_type(x), false),
                        None => (t, false),
                    }
                }
                _ => (t, false),
            };
            macc.push((t, lt, sx));
            match elem {
                None => elem = Some(t),
                Some(e) if e == t => {}
                _ if narrowld => mixed_seen = true,
                _ => why!(fname; "mixed elem types {}", func.dfg.display_inst(i)),
            }
            mems.push(i);
        }
    }
    // A mixed loop under `PLIRON_VEC_NARROWLD`: every lane value one width
    // `W` (i32 and f32 lanes together are fine), accesses at most `W` wide.
    // `elem` becomes the lane type of a full-width access (an integer of
    // width `W` if every access is narrow); narrow streams widen on load.
    let mixed = mixed_seen && {
        let w = macc[0].1.bits();
        let full = macc.iter().find(|&&(a, l, _)| a == l).map(|&(_, l, _)| l);
        let ok = macc.iter().all(|&(a, l, _)| {
            l.bits() == w && a.bits() <= w && vf_of(l).is_some() && (a != l || Some(l) == full)
        })
            && reducs.is_empty()
            && early.is_empty()
            // Loads widen; a store narrows only an `ireduce`d lane.
            && mems.iter().zip(&macc).all(|(&i, &(a, l, _))| match func.dfg.insts[i] {
                InstructionData::Store { args, .. } => a == l || narrow_store_src(func, args[0]).is_some(),
                _ => true,
            });
        if !ok {
            why!(fname; "mixed elem types (narrow loads)");
        }
        elem = Some(
            macc.iter()
                .find(|&&(a, l, _)| a == l)
                .map(|&(_, l, _)| l)
                .unwrap_or_else(|| Type::int(w as u16).unwrap()),
        );
        true
    };
    let iv_ty = func.dfg.value_type(cnt.iv);
    let Some(elem) = elem.or_else(|| {
        // IV-as-stream: `count(lo <= i && i <= hi)`-style loops need no
        // loads — lane k of the stream is `iv + k*step`. Lane type = iv
        // type; only loops with a lane-typed iv and a reduction qualify.
        (!reducs.is_empty() && vf_of(iv_ty).is_some()).then_some(iv_ty)
    }) else {
        why!(fname; "no mem ops");
    };
    let ebytes = i64::from(elem.bytes());
    // Lane-typedness check only — `vf`/`vt` are computed below once the
    // wide-vector caps are known.
    if vf_of(elem).is_none() {
        why!(fname; "vf");
    }
    if mems.len() + other.len() > MAX_OPS {
        why!(fname; "too many ops");
    }
    // Group mem insts into streams by identical address value; an in-place
    // `a[i] = f(a[i])` shares one address SSA value and merges naturally.
    let mut streams: Vec<Stream> = Vec::new();
    let mut by_addr: FxHashMap<Value, usize> = FxHashMap::default();
    let mut loads: Vec<(Inst, usize)> = Vec::new();
    let mut stores: Vec<(Inst, usize)> = Vec::new();
    let mut mems2: Vec<(Inst, usize)> = Vec::new();
    let ilv = ilv_on() && early.is_empty();
    let mut saddr: Vec<Value> = Vec::new();
    for (mi, &i) in mems.iter().enumerate() {
        // Per-stream access width (only differs from `ebytes` in a mixed
        // `PLIRON_VEC_NARROWLD` loop).
        let (seb, ssx) = if mixed {
            (i64::from(macc[mi].0.bytes()), macc[mi].2)
        } else {
            (ebytes, false)
        };
        let (arg, is_store) = match func.dfg.insts[i] {
            InstructionData::Load { arg, .. } => (arg, false),
            InstructionData::Store { args, .. } => (args[1], true),
            _ => unreachable!(),
        };
        let a = func.dfg.resolve_aliases(arg);
        let idx = match by_addr.get(&a) {
            Some(&j) => {
                if streams[j].eb != seb || streams[j].sext != ssx {
                    why!(fname; "mixed access widths on one address {}", func.dfg.display_inst(i));
                }
                j
            }
            None => {
                // Lane-gather (strided) streams are loads-only and pay
                // ~2 insts/lane — only worthwhile at vf ≤ 4 lanes. Not in a
                // mixed loop (one access width per stream, contiguous).
                let gather = (!is_store && ebytes >= 4 && !mixed) || ilv;
                let Some((base, rootv, direct, neg, stride)) =
                    stream_base(func, &info, &kinds, &cnt, a, seb, gather)
                else {
                    why!(fname; "addr {}", func.dfg.display_inst(i));
                };
                if mixed && neg {
                    why!(fname; "descending stream in a mixed loop");
                }
                streams.push(Stream {
                    base,
                    root_val: rootv,
                    direct,
                    neg,
                    stride,
                    eb: seb,
                    sext: ssx,
                });
                by_addr.insert(a, streams.len() - 1);
                saddr.push(a);
                streams.len() - 1
            }
        };
        if streams.len() > 8 {
            why!(fname; "too many streams");
        }
        mems2.push((i, idx));
        (if is_store { &mut stores } else { &mut loads }).push((i, idx));
    }
    if stores.is_empty() && reducs.is_empty() && early.is_empty() {
        why!(fname; "no stores");
    }
    let (igroups, ig_of, keep_last) = if ilv && streams.iter().any(|s| s.stride > 1) {
        match interleave_groups(func, &streams, &saddr, &loads, &stores, &mems2, ebytes) {
            Ok(g) => g,
            Err(m) => why!(fname; "interleave group: {m}"),
        }
    } else {
        (Vec::new(), vec![None; streams.len()], false)
    };
    // `PLIRON_VEC_ILV_SSE2_GUARD` (default on since 2026-12-26, `=0` off): on baseline x86-64 (SSE2
    // without SSSE3), arbitrary `shuffle`s emitted for narrow (`eb < 4`) or
    // `s >= 3` interleave groups (e.g. `RGB`/`RGBA` `ld3`/`st3`/`ld4`/`st4`,
    // including `f32x4` `st3`) lower to the 60-insn software helper
    // `__cranelift_x86_pshufb` (+75.6M on `image` when `SELKNOWN_VEC` is on).
    // 2-field 4-byte/8-byte groups (`fft_f64`'s `f64x2` `s == 2, eb == 8`)
    // use native SSE2 `punpck*`/`pshufd` and stay enabled.
    if wc.sse2_only
        && !igroups.is_empty()
        && igroups
            .iter()
            .any(|g| g.s > 2 || g.fields.iter().any(|&(si, _)| streams[si].eb < 4))
        && pliron_cfg::env_is("PLIRON_VEC_ILV_SSE2_GUARD", "1")
    {
        why!(fname; "sse2-only interleave group (pshufb libcall)");
    }
    // Disjointness: for every (load,store) and (store,store) pair on distinct
    // streams, prove non-overlap on roots or emit a runtime range check.
    // Same-stream pairs are per-iteration same-address — safe in groups.
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for &(_, li) in loads.iter().chain(&stores) {
        for &(_, si) in &stores {
            if li == si {
                continue;
            }
            // Identical base exprs touch the same address each iteration —
            // a split load/store pair on one access (`c[i] += x`) — safe as
            // same-stream even though two SSA addr values made two streams.
            if streams[li].base == streams[si].base {
                continue;
            }
            // Two fields of one interleave group: distinct elements of one
            // stride by construction.
            if ig_of[li].is_some() && ig_of[li].map(|x| x.0) == ig_of[si].map(|x| x.0) {
                continue;
            }
            // Normalized roots: a `noalias` scope name over a stack_addr
            // peels to its slot, so a scoped access and a direct access
            // of the same local compare equal rather than disjoint.
            let (lr, _) = loadfwd::norm_root(func, ps, noalias, streams[li].root_val);
            let (sr, _) = loadfwd::norm_root(func, ps, noalias, streams[si].root_val);
            let na = |r: Root| matches!(r, Root::V(v) if noalias.contains(&v));
            let disjoint = |lr: Root, sr: Root| match (lr, sr) {
                (Root::S(a), Root::S(b)) => a != b,
                _ => {
                    lr != sr
                        && ((na(lr) && (na(sr) || matches!(sr, Root::S(_))))
                            || (na(sr) && matches!(lr, Root::S(_))))
                }
            };
            let mut proven = disjoint(lr, sr);
            if !proven && phiroot_on() {
                let mut budget = 64;
                let mut st = Vec::new();
                let bl = based_obj(func, facts, noalias, streams[li].root_val, &mut st, &mut budget);
                let bs = based_obj(func, facts, noalias, streams[si].root_val, &mut st, &mut budget);
                if let (Based::Obj(a), Based::Obj(b)) = (bl, bs) {
                    proven = disjoint(a, b);
                }
                if pliron_cfg::tracing_on() {
                    let show = |b: Based| match b {
                        Based::Obj(Root::V(v)) => format!("{v}"),
                        Based::Obj(r) => format!("{r:?}"),
                        Based::Cyc => "cyc".into(),
                        Based::Unknown => "?".into(),
                    };
                    tracing::debug!(target: "pliron::loopvec", "phiroot {fname}: {} -> {}, {} -> {}: {proven}",
                        streams[li].root_val, show(bl), streams[si].root_val, show(bs));
                }
            }
            if !proven && !pairs.contains(&(li, si)) {
                pairs.push((li, si));
            }
        }
    }
    // Loop-invariant values: outv-able, or a pure in-loop inst whose operands
    // are all invariant (e.g. rustc's `band k, 31` shift mask). emit_scalar
    // re-materializes these in the vector block.
    let mut inv: FxHashSet<Value> = FxHashSet::default();
    loop {
        let mut grew = false;
        for &i in &other {
            let op = func.dfg.insts[i].opcode();
            if op.is_terminator()
                || op.can_trap()
                || op.can_load()
                || op.can_store()
                || op.is_call()
                || op.other_side_effects()
            {
                continue;
            }
            let rs = func.dfg.inst_results(i);
            if rs.len() != 1 {
                continue;
            }
            let rv = func.dfg.resolve_aliases(rs[0]);
            if inv.contains(&rv) {
                continue;
            }
            if func.dfg.inst_args(i).iter().all(|&a| {
                let a = func.dfg.resolve_aliases(a);
                inv.contains(&a) || outv(func, &info, &kinds, a).is_some()
            }) {
                inv.insert(rv);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    // Lane-wise replicability: seeds are load results; a whitelisted op is
    // replicable when all operands are replicable or splattable.
    let mut can_vec: FxHashSet<Value> = FxHashSet::default();
    let mut masks: FxHashSet<Value> = FxHashSet::default();
    let mut splat_cache: FxHashMap<Value, bool> = FxHashMap::default();
    splat_cache.extend(inv.iter().map(|&v| (v, true)));
    for &(l, _) in &loads {
        can_vec.insert(func.dfg.resolve_aliases(func.dfg.first_result(l)));
    }
    // IV-as-stream loops: lane k of the iv is `iv + k*step`, emitted per
    // group as a base splat plus an iota `vconst` (`apply` pre-seeds each
    // group's `vmap` with it). The iota is `p.vt`-typed, so a non-`elem`
    // iv (an i64 index in an `f32` loop) would mistype it.
    let iv_stream = mems.is_empty();
    if iv_stream && func.dfg.value_type(cnt.iv) == elem {
        can_vec.insert(cnt.iv);
    }
    // A mixed loop splats any scalar of the lane width at its own type
    // (`emit_val`): an `i32` clamp bound next to `f32` lanes.
    let splat_lane_ok = |func: &Function, v: Value, elem: Type| {
        splat_lane_ok(func, v, elem) || (mixed && {
            let t = func.dfg.value_type(v);
            !t.is_vector() && t.bits() == elem.bits()
        })
    };
    let run_can_vec = |can_vec: &mut FxHashSet<Value>,
                       masks: &mut FxHashSet<Value>,
                       splat_cache: &mut FxHashMap<Value, bool>| {
        loop {
            let mut grew = false;
            for &i in &other {
                let rs = func.dfg.inst_results(i);
                if rs.is_empty() {
                    continue;
                }
                let rv = func.dfg.resolve_aliases(rs[0]);
                if can_vec.contains(&rv) || masks.contains(&rv) {
                    continue;
                }
                let data = &func.dfg.insts[i];
                if mixed {
                    // Every lane value of a mixed loop is `elem`-wide.
                    if func.dfg.value_type(rv).bits() != elem.bits()
                        || func.dfg.value_type(rv).is_vector()
                    {
                        continue;
                    }
                    if let InstructionData::Unary { opcode, arg } = *data
                        && is_lane_cvt(opcode)
                    {
                        let a = func.dfg.resolve_aliases(arg);
                        if func.dfg.value_type(a).bits() == elem.bits() && can_vec.contains(&a) {
                            can_vec.insert(rv);
                            grew = true;
                        }
                        continue;
                    }
                }
                if !vec_op_ok(data.opcode(), elem) {
                    continue;
                }
                let ok = match data {
                    // Vector shifts take a *scalar* amount — per-lane amounts
                    // aren't expressible, so arg 1 must be loop-invariant.
                    InstructionData::Binary {
                        opcode: Opcode::Ishl | Opcode::Ushr | Opcode::Sshr,
                        args,
                    } => {
                        let x = func.dfg.resolve_aliases(args[0]);
                        let s = func.dfg.resolve_aliases(args[1]);
                        (can_vec.contains(&x)
                            || (is_splat(func, &info, &kinds, splat_cache, x)
                                && splat_lane_ok(func, x, elem)))
                            && is_splat(func, &info, &kinds, splat_cache, s)
                    }
                    // Mask-valued bitwise ops stay masks (e.g. the `bor` chain
                    // ifconv's br_table conversion builds); mixed with
                    // lane-replicable data they're still lane-exact — `band(m, 1)`
                    // yields {0,1} lanes, `bor(x, m & k)` a masked merge — so the
                    // result is a plain value.
                    InstructionData::Binary {
                        opcode: Opcode::Band | Opcode::Bor | Opcode::Bxor,
                        args,
                    } => {
                        let mut all_mask = true;
                        let ok = args.iter().all(|&a| {
                            let a = func.dfg.resolve_aliases(a);
                            if masks.contains(&a) {
                                return true;
                            }
                            all_mask = false;
                            can_vec.contains(&a)
                                || (is_splat(func, &info, &kinds, splat_cache, a)
                                    && splat_lane_ok(func, a, elem))
                        });
                        if ok {
                            (if all_mask { &mut *masks } else { &mut *can_vec }).insert(rv);
                            grew = true;
                        }
                        continue;
                    }
                    InstructionData::Binary { args, .. } => args.iter().all(|&a| {
                        let a = func.dfg.resolve_aliases(a);
                        can_vec.contains(&a)
                            || (is_splat(func, &info, &kinds, splat_cache, a)
                                && splat_lane_ok(func, a, elem))
                    }),
                    InstructionData::Unary {
                        opcode: Opcode::Bnot,
                        arg,
                    } if masks.contains(&func.dfg.resolve_aliases(*arg)) => {
                        masks.insert(rv);
                        grew = true;
                        continue;
                    }
                    InstructionData::Unary { arg, .. } => {
                        let a = func.dfg.resolve_aliases(*arg);
                        can_vec.contains(&a)
                            || (is_splat(func, &info, &kinds, splat_cache, a)
                                && splat_lane_ok(func, a, elem))
                    }
                    // `(a < c) == (c < b)` (png's Paeth): equality of two masks
                    // is a mask, lane by lane (all-ones or zero on both sides).
                    InstructionData::IntCompare {
                        cond: IntCC::Equal | IntCC::NotEqual,
                        args,
                        ..
                    } if maskcmp_on()
                        && args
                            .iter()
                            .all(|&a| masks.contains(&func.dfg.resolve_aliases(a))) =>
                    {
                        masks.insert(rv);
                        grew = true;
                        continue;
                    }
                    InstructionData::IntCompare { args, .. }
                    | InstructionData::FloatCompare { args, .. } => {
                        let ok = args.iter().all(|&a| {
                            let a = func.dfg.resolve_aliases(a);
                            can_vec.contains(&a)
                                || (is_splat(func, &info, &kinds, splat_cache, a)
                                    && splat_lane_ok(func, a, elem))
                        });
                        if ok {
                            masks.insert(rv);
                            grew = true;
                        }
                        continue;
                    }
                    // A short-circuit `a || b` / `a && b` that ifconv flattened:
                    // `select(m, 1, m2)` / `select(m, m2, 0)` over 0/1 compare
                    // results. As lanes it is a mask (`emit_val` widens the
                    // constant 1 to all ones), so it can feed an early exit.
                    InstructionData::Ternary {
                        args,
                        opcode: Opcode::Select,
                        ..
                    } if mask_select(func, masks, args) => {
                        masks.insert(rv);
                        grew = true;
                        continue;
                    }
                    InstructionData::Ternary {
                        args,
                        opcode: Opcode::Select,
                        ..
                    } => {
                        masks.contains(&func.dfg.resolve_aliases(args[0]))
                            && args[1..].iter().all(|&a| {
                                let a = func.dfg.resolve_aliases(a);
                                can_vec.contains(&a)
                                    || (is_splat(func, &info, &kinds, splat_cache, a)
                                        && splat_lane_ok(func, a, elem))
                            })
                    }
                    InstructionData::Ternary { args, .. } => args.iter().all(|&a| {
                        let a = func.dfg.resolve_aliases(a);
                        can_vec.contains(&a)
                            || (is_splat(func, &info, &kinds, splat_cache, a)
                                && splat_lane_ok(func, a, elem))
                    }),
                    _ => false,
                };
                if ok {
                    can_vec.insert(rv);
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
    };
    run_can_vec(&mut can_vec, &mut masks, &mut splat_cache);
    // Validate first-order recurrences before admitting their header params:
    // because `for_params` are not yet in `can_vec`, membership of `fp.next`
    // in `can_vec` proves `fp.next` is a pure lane-wise function of current
    // iteration inputs with no cyclic dependence on any `Param::Other`.
    if !for_params.is_empty() {
        let first_st = mems2
            .iter()
            .position(|&(i, _)| matches!(func.dfg.insts[i], InstructionData::Store { .. }))
            .unwrap_or(mems2.len());
        let load_after_store = mems2[first_st..]
            .iter()
            .any(|&(i, _)| matches!(func.dfg.insts[i], InstructionData::Load { .. }));
        if mixed || !early.is_empty() || load_after_store || streams.iter().any(|s| s.neg) {
            why!(fname; "for_param unsupported loop shape {:?}", info.h);
        }
        for fp in &for_params {
            if func.dfg.value_type(fp.param) != elem || !can_vec.contains(&fp.next) {
                why!(fname; "for_param not lane-wise {:?}", info.h);
            }
        }
        for fp in &for_params {
            can_vec.insert(fp.param);
        }
        run_can_vec(&mut can_vec, &mut masks, &mut splat_cache);
    }
    // Lane bools for `cnt += (pred as i64)` count-if reductions: masks,
    // 0/1 constants, and bitwise/select trees over them. `band v, 1` is a
    // bool for any `v` (both sides take bit 0). Mod-2 equivalence is what
    // counts: a 0/-1 mask lane reads the same as a 0/1 scalar after `&1`.
    let mut bools: FxHashSet<Value> = masks.clone();
    loop {
        let mut grew = false;
        for &i in &other {
            let rs = func.dfg.inst_results(i);
            if rs.len() != 1 {
                continue;
            }
            let rv = func.dfg.resolve_aliases(rs[0]);
            if bools.contains(&rv) {
                continue;
            }
            let ib = |a: Value| {
                let a = func.dfg.resolve_aliases(a);
                bools.contains(&a) || matches!(iconst(func, a), Some(0 | 1))
            };
            let ok = match func.dfg.insts[i] {
                InstructionData::Binary {
                    opcode: Opcode::Band | Opcode::Bor | Opcode::Bxor,
                    args,
                } => {
                    // `band x, 1` keeps only bit 0, so x is exempt from
                    // the 0/1 rule — but x still has to be emittable:
                    // emit_val lane-replicates or splats every operand, so
                    // an in-body value that is neither would miscompile
                    // (uniform lanes) or hit emit_scalar's in-body check.
                    args.iter().all(|&a| ib(a))
                        || (func.dfg.insts[i].opcode() == Opcode::Band
                            && args
                                .iter()
                                .any(|&a| iconst(func, func.dfg.resolve_aliases(a)) == Some(1))
                            && args.iter().all(|&a| {
                                let a = func.dfg.resolve_aliases(a);
                                ib(a)
                                    || can_vec.contains(&a)
                                    || (is_splat(func, &info, &kinds, &mut splat_cache, a)
                                        && splat_lane_ok(func, a, elem))
                            }))
                }
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } => {
                    // A bool (0/1) condition works too: `bitselect` on a
                    // {0,1} lane cond picks `x`'s low bit or `y` — mod-2
                    // identical to the scalar select over bool arms.
                    ib(args[0]) && args[1..].iter().all(|&a| ib(a))
                }
                InstructionData::Unary {
                    opcode: Opcode::Ireduce | Opcode::Uextend | Opcode::Sextend,
                    arg,
                } => ib(arg),
                _ => false,
            };
            if ok {
                bools.insert(rv);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    // Reductions: the accumulator is element-typed unless the delta widens
    // it (`acc += a[i] as u64` — a pairwise-widen chain reaches the acc lane
    // width), the op must have a vector form, and the delta must be
    // lane-replicable. Widening is limited to `iadd`: the other ops can't be
    // applied at a wider lane type without changing the result.
    let mut extra_vec: FxHashSet<Inst> = FxHashSet::default();
    for r in &mut reducs {
        let mut extra_ok: FxHashSet<Inst> = r.aux.iter().copied().collect();
        if let Some(cd) = &mut r.cond {
            let p = func.dfg.block_params(info.h)[r.idx];
            if !cond_mask(
                func,
                &info,
                &kinds,
                &can_vec,
                &bools,
                &mut splat_cache,
                elem,
                p,
                cd,
            ) {
                why!(fname; "cond reduc {:?}", info.h);
            }
            extra_ok.extend(cd.insts.iter().copied());
            extra_vec.extend(cd.insts.iter().copied());
        }
        if bitpack_on()
            && r.op == Opcode::Bor
            && !r.ordered
            && r.post_mask.is_none()
            && bitpack_delta(
                func,
                &info,
                &kinds,
                &cnt,
                &can_vec,
                &masks,
                &bools,
                elem,
                r,
                &extra_ok,
                cmp64,
            )
        {
            continue;
        }
        if r.aty != elem {
            if r.ordered {
                // Ordered lanes fold scalarly at `aty`; a widened delta
                // would need the acc chain at a different type.
                why!(fname; "ordered reduction at wrong lane type {:?}", info.h);
            }
            if !widen_delta(
                func,
                &info,
                &can_vec,
                &bools,
                &kinds,
                &mut splat_cache,
                elem,
                r,
                &extra_ok,
                x64,
            ) {
                why!(fname; "reduction type/op {} delta {}", info.h, func.dfg.display_inst(r.upd));
            }
            continue;
        }
        if !r.ordered && !vec_op_ok(r.op, elem) {
            why!(fname; "reduction type/op {:?}", info.h);
        }
        let d = func.dfg.resolve_aliases(r.delta);
        if !can_vec.contains(&d)
            && !(r.op == Opcode::Band
                && r.post_mask == Some(1)
                && crate::env_is("PLIRON_LOOPVEC_BAND1", "1")
                && masks.contains(&d))
        {
            why!(fname; "reduction delta {:?}", info.h);
        }
        if let Some(d2) = r.fma_rhs
            && !can_vec.contains(&func.dfg.resolve_aliases(d2))
        {
            why!(fname; "reduction fma rhs {:?}", info.h);
        }
    }
    // Early exits are only safe for pure search loops: a store would write
    // lanes past the hit and a reduction can't resume mid-sum.
    if !early.is_empty() && (!stores.is_empty() || !reducs.is_empty()) {
        why!(fname; "early exit needs no stores, no reducs {:?}", info.h);
    }
    for &(cv, _) in &early {
        let cv = func.dfg.resolve_aliases(cv);
        if !masks.contains(&cv) && !can_vec.contains(&cv) {
            why!(fname; "early cond not lane-wise {:?}", info.h);
        }
        // A data cond's nonzero-ness must survive the lane width.
        if !masks.contains(&cv)
            && func.dfg.value_type(cv).bits() > elem.bits()
            && !ubits(func, cv).is_some_and(|w| w <= elem.bits())
        {
            why!(fname; "early cond wider than lanes {:?}", info.h);
        }
        if eqchain_testable(func, cv) {
            why!(fname; "early cond is a cheap scalar bit test {:?}", info.h);
        }
        // A 64-bit `icmp` has no cheap SSE2 lowering — the unsigned/signed
        // 64-lane compare expands to ~10 insts of pcmpgtd/pshufd glue, far
        // costlier than the scalar `cmp; jcc` per lane it replaces. aarch64
        // (`cmhi.2d`) and sse4.2 (`pcmpgtq`) are fine — `cmp64` gates this.
        if !cmp64
            && let Some(ci) = func.dfg.value_def(cv).inst()
            && let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                args,
                ..
            } = func.dfg.insts[ci]
            && func.dfg.value_type(args[0]).bits() == 64
        {
            why!(fname; "early cond i64 icmp has no cheap SSE2 lowering {:?}", info.h);
        }
    }
    // Every stored value must be replicable or a splattable invariant.
    for &(s, _) in &stores {
        let InstructionData::Store { args, .. } = func.dfg.insts[s] else {
            unreachable!()
        };
        let mut v = func.dfg.resolve_aliases(args[0]);
        if mixed && let Some(x) = narrow_store_src(func, v) {
            v = x;
        }
        if !can_vec.contains(&v)
            && !(is_splat(func, &info, &kinds, &mut splat_cache, v)
                && func.dfg.value_type(func.dfg.resolve_aliases(v)) == elem)
        {
            why!(fname; "store value {}", func.dfg.display_inst(s));
        }
    }
    // Remaining `other` insts stay in the scalar epilogue — only side effects
    // (calls, traps, extra memory ops) make an iteration non-skippable. An
    // interior `brif` is dropped from the vector body — sound only when it
    // is the gate of a conditional reduction (its per-lane condition becomes
    // the update mask).
    for &i in &other {
        let op = func.dfg.insts[i].opcode();
        if op == Opcode::Brif {
            let InstructionData::Brif { arg, .. } = func.dfg.insts[i] else {
                unreachable!()
            };
            let c = func.dfg.resolve_aliases(arg);
            let gated = reducs.iter().any(|r| {
                r.cond
                    .as_ref()
                    .is_some_and(|cd| cd.cs.iter().any(|t| func.dfg.resolve_aliases(t.c) == c))
            });
            if !gated {
                why!(fname; "interior brif {}", func.dfg.display_inst(i));
            }
            continue;
        }
        if op.can_trap()
            || op.can_load()
            || op.can_store()
            || op.is_call()
            || op.other_side_effects()
        {
            why!(fname; "side effects {}", func.dfg.display_inst(i));
        }
        if func.dfg.inst_results(i).len() > 1 {
            why!(fname; "multi-result {}", func.dfg.display_inst(i));
        }
    }
    // Trip count in scalar iterations, plus its order/divisibility preds.
    let (iters, it_preds) = if let Some(ds) = streams.iter().find(|s| s.direct) {
        // The pointer iv steps one element of its own stream.
        let deb = ds.eb;
        let Some((len, ps)) = trips_ptr(&cnt, deb) else {
            why!(fname; "trips_ptr {:?} {} {:?} {}", info.h, cnt.stay, cnt.post_tested, cnt.on_next);
        };
        (Ins::Div(Box::new(len), Box::new(Ins::K(deb))), ps)
    } else if cnt.base.is_some() && cnt.step > 0 && (cnt.step & (cnt.step - 1)) == 0 {
        // `cparm`-dropped pointer IV: exit compares `base + iv` against
        // `bound`, where `iv` steps by `cnt.step` bytes per iteration.
        let Some((len, ps)) = trips_ptr(&cnt, cnt.step) else {
            why!(fname; "trips_ptr {:?} {} {:?} {}", info.h, cnt.stay, cnt.post_tested, cnt.on_next);
        };
        (Ins::Div(Box::new(len), Box::new(Ins::K(cnt.step))), ps)
    } else {
        let Some(t) = trips_idx(&cnt) else {
            why!(fname; "trips_idx {:?} {} {:?} {}", info.h, cnt.stay, cnt.post_tested, cnt.on_next);
        };
        t
    };
    // Wide vectors: `wc.vbits` may allow 256/512-bit lanes, but only
    // ops with real x64 wide lowerings qualify — anything else drops
    // this loop back to 128-bit lanes.
    let mut vb = wc.vbits.max(128);
    if vb == 512 && elem.bits() < 32 && !wc.avx512bw {
        // Byte/word ops at 512 need AVX512BW; dword/qword lanes don't.
        vb = 256;
    }
    if vb > 128 {
        let wide_bad_op = |op: Opcode| match op {
            // No wide lowering: widening forms beyond i16x16->i32x8
            // aren't representable in this CLIF, and mulhi lowers
            // through widening.
            Opcode::Smulhi
            | Opcode::Umulhi
            | Opcode::Uextend
            | Opcode::Sextend
            | Opcode::Ireduce
            | Opcode::Bswap
            | Opcode::Iabs
            | Opcode::Popcnt => true,
            // No byte multiply; no qword multiply before AVX512DQ.
            Opcode::Imul => elem.bits() < 16 || elem == types::I64,
            // No byte/word variable shifts in AVX2.
            Opcode::Ishl | Opcode::Ushr | Opcode::Sshr => elem.bits() < 32,
            Opcode::Fma => !wc.fma,
            _ => false,
        };
        let bad = info
            .body
            .iter()
            .flat_map(|&b| func.layout.block_insts(b))
            .any(|i| wide_bad_op(func.dfg.insts[i].opcode()))
            // Extending/narrowing load-store ops have no wide lowering.
            || mems.iter().any(|&i| {
                !matches!(func.dfg.insts[i].opcode(), Opcode::Load | Opcode::Store)
            })
            // i64 lanes: ymm min/max/mul are AVX512-only ops.
            || elem == types::I64
            // Early exits emit vany_true/vall_true — 128-bit only.
            || !early.is_empty()
            // Widening reductions emit uwiden/swiden pairs — 128-bit
            // only (wider forms aren't representable in CLIF).
            || reducs.iter().any(|r| r.widen.is_some() || r.bitpack.is_some())
            // Lane reversal lowers via `vswizzle`: dword lanes at 256,
            // qword lanes only at 512 (vpermq ymm is imm8-only under
            // AVX2); byte/word lanes aren't permutable at all.
            || streams.iter().any(|s| s.neg) && (ebytes < 4 || (ebytes == 8 && vb < 512))
            // Interleave shuffles and FOR shifts are `i8x16` shuffles.
            || !igroups.is_empty()
            || !for_params.is_empty();
        if bad {
            vb = 128;
        }
        // Unordered reductions halve 256-bit vectors to 128-bit via
        // `x86_vextract128` before the 128-bit `i8x16` shuffle tree; 512-bit
        // vectors have no 256-bit half extract in CLIF, so cap them at 256.
        if vb == 512 && reducs.iter().any(|r| !r.ordered) {
            vb = 256;
        }
    }
    // `PLIRON_VEC_REM`'s remainder loop: plain map/store loops only (a
    // search loop's short trips paid the extra dispatch: lol_html's
    // `data_state` +182k), and on aarch64 at half width, so 8..15-byte
    // trips reach vector code too and at most `vf/2 - 1` iterations stay
    // scalar (LLVM's epilogue loop runs on `d` registers).
    let band1_full = unroll == 1
        && crate::env_is("PLIRON_LOOPVEC_BAND1", "1")
        && !reducs.is_empty()
        && reducs.iter().all(|r| r.post_mask == Some(1))
        && early.is_empty();
    if unroll == 1 && wc.unroll != 1 {
        if !band1_full && (!early.is_empty() || !reducs.is_empty()) {
            why!(fname; "rem: early exit or reduction");
        }
        // Half width only for plain contiguous ascending streams: lane
        // reversal shuffles through a fixed `i8x16` (descending streams in
        // the sorts), gathers and extending accesses were never built for
        // 64-bit vectors.
        if !band1_full
            && !x64
            && for_params.is_empty()
            && elem.bits() <= 32
            && streams.iter().all(|s| !s.neg && s.stride == 1)
            && mems.iter().all(|&i| matches!(func.dfg.insts[i].opcode(), Opcode::Load | Opcode::Store))
        {
            vb = 64;
        }
    }
    // `PLIRON_VEC_EARLY_UNROLL=1|2` (default-off measurement/policy knob):
    // override the vector unroll factor for early-exit scan loops without
    // overloading `unroll == 1` (`PLIRON_VEC_REM`), so `vb` stays full width.
    // `PLIRON_VEC_EARLY_MIN_OPS=K` restricts the cap to predicates whose
    // replicated body-local ALU/compare expression has at least `K` ops,
    // keeping tiny 1-compare scans (e.g. `num-bigint`'s `sub2`) at `UNROLL`.
    let mut unroll = unroll;
    if !early.is_empty()
        && unroll > 1
        && let Some(eu) = crate::env_get("PLIRON_VEC_EARLY_UNROLL")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&k| (1..unroll).contains(&k))
    {
        let min_ops = crate::env_get("PLIRON_VEC_EARLY_MIN_OPS")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let apply = if min_ops == 0 {
            true
        } else {
            let mut seen: FxHashSet<Inst> = FxHashSet::default();
            let mut stack: Vec<Value> = early.iter().map(|&(cv, _)| func.dfg.resolve_aliases(cv)).collect();
            while let Some(v) = stack.pop() {
                let Some(i) = func.dfg.value_def(v).inst() else { continue };
                let Some(ib) = func.layout.inst_block(i) else { continue };
                if !la.is_in_loop(ib, lp) {
                    continue;
                }
                let op = func.dfg.insts[i].opcode();
                if matches!(op, Opcode::Load | Opcode::Uload8 | Opcode::Sload8 | Opcode::Uload16 | Opcode::Sload16 | Opcode::Uload32 | Opcode::Sload32 | Opcode::Iconst) {
                    continue;
                }
                if seen.insert(i) {
                    for &a in func.dfg.inst_args(i) {
                        stack.push(func.dfg.resolve_aliases(a));
                    }
                }
            }
            seen.len() >= min_ops
        };
        if apply {
            unroll = eu;
        }
    }
    // `PLIRON_X64_SSE2SHUF` (`DEFAULT_ON`, `=0` off): on x86-64 without SSSE3 the lane
    // reverse of a byte or word stream is nine (bytes) or three (words)
    // shuffles a vector, all on one port, so unrolling it buys code and no
    // speed: one vector a trip, as LLVM (num-bigint's `to_be_bytes` and
    // radix formatting reverse a byte buffer).
    if wc.sse2_only
        && unroll > 1
        && streams.iter().any(|s| s.neg && s.eb < 4)
        && crate::env_is("PLIRON_X64_SSE2SHUF", "1")
    {
        unroll = 1;
    }
    if wc.big_unroll2
        && unroll > 2
        && (!for_params.is_empty()
            || reducs.iter().any(|r| {
                matches!(r.widen, Some(Widen::Mul { .. }))
                    || (r.widen.is_some() && r.aty.bits() >= elem.bits() * 4)
            }))
    {
        unroll = 2;
    }
    let vf = vb / elem.bits();
    let Some(vt) = elem.by(vf) else {
        why!(fname; "vec ty");
    };
    for r in &reducs {
        if r.bitpack.is_some() {
            let max_u = (r.aty.bits() / vf) as usize;
            if max_u == 0 {
                why!(fname; "bitpack vf > aty bits");
            }
            if unroll > max_u {
                unroll = max_u;
            }
        }
    }
    for r in reducs.iter_mut() {
        r.vb = vb;
    }
    // `PLIRON_VEC_GATHER_COST=1`: reject loops combining strided lane-gather
    // stream(s) (`splat` + `(vf-1)` `insertlane` per vector) with ordered
    // scalar-fold reduction(s) (`vf` `extractlane` + `vf` serial scalar ops)
    // when lane-crossing overhead meets or exceeds the ops saved by
    // vectorization (e.g. `i-j-k` matmul `s += a[i*N+k] * b[k*N+j]`:
    // 8 lane-crossing ops vs 6 saved ops per 4 lanes -> slower + 5.5x larger).
    if gather_cost_on() {
        let n_gather = streams
            .iter()
            .enumerate()
            .filter(|&(si, s)| s.stride > 1 && ig_of[si].is_none())
            .count();
        let n_ord = reducs.iter().filter(|r| r.ordered && !r.last).count();
        if n_gather > 0 && n_ord > 0 {
            let n_contig = mems2
                .iter()
                .filter(|&&(_, si)| streams[si].stride == 1 || ig_of[si].is_some())
                .count();
            let n_vec_alu = other
                .iter()
                .filter(|&&i| {
                    let op = func.dfg.insts[i].opcode();
                    !matches!(
                        op,
                        Opcode::Iconst
                            | Opcode::F32const
                            | Opcode::F64const
                            | Opcode::Brif
                    ) && !reducs.iter().any(|r| r.ordered && r.upd == i)
                        && func
                            .dfg
                            .inst_results(i)
                            .first()
                            .is_some_and(|&v| can_vec.contains(&func.dfg.resolve_aliases(v)))
                })
                .count();
            let overhead = (n_gather + n_ord) * vf as usize;
            let saved = (vf as usize - 1) * (n_contig + n_vec_alu);
            if overhead >= saved {
                why!(fname; "gather+ordered overhead {overhead} >= saved {saved}");
            }
        }
    }
    // A provably-short strided trip count (< one vector group) would
    // emit a versioned vector clone that can never execute — keep the
    // scalar form alone in that case.
    if streams.iter().any(|s| s.stride > 1)
        && let Some(t) = ins_eval(func, &iters)
        && t >= 0
        && t < i64::from(vf) * unroll as i64
    {
        why!(fname; "gather trip {t} below one vector group");
    }
    // A runtime trip count a dominating guard caps below one vector group
    // (`len <u 9` before an inline-array slice loop) never reaches the
    // vector body: skip the clone, its dispatch and the remainder loop.
    if let Some(m) = crate::loopidiom::count_trip_max(func, cfg, dt, info.h, &cnt)
        && m < u64::from(vf) * unroll as u64
    {
        // `PLIRON_VEC_SHORTUNROLL=1` (opt-in): a trip that holds at least
        // one vector takes a smaller unroll (the largest power of two that
        // fits) instead of staying scalar: png's `chunks_exact(32)` filters
        // run a 32-trip `u8` loop per chunk, two 16-byte vectors.
        // Only a constant trip: a short runtime trip (a name under 32
        // bytes) pays the dispatch for nothing.
        let t = if triplin_cfg_on() {
            crate::loopidiom::ins_eval_lin_cfg(func, cfg, &iters)
        } else {
            trip_eval(func, &iters)
        }
        .filter(|&t| t >= 0)
        .map_or(0, |t| t as u64);
        let k = t.min(m.saturating_sub(1)) / u64::from(vf);
        if shortunroll_on() && k >= 1 && streams.iter().all(|s| s.stride <= 1) {
            let c = (k as usize).min(unroll);
            unroll = 1usize << (usize::BITS - 1 - c.leading_zeros());
        } else {
            why!(fname; "trip <= {m} below one vector group");
        }
    }
    let mut preds: Vec<VPred> = extra
        .into_iter()
        .chain(it_preds)
        .map(|p| match p {
            Pred::Cmp(cc, a, b) => VPred::Cmp(cc, a, b),
            Pred::Aligned(a, s) => VPred::Aligned(a, s),
            Pred::Disjoint => unreachable!(),
        })
        .collect();
    // The post-tested epilogue jumps straight into the body: it needs ≥1
    // remaining iteration (`nm = (iters-1) & -V` requires `iters ≥ 1`).
    if cnt.post_tested {
        preds.push(VPred::Cmp(
            IntCC::UnsignedGreaterThanOrEqual,
            iters.clone(),
            Ins::K(1),
        ));
    }
    for (a, b) in pairs {
        preds.push(VPred::Pair(
            streams[a].base.clone(),
            streams[a].neg,
            streams[a].stride * streams[a].eb,
            streams[b].base.clone(),
            streams[b].neg,
            streams[b].stride * streams[b].eb,
        ));
    }
    let Some(iv_idx) = func
        .dfg
        .block_params(info.h)
        .iter()
        .position(|&p| p == cnt.iv)
    else {
        why!(fname; "iv not a header param {:?}", info.h);
    };
    let has_rev = streams.iter().any(|s| s.neg);
    let rev_imm = None;
    // The epilogue can clone `xb` for the `rem == 0` exit-skip when `xb`
    // is arg-free and every in-body value it reads is a header param
    // (last-iteration value = epi - step) or a backedge arg (post-loop
    // value = epi); in-body defs can't be reconstructed at the resume
    // point. `vx` also inherits `xb`'s outgoing edges, so every value used
    // in `xb`'s forward cone must still dominate its use on the new path:
    // either its def dominates the loop entry (and therefore `vx`), or no
    // `xb`-successor can reach the use without passing the def first.
    let exit_bare = if !for_params.is_empty() && cnt.post_tested {
        None
    } else {
        let xb = edge_dest(func, exit);
        let mut latch_args: FxHashSet<Value> = FxHashSet::default();
        for &e in &info.latches {
            latch_args.extend(
                edge_args(func, e)
                    .iter()
                    .map(|&v| func.dfg.resolve_aliases(v)),
            );
        }
        let ok_arg = |a: Value, entry_blk: Block| {
            let a = func.dfg.resolve_aliases(a);
            match func.dfg.value_def(a) {
                ValueDef::Param(b, j) if b == info.h => !matches!(kinds[j], Param::Other),
                ValueDef::Param(b, _) => {
                    !info.body.contains(&b) && dt.block_dominates(b, entry_blk)
                }
                ValueDef::Result(di, _) => {
                    let Some(db) = func.layout.inst_block(di) else {
                        return false;
                    };
                    if info.body.contains(&db) {
                        latch_args.contains(&a)
                            || (bodyconst_on() && is_pure_const_def(func, a))
                    } else {
                        (db == xb && crate::env_is("PLIRON_LOOPVEC_BAND1", "1"))
                            || dt.block_dominates(db, entry_blk)
                    }
                }
                ValueDef::Union(..) => false,
            }
        };
        let ok = (|| {
            let entry_blk = func.layout.inst_block(info.entry.inst)?;
            if !func.dfg.block_params(xb).is_empty() {
                return None;
            }
            let args_ok = |b: Block| {
                func.layout.block_insts(b).all(|i| {
                    func.dfg.inst_args(i).iter().all(|&a| ok_arg(a, entry_blk))
                        && func.dfg.insts[i]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                            .iter()
                            .all(|bc| {
                                bc.args(&func.dfg.value_lists).all(|ba| match ba {
                                    BlockArg::Value(v) => ok_arg(v, entry_blk),
                                    _ => false,
                                })
                            })
                })
            };
            if !args_ok(xb) {
                return None;
            }
            // Forward cone past `xb`: blocks the clone's terminator edges
            // reach. `ok_arg` substitutes only inside `xb` — deeper uses
            // keep their original value, so its def must dominate the
            // entry, or block every successor→use path that skips it.
            let succs: Vec<Block> = func.layout.last_inst(xb).map_or(Vec::new(), |t| {
                func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .map(|bc| bc.block(&func.dfg.value_lists))
                    .collect()
            });
            let mut stack = succs.clone();
            let mut seen: FxHashSet<Block> = FxHashSet::default();
            while let Some(t) = stack.pop() {
                if t == xb || !seen.insert(t) {
                    continue;
                }
                for i in func.layout.block_insts(t) {
                    for &a in func.dfg.inst_args(i) {
                        let Some(db) = def_block(func, a) else {
                            return None;
                        };
                        if db == t || dt.block_dominates(db, entry_blk) {
                            continue;
                        }
                        if succs.iter().any(|&s| reaches_avoiding(func, s, t, db)) {
                            return None;
                        }
                    }
                    for bc in func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    {
                        for ba in bc.args(&func.dfg.value_lists) {
                            let BlockArg::Value(v) = ba else {
                                // `TryCallRet` / `TryCallExn` are produced by `i` in `t`,
                                // not external SSA values whose dominance could break.
                                if xlcssa_on() {
                                    continue;
                                }
                                return None;
                            };
                            let v = func.dfg.resolve_aliases(v);
                            let Some(db) = def_block(func, v) else {
                                return None;
                            };
                            if db == t || dt.block_dominates(db, entry_blk) {
                                continue;
                            }
                            if succs.iter().any(|&s| reaches_avoiding(func, s, t, db)) {
                                return None;
                            }
                        }
                    }
                }
                let Some(t2) = func.layout.last_inst(t) else {
                    continue;
                };
                for bc in func.dfg.insts[t2]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    stack.push(bc.block(&func.dfg.value_lists));
                }
            }
            Some(xb)
        })();
        ok
    };
    // Carried vector affines (`PLIRON_VECIV`): an iv-stream lane value
    // `coeff*iv + off` (|coeff| = 1) would otherwise recompute
    // `splat(iv+g) + iota` then a vector `iadd`/`isub` per group — LLVM
    // keeps such recurrences as a vector register stepped once per
    // iteration. Collect `can_vec` members affine in the iv (the iv
    // itself qualifies, replacing the per-group splat+iota seed).
    let mut iv_affines: Vec<IvAff> = Vec::new();
    if iv_stream
        && func.dfg.value_type(cnt.iv) == elem
        && pliron_cfg::pass_enabled("PLIRON_VECIV")
    {
        for &rv in &can_vec {
            if func.dfg.value_type(rv) != elem {
                continue;
            }
            let Some((c, off)) = affine(func, &info, &kinds, &cnt, rv, 0) else {
                continue;
            };
            if c != 1 && c != -1 {
                continue;
            }
            iv_affines.push(IvAff {
                res: rv,
                coeff: c,
                off,
            });
        }
    }
    Some(Plan {
        unroll,
        entry: info.entry,
        h: info.h,
        body: info.body.iter().copied().collect(),
        entry_args: info.entry_args,
        iv_idx,
        iv: cnt.iv,
        iv_ty: func.dfg.value_type(cnt.iv),
        iv0: cnt.iv0,
        step: cnt.step,
        reducs,
        for_params,
        iters,
        post_tested: cnt.post_tested,
        preds,
        kinds,
        alias: if lagged.is_empty() {
            VMap::default()
        } else {
            ps.clone()
        },
        lagged,
        elem,
        vt,
        vf: i64::from(vf),
        mems: mems2,
        loads,
        streams,
        can_vec,
        masks,
        bools,
        extra_vec,
        early,
        rev_imm,
        has_rev,
        iv_stream,
        iv_affines,
        exit_bare,
        exit_edge: exit,
        vrange: pliron_cfg::pass_enabled("PLIRON_VRANGE"),
        mixed,
        igroups,
        ig_of,
        keep_last,
        icache: Default::default(),
        lanemap: Default::default(),
    })
}

/// `e` with the counted iv's `Val` replaced by `w`.
fn subst(e: &Ins, iv: Value, w: Value) -> Ins {
    match e {
        Ins::Val(v) => Ins::Val(if *v == iv { w } else { *v }),
        Ins::K(k) => Ins::K(*k),
        Ins::Add(a, b) => Ins::Add(Box::new(subst(a, iv, w)), Box::new(subst(b, iv, w))),
        Ins::Sub(a, b) => Ins::Sub(Box::new(subst(a, iv, w)), Box::new(subst(b, iv, w))),
        Ins::SatSub(a, b) => Ins::SatSub(Box::new(subst(a, iv, w)), Box::new(subst(b, iv, w))),
        Ins::Mul(a, b) => Ins::Mul(Box::new(subst(a, iv, w)), Box::new(subst(b, iv, w))),
        Ins::And(a, b) => Ins::And(Box::new(subst(a, iv, w)), Box::new(subst(b, iv, w))),
        Ins::Div(a, b) => Ins::Div(Box::new(subst(a, iv, w)), Box::new(subst(b, iv, w))),
        // `loopidiom`-only leaf; `subst` never sees one, clone anyway.
        Ins::Load(v, o, t, f) => Ins::Load(*v, *o, *t, *f),
    }
}

/// Emit `v` as a scalar usable inside `vb`: Inv params resolve to their entry
/// argument, loop-local constants and pure invariants are re-materialized by
/// cloning the inst with remapped operands, outside values are used directly
/// (they dominate `vb`). Anything else is a bug in `plan`.
fn emit_scalar(
    pos: &mut FuncCursor,
    p: &Plan,
    memo: &mut FxHashMap<Value, Value>,
    v: Value,
    depth: usize,
) -> Value {
    let v = pos.func.dfg.resolve_aliases(v);
    if let Some(&s) = memo.get(&v) {
        return s;
    }
    if depth > 32 {
        panic!("emit_scalar cycle");
    }
    let out = match pos.func.dfg.value_def(v) {
        ValueDef::Param(b, j) if b == p.h => match p.kinds[j] {
            Param::Inv => p.entry_args[j],
            _ => unreachable!("non-invariant param used as scalar"),
        },
        // Invariant inst defined inside the loop: clone into vb.
        ValueDef::Result(i, _)
            if pos
                .func
                .layout
                .inst_block(i)
                .is_some_and(|b| p.body.contains(&b)) =>
        {
            let op = pos.func.dfg.insts[i].opcode();
            if op.can_trap()
                || op.can_load()
                || op.can_store()
                || op.is_call()
                || op.is_terminator()
                || op.other_side_effects()
            {
                unreachable!("side-effecting inst used as scalar invariant")
            }
            let ni = pos.func.dfg.clone_inst(i);
            // `-g`: the copy is the same source operation.
            pos.func.set_srcloc(ni, pos.func.srcloc(i));
            let args: Vec<Value> = pos.func.dfg.inst_args(ni).to_vec();
            let vals: Vec<Value> = args
                .into_iter()
                .map(|a| emit_scalar(pos, p, memo, a, depth + 1))
                .collect();
            pos.func.dfg.overwrite_inst_values(ni, vals.into_iter());
            pos.insert_inst(ni);
            pos.func.dfg.first_result(ni)
        }
        _ => v,
    };
    memo.insert(v, out);
    out
}

/// `entry + iters*s` at `entry`'s width — a `Step` header param
/// advances `s` per scalar iteration in its own type, which needn't be
/// `iv_ty` (an i64 element IV can share the header with an i32 stepped
/// param). `iters` is a non-negative count exact in `iv_ty`; reduce or
/// extend it into the param's width and multiply there — mod-2^n
/// arithmetic commutes with both.
fn step_resume(
    pos: &mut FuncCursor,
    iv_ty: Type,
    entry: Value,
    iters: Value,
    s: i64,
) -> Value {
    let ty = pos.func.dfg.value_type(entry);
    let it = match ty.bits().cmp(&iv_ty.bits()) {
        std::cmp::Ordering::Less => pos.ins().ireduce(ty, iters),
        std::cmp::Ordering::Greater => pos.ins().uextend(ty, iters),
        std::cmp::Ordering::Equal => iters,
    };
    let sk = if ty.bits() <= 64 {
        pos.ins().iconst(ty, s)
    } else {
        let lo = pos.ins().iconst(types::I64, s);
        let hi = pos.ins().iconst(types::I64, s >> 63);
        pos.ins().iconcat(lo, hi)
    };
    let m = pos.ins().imul(it, sk);
    pos.ins().iadd(entry, m)
}

/// Emit `v` at the epilogue with each header param bound to its
/// one-iteration-back value (`epi - s` for `Step`, `entry` for `Inv`):
/// the deferred `bv(p(nm-1))` a lagged param's latch would have fed.
/// `bv` can't mention lagged params (`upgrade_lagged` skips such feeds),
/// so `epi` entries under construction here are never consulted for them.
fn emit_deferred(
    pos: &mut FuncCursor,
    p: &Plan,
    epi: &[Value],
    memo: &mut FxHashMap<Value, Value>,
    v: Value,
    depth: usize,
) -> Value {
    let v = pos.func.dfg.resolve_aliases(v);
    if let Some(&s) = memo.get(&v) {
        return s;
    }
    if depth > 32 {
        panic!("emit_deferred cycle");
    }
    let out = match pos.func.dfg.value_def(v) {
        ValueDef::Param(b, j) if b == p.h => match p.kinds[j] {
            Param::Step(s) => pos.ins().iadd_imm_s(epi[j], -s),
            Param::Inv => p.entry_args[j],
            Param::Other => unreachable!("non-linear param in lagged feed"),
        },
        // An interior param `bv` routed through: use the proots alias the
        // coeff walk used (a value all its in-edges agree on).
        ValueDef::Param(b, _) if p.body.contains(&b) => match p.alias.get(&v) {
            Some(&a) => emit_deferred(pos, p, epi, memo, a, depth + 1),
            None => unreachable!("unresolved interior param in lagged feed"),
        },
        // In-body insts are cloned into `ve` like `emit_scalar` — `bv` is
        // an affine tree over rematable ops (consts, `*K`, `+`).
        ValueDef::Result(i, _)
            if pos
                .func
                .layout
                .inst_block(i)
                .is_some_and(|b| p.body.contains(&b)) =>
        {
            let op = pos.func.dfg.insts[i].opcode();
            if op.can_trap()
                || op.can_load()
                || op.can_store()
                || op.is_call()
                || op.is_terminator()
                || op.other_side_effects()
            {
                unreachable!("side-effecting inst in lagged feed")
            }
            let ni = pos.func.dfg.clone_inst(i);
            // `-g`: the copy is the same source operation.
            pos.func.set_srcloc(ni, pos.func.srcloc(i));
            let args: Vec<Value> = pos.func.dfg.inst_args(ni).to_vec();
            let vals: Vec<Value> = args
                .into_iter()
                .map(|a| emit_deferred(pos, p, epi, memo, a, depth + 1))
                .collect();
            pos.func.dfg.overwrite_inst_values(ni, vals.into_iter());
            pos.insert_inst(ni);
            pos.func.dfg.first_result(ni)
        }
        _ => v,
    };
    memo.insert(v, out);
    out
}

/// Emit stream `j`'s vector load at `(base, off)`: a contiguous `load.vt`
/// for unit/descending streams, or `vf` scalar `load.elem`s `stride`e`
/// bytes apart joined by `insertlane` for a lane-gather stream (LLVM's
/// `movd`+`pinsrd` column idiom — x64 sinks each scalar load into the
/// `vpinsr*` operand, so a lane costs ~1 fused inst after the splat).
/// A `vt` vector whose lane `k` is lane `lanes[k].1` of `lanes[k].0`: one
/// two-input `shuffle` per source past the first (an identity is free).
fn build_lanes(pos: &mut FuncCursor, vt: Type, lanes: &[(Value, u8)]) -> Value {
    let (s0, _) = lanes[0];
    if lanes.iter().enumerate().all(|(k, &(v, l))| v == s0 && usize::from(l) == k) {
        return s0;
    }
    let eb = (vt.lane_bits() / 8) as usize;
    let le = MemFlagsData::new().with_endianness(Endianness::Little);
    let mut srcs: Vec<Value> = Vec::new();
    for &(v, _) in lanes {
        if !srcs.contains(&v) {
            srcs.push(v);
        }
    }
    let b8 = |pos: &mut FuncCursor, v: Value| {
        if vt == types::I8X16 { v } else { pos.ins().bitcast(types::I8X16, le, v) }
    };
    fn mask(
        pos: &mut FuncCursor,
        lanes: &[(Value, u8)],
        eb: usize,
        pick: &dyn Fn(usize, Value, u8) -> Option<u8>,
    ) -> Immediate {
        let mut m = vec![0u8; 16];
        for (k, &(v, l)) in lanes.iter().enumerate() {
            if let Some(base) = pick(k, v, l) {
                for b in 0..eb {
                    m[k * eb + b] = base + b as u8;
                }
            }
        }
        pos.func.dfg.immediates.push(ConstantData::from(m.as_slice()))
    }
    let first = srcs[0];
    let second = srcs.get(1).copied();
    let m0 = mask(pos, lanes, eb, &|_, v, l| {
        if v == first {
            Some(l * eb as u8)
        } else if Some(v) == second {
            Some(16 + l * eb as u8)
        } else {
            None
        }
    });
    let a = b8(pos, first);
    let b = match second {
        Some(v) => b8(pos, v),
        None => a,
    };
    let mut acc = pos.ins().shuffle(a, b, m0);
    for &src in srcs.iter().skip(2) {
        let done: Vec<bool> = lanes
            .iter()
            .map(|&(v, _)| srcs.iter().take_while(|&&x| x != src).any(|&x| x == v))
            .collect();
        let mk = mask(pos, lanes, eb, &|k, v, l| {
            if v == src {
                Some(16 + l * eb as u8)
            } else if done[k] {
                Some((k * eb) as u8)
            } else {
                None
            }
        });
        let sb = b8(pos, src);
        acc = pos.ins().shuffle(acc, sb, mk);
    }
    if vt == types::I8X16 { acc } else { pos.ins().bitcast(vt, le, acc) }
}

fn emit_vload(
    pos: &mut FuncCursor,
    p: &Plan,
    j: usize,
    addrs: &[(Value, i64)],
    raw: bool,
) -> Value {
    let s = &p.streams[j];
    let (a, off) = addrs[j];
    let flags = MemFlagsData::new().with_notrap();
    if let Some((gi, f)) = p.ig_of[j] {
        // Interleave group: `S` contiguous vectors from field 0's address
        // (shared by the group's members), field `f` of lane `k` is
        // element `k*S + f` of them.
        let _ = f;
        let sx = p.igroups[gi].s;
        // Field 0's own carried pointer: every member strength-reduced a
        // pointer of its own.
        let j0 = p.igroups[gi].fields[0].0;
        let (a, off) = addrs[j0];
        let key = (gi, a, off);
        let wide = p.icache.borrow().get(&key).cloned();
        let wide = match wide {
            Some(w) => w,
            None => {
                let w: Vec<Value> = (0..sx)
                    .map(|m| pos.ins().load(p.vt, flags, a, (off + m * 16) as i32))
                    .collect();
                p.icache.borrow_mut().insert(key, w.clone());
                w
            }
        };
        let lanes: Vec<(Value, u8)> = (0..p.vf)
            .map(|k| {
                let e = k * sx + f;
                (wide[(e / p.vf) as usize], (e % p.vf) as u8)
            })
            .collect();
        let v = build_lanes(pos, p.vt, &lanes);
        p.lanemap.borrow_mut().insert(v, lanes);
        return v;
    }
    if s.stride == 1 && s.eb < i64::from(p.elem.bytes()) {
        // `PLIRON_VEC_NARROWLD`: `vf` lanes of `eb` bytes as one scalar
        // load into lane 0, then widened (low halves) up to the lane width.
        let bytes = s.eb * p.vf;
        let lty = Type::int((bytes * 8) as u16).expect("narrow load width");
        let x = pos.ins().load(lty, flags, a, off as i32);
        let wide = lty.by((128 / lty.bits()) as u32).unwrap();
        let v = pos.ins().scalar_to_vector(wide, x);
        let le = MemFlagsData::new().with_endianness(Endianness::Little);
        let nt = Type::int((s.eb * 8) as u16).unwrap().by((16 / s.eb) as u32).unwrap();
        let mut v = pos.ins().bitcast(nt, le, v);
        while pos.func.dfg.value_type(v).lane_bits() < p.elem.bits() {
            v = if s.sext { pos.ins().swiden_low(v) } else { pos.ins().uwiden_low(v) };
        }
        // Integer lanes of the lane width; a float `elem` never loads narrow
        // (narrow loads are integer extending loads).
        return v;
    }
    if s.stride == 1 {
        let v = pos.ins().load(p.vt, flags, a, off as i32);
        return if s.neg && !raw {
            vreverse(pos, p, v)
        } else {
            v
        };
    }
    let lane_bytes = s.stride * i64::from(p.elem.bytes());
    let mut v = None;
    for l in 0..p.vf {
        let sv = pos
            .ins()
            .load(p.elem, flags, a, (off + l * lane_bytes) as i32);
        v = Some(match v {
            None => pos.ins().splat(p.vt, sv),
            Some(v) => pos.ins().insertlane(v, sv, l as u8),
        });
    }
    v.unwrap()
}

/// `select(c, sat, sum)` as a saturating lane op: returns `(op, a, b)`
/// with `sum = a + b` for `uadd_sat` or `a - b` for `usub_sat` — the
/// MIR-expanded forms `select(sum <u a, -1, sum)` and
/// `select(a <u b, 0, a-b)`. Only i8/i16 lanes have native sat ops, so
/// the caller gates on `elem.bits() <= 16`.
fn sat_idiom(func: &Function, p: &Plan, args: [Value; 3]) -> Option<(Opcode, Value, Value)> {
    if p.elem.bits() > 16 || func.dfg.value_type(args[1]) != p.elem {
        return None;
    }
    let r = func.dfg.resolve_aliases(args[0]);
    let ValueDef::Result(ci, _) = func.dfg.value_def(r) else {
        return None;
    };
    let InstructionData::IntCompare {
        cond, args: [cx, cy], ..
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    let (cx, cy) = (
        func.dfg.resolve_aliases(cx),
        func.dfg.resolve_aliases(cy),
    );
    let k = iconst(func, args[1]);
    let s = func.dfg.resolve_aliases(args[2]);
    let ValueDef::Result(si, _) = func.dfg.value_def(s) else {
        return None;
    };
    let InstructionData::Binary {
        opcode: sop,
        args: [a, b],
    } = func.dfg.insts[si]
    else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    match sop {
        Opcode::Iadd => {
            // `sum <u a` (or `a >u sum`) detects the unsigned wrap.
            let wrapped = (cond == IntCC::UnsignedLessThan && cx == s && (cy == a || cy == b))
                || (cond == IntCC::UnsignedGreaterThan && cy == s && (cx == a || cx == b));
            let sat = k.is_some_and(|k| {
                k == -1 || (p.elem.bits() < 64 && (k as u64) & ((1u64 << p.elem.bits()) - 1)
                    == (1u64 << p.elem.bits()) - 1)
            });
            (wrapped && sat).then_some((Opcode::UaddSat, a, b))
        }
        Opcode::Isub => {
            // `a <u b` picks the clamp arm of `a - b`.
            let underflow = (cond == IntCC::UnsignedLessThan && cx == a && cy == b)
                || (cond == IntCC::UnsignedGreaterThan && cx == b && cy == a);
            (underflow && k == Some(0)).then_some((Opcode::UsubSat, a, b))
        }
        _ => None,
    }
}

/// `band`'s operands as a closed-range keep mask `(x >= lo) & (x <= hi)`
/// in any `ule`/`uge`/`sle`/`sge` spelling — `RangeInclusive::contains`
/// in a `filter().count()`. Emitted naively each compare lowers alone on
/// SSE2: a sign-flip const materialization, `pcmpgt`, and a `pcmpeqd` +
/// `pxor` complement *per compare*, plus the `pand` join (~12 insts).
/// The strict-out-of-range form `~((x < lo) | (x > hi))` shares `x`'s
/// sign flip across both compares (one `pxor`), hoists the bounds'
/// flips (they're invariant splats), and needs one complement total —
/// LLVM's exact shape for this kernel. A `band(cmp, 1)` bool-mask
/// wrapper on either term is seen through; the rewritten mask then
/// takes a trailing `& 1` to preserve 0/1 lanes.
/// One `band` term of a closed-range keep mask to its out-of-range
/// readings: `ule(b,x)` keeps `x >= b` so `ult(x,b)` is out; `ule(x,b)`
/// keeps `x <= b` so `ugt(x,b)` is out — and the `uge`/`sle`/`sge`
/// spellings likewise. Both operand positions yield readings; the
/// caller keeps the pair sharing one `x`. A `band(cmp, 1)` bool
/// normalization wrapper is seen through and flags `n01` — the
/// rewritten mask must then re-apply `& 1` for 0/1 lanes.
fn range_term(
    func: &Function,
    v: Value,
    outs: &mut Vec<(Value, Value, IntCC)>,
    n01: &mut bool,
) {
    use IntCC::*;
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return;
    };
    let (cond, x, y) = match func.dfg.insts[i] {
        InstructionData::IntCompare { cond, args, .. } => (
            cond,
            func.dfg.resolve_aliases(args[0]),
            func.dfg.resolve_aliases(args[1]),
        ),
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => {
            let (a, b) = (
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
            );
            let c = if iconst(func, a) == Some(1) {
                b
            } else if iconst(func, b) == Some(1) {
                a
            } else {
                return;
            };
            *n01 = true;
            return range_term(func, c, outs, n01);
        }
        _ => return,
    };
    let (lt, gt, le, ge) = match cond {
        UnsignedLessThanOrEqual | UnsignedGreaterThanOrEqual => (
            UnsignedLessThan,
            UnsignedGreaterThan,
            UnsignedLessThanOrEqual,
            UnsignedGreaterThanOrEqual,
        ),
        SignedLessThanOrEqual | SignedGreaterThanOrEqual => (
            SignedLessThan,
            SignedGreaterThan,
            SignedLessThanOrEqual,
            SignedGreaterThanOrEqual,
        ),
        _ => return,
    };
    if cond == le {
        outs.push((y, x, lt));
        outs.push((x, y, gt));
    } else if cond == ge {
        outs.push((x, y, lt));
        outs.push((y, x, gt));
    }
}

fn range_pair(
    pos: &mut FuncCursor,
    p: &Plan,
    vmap: &mut FxHashMap<Value, Value>,
    splats: &mut FxHashMap<Value, Value>,
    smemo: &mut FxHashMap<Value, Value>,
    addrs: &[(Value, i64)],
    a0: Value,
    a1: Value,
    depth: usize,
    keep01: bool,
) -> Option<Value> {
    use IntCC::*;
    let mut o0 = Vec::new();
    let mut o1 = Vec::new();
    let mut n01 = false;
    range_term(pos.func, a0, &mut o0, &mut n01);
    range_term(pos.func, a1, &mut o1, &mut n01);
    // One `ult`/`slt` out-term and one `ugt`/`sgt`, same `x`, same
    // signedness — that's `x ∈ [lo, hi]` (closed).
    let ltish = |c: IntCC| matches!(c, UnsignedLessThan | SignedLessThan);
    let ucc = |c: IntCC| matches!(c, UnsignedLessThan | UnsignedGreaterThan);
    let (x, lo, hi, unsigned) = o0
        .iter()
        .flat_map(|&t0| {
            o1.iter().filter_map(move |&t1| {
                let ((x0, _, c0), (x1, _, c1)) = (t0, t1);
                (x0 == x1 && ltish(c0) != ltish(c1) && ucc(c0) == ucc(c1)).then(|| {
                    let ((x, lo, _), (_, hi, _)) = if ltish(c0) { (t0, t1) } else { (t1, t0) };
                    (x, lo, hi, ucc(c0))
                })
            })
        })
        .next()?;
    let xv = emit_val(pos, p, vmap, splats, smemo, addrs, x, depth + 1);
    let lov = emit_val(pos, p, vmap, splats, smemo, addrs, lo, depth + 1);
    let hiv = emit_val(pos, p, vmap, splats, smemo, addrs, hi, depth + 1);
    let vt = pos.func.dfg.value_type(xv);
    if !vt.is_vector()
        || pos.func.dfg.value_type(lov) != vt
        || pos.func.dfg.value_type(hiv) != vt
    {
        return None;
    }
    let (lt, gt, xv, lov, hiv) = if unsigned {
        // `x <u b` ≡ `(x^S) <s (b^S)` — the bounds' bxors are
        // invariant and hoist; `x`'s flip is shared by both compares.
        let lane = vt.lane_type();
        let sb = pos.ins().iconst(lane, -1i64 << (lane.bits() - 1));
        let sv = pos.ins().splat(vt, sb);
        (
            SignedLessThan,
            SignedGreaterThan,
            pos.ins().bxor(xv, sv),
            pos.ins().bxor(lov, sv),
            pos.ins().bxor(hiv, sv),
        )
    } else {
        (SignedLessThan, SignedGreaterThan, xv, lov, hiv)
    };
    let f1 = pos.ins().icmp(lt, xv, lov);
    let f2 = pos.ins().icmp(gt, xv, hiv);
    let o = pos.ins().bor(f1, f2);
    let m = pos.ins().bnot(o);
    Some(if n01 && keep01 {
        // A `band(cmp, 1)` term was seen through: `band(band(i,1), j)`
        // = `i & j & 1`, so the 0/-1 rewritten mask takes `& 1`.
        // (`select`-intercepted calls pass `keep01: false` — a truth-
        // tested `band(i,1)` term is the bare predicate there.)
        let one = pos.ins().iconst(vt.lane_type(), 1);
        let ones = pos.ins().splat(vt, one);
        pos.ins().band(m, ones)
    } else {
        m
    })
}

/// Emit `v`'s vector value in `vb`, recursively materializing producers:
/// loop-local insts become lane-wise ops; invariants/constants are splatted.
fn emit_val(
    pos: &mut FuncCursor,
    p: &Plan,
    vmap: &mut FxHashMap<Value, Value>,
    splats: &mut FxHashMap<Value, Value>,
    smemo: &mut FxHashMap<Value, Value>,
    addrs: &[(Value, i64)],
    v: Value,
    depth: usize,
) -> Value {
    let v = pos.func.dfg.resolve_aliases(v);
    if let Some(&vv) = vmap.get(&v) {
        return vv;
    }
    if depth > 64 {
        panic!("loopvec emit cycle");
    }
    let vt = match pos.func.dfg.value_type(v) {
        // A mixed loop's lanes have one width and several types.
        t if p.mixed && !t.is_vector() && t.bits() == p.elem.bits() => t.by(p.vf as u32).unwrap(),
        _ => p.vt,
    };
    // Not lane-replicable: an invariant or constant operand — splat it.
    let extra = matches!(
        pos.func.dfg.value_def(v),
        ValueDef::Result(i, _) if p.extra_vec.contains(&i)
    );
    if !p.can_vec.contains(&v) && !p.masks.contains(&v) && !p.bools.contains(&v) && !extra {
        if let Some(&s) = splats.get(&v) {
            return s;
        }
        let lane = vt.lane_type();
        // A constant operand splats to a `vconst` directly (the egraph would
        // fold `splat(iconst)` to one anyway): crucially, `uwiden_*(vconst)`
        // has no simplify rule, so the widen node survives to the lowering
        // patterns that match `imul(uwiden_*, uwiden_*)` for `umull`/`umlal`.
        let kv = match pos.func.dfg.value_def(v) {
            ValueDef::Result(i, _) => match pos.func.dfg.insts[i] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            },
            _ => None,
        };
        if let Some(k) = kv {
            let m = if lane.bits() >= 64 {
                u64::MAX
            } else {
                (1u64 << lane.bits()) - 1
            };
            let k = (k as u64) & m;
            let lb = lane.bytes() as usize;
            let mut bytes = Vec::with_capacity(vt.bytes() as usize);
            while bytes.len() < vt.bytes() as usize {
                bytes.extend_from_slice(&k.to_le_bytes()[..lb]);
            }
            let c = pos.func.dfg.constants.insert(bytes.into());
            let s = pos.ins().vconst(vt, c);
            splats.insert(v, s);
            return s;
        }
        let sv = emit_scalar(pos, p, smemo, v, 0);
        // Cond-tree operands may sit wider than the lanes (e.g. `icmp.i64
        // ult byte, 128`): truncate — `mask_node`'s signedness checks proved
        // the masked bits reproduce the operand. Narrower operands (an i8
        // flag splat across i32 lanes) sign-extend so a -1 mask stays all
        // ones; only the masked low bits are consumed either way.
        let st = pos.func.dfg.value_type(sv);
        let sv = if st == lane {
            sv
        } else if st.bits() > lane.bits() {
            pos.ins().ireduce(lane, sv)
        } else {
            pos.ins().sextend(lane, sv)
        };
        let s = pos.ins().splat(vt, sv);
        splats.insert(v, s);
        return s;
    }
    macro_rules! m {
        ($x:expr) => {
            emit_val(pos, p, vmap, splats, smemo, addrs, $x, depth + 1)
        };
    }
    let ValueDef::Result(i, _) = pos.func.dfg.value_def(v) else {
        unreachable!("replicable value not an inst result")
    };
    let data = pos.func.dfg.insts[i];
    let out = match data {
        InstructionData::Load { .. } => {
            let j = p.loads.iter().find(|&&(l, _)| l == i).unwrap().1;
            emit_vload(pos, p, j, addrs, false)
        }
        InstructionData::Binary { opcode, args } => {
            if let Some(v2) = (opcode == Opcode::Band && p.vrange)
                .then(|| {
                    range_pair(
                        pos, p, vmap, splats, smemo, addrs, args[0], args[1], depth, true,
                    )
                })
                .flatten()
            {
                v2
            } else {
                let a = m!(args[0]);
                // Shift amounts stay scalar (Cranelift has no per-lane
                // vector shift); everything else is lane-wise.
                let b = if matches!(opcode, Opcode::Ishl | Opcode::Ushr | Opcode::Sshr) {
                    emit_scalar(pos, p, smemo, args[1], 0)
                } else {
                    m!(args[1])
                };
                match opcode {
                    Opcode::Iadd => pos.ins().iadd(a, b),
                    Opcode::Isub => pos.ins().isub(a, b),
                    Opcode::Imul => pos.ins().imul(a, b),
                    Opcode::Band => pos.ins().band(a, b),
                    Opcode::Bor => pos.ins().bor(a, b),
                    Opcode::Bxor => pos.ins().bxor(a, b),
                    Opcode::Smin => pos.ins().smin(a, b),
                    Opcode::Smax => pos.ins().smax(a, b),
                    Opcode::Umin => pos.ins().umin(a, b),
                    Opcode::Umax => pos.ins().umax(a, b),
                    Opcode::Ishl => pos.ins().ishl(a, b),
                    Opcode::Ushr => pos.ins().ushr(a, b),
                    Opcode::Sshr => pos.ins().sshr(a, b),
                    // Lane-wise mulhi = widen+2×-imul+uzp2 (see
                    // divconst::mulhi) — the `x % k` magic-div
                    // sequences vectorize through it.
                    Opcode::Smulhi => crate::divconst::mulhi(pos, p.vt, true, a, b),
                    Opcode::Umulhi => crate::divconst::mulhi(pos, p.vt, false, a, b),
                    Opcode::Fadd => pos.ins().fadd(a, b),
                    Opcode::Fsub => pos.ins().fsub(a, b),
                    Opcode::Fmul => pos.ins().fmul(a, b),
                    Opcode::Fdiv => pos.ins().fdiv(a, b),
                    Opcode::Fmin => pos.ins().fmin(a, b),
                    Opcode::Fmax => pos.ins().fmax(a, b),
                    _ => unreachable!(),
                }
            }
        }
        InstructionData::Unary { opcode, arg } => {
            let a = m!(arg);
            match opcode {
                Opcode::Ineg => pos.ins().ineg(a),
                Opcode::Iabs => pos.ins().iabs(a),
                Opcode::Bnot => pos.ins().bnot(a),
                Opcode::Fneg => pos.ins().fneg(a),
                Opcode::Fabs => pos.ins().fabs(a),
                Opcode::Sqrt => pos.ins().sqrt(a),
                Opcode::A64Frinta => pos.ins().a64_frinta(a),
                // Casts drop at element lanes — `cond_data` only
                // admits ones where trunc-evaluation commutes.
                Opcode::Uextend | Opcode::Sextend | Opcode::Ireduce => a,
                Opcode::FcvtFromUint => pos.ins().fcvt_from_uint(vt, a),
                Opcode::FcvtFromSint => pos.ins().fcvt_from_sint(vt, a),
                Opcode::FcvtToUintSat => pos.ins().fcvt_to_uint_sat(vt, a),
                Opcode::FcvtToSintSat => pos.ins().fcvt_to_sint_sat(vt, a),
                _ => unreachable!(),
            }
        }
        InstructionData::IntCompare { cond, args, .. } => {
            let (x, y) = (m!(args[0]), m!(args[1]));
            pos.ins().icmp(cond, x, y)
        }
        InstructionData::FloatCompare { cond, args, .. } => {
            let (x, y) = (m!(args[0]), m!(args[1]));
            pos.ins().fcmp(cond, x, y)
        }
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => {
            // rustc expands `x.saturating_add/sub` in MIR to the
            // add+icmp+select idiom; folding it back to the sat op turns
            // 3 lane ops into one (wasm has native i8x16/i16x8 sat lanes).
            match sat_idiom(pos.func, p, args) {
                Some((Opcode::UaddSat, a, b)) => {
                    let (a, b) = (m!(a), m!(b));
                    pos.ins().uadd_sat(a, b)
                }
                Some((Opcode::UsubSat, a, b)) => {
                    let (a, b) = (m!(a), m!(b));
                    pos.ins().usub_sat(a, b)
                }
                _ => {
                    // `select(band(i1,1), i2, 0)` — the bool-tree AND:
                    // the cond is truth-tested so a range pair here is
                    // `i1 & i2` as a -1/0 mask (no `& 1` re-apply).
                    if p.vrange
                        && iconst(pos.func, args[2]) == Some(0)
                        && let Some(v2) = range_pair(
                            pos, p, vmap, splats, smemo, addrs, args[0], args[1], depth,
                            false,
                        )
                    {
                        vmap.insert(v, v2);
                        return v2;
                    }
                    if p.masks.contains(&v) {
                        let out = emit_mask_select(pos, p, vmap, splats, smemo, addrs, args, depth);
                        vmap.insert(v, out);
                        return out;
                    }
                    let c = m!(args[0]);
                    let (x, y) = (m!(args[1]), m!(args[2]));
                    // Mask lanes are int-typed; bitselect needs the data type.
                    let xt = pos.func.dfg.value_type(x);
                    let c = if pos.func.dfg.value_type(c) != xt {
                        pos.ins().bitcast(xt, MemFlagsData::new(), c)
                    } else {
                        c
                    };
                    pos.ins().bitselect(c, x, y)
                }
            }
        }
        InstructionData::Ternary {
            opcode: Opcode::Fma,
            args,
        } => {
            let (x, y, z) = (m!(args[0]), m!(args[1]), m!(args[2]));
            pos.ins().fma(x, y, z)
        }
        _ => unreachable!("non-vectorizable inst in emit_val"),
    };
    vmap.insert(v, out);
    out
}

/// A `mask_select` as lane masks: the constant arms 1 and 0 are the all-ones
/// and zero lanes, so `select(c, 1, y)` is `c | y` and `select(c, x, 0)` is
/// `c & x`.
#[allow(clippy::too_many_arguments)]
fn emit_mask_select(
    pos: &mut FuncCursor,
    p: &Plan,
    vmap: &mut FxHashMap<Value, Value>,
    splats: &mut FxHashMap<Value, Value>,
    smemo: &mut FxHashMap<Value, Value>,
    addrs: &[(Value, i64)],
    args: [Value; 3],
    depth: usize,
) -> Value {
    enum Arm {
        Zero,
        Ones,
        Mask(Value),
    }
    let c = emit_val(pos, p, vmap, splats, smemo, addrs, args[0], depth + 1);
    let ct = pos.func.dfg.value_type(c);
    let mut arm = |pos: &mut FuncCursor, a: Value| match iconst(pos.func, a) {
        Some(0) => Arm::Zero,
        Some(_) => Arm::Ones,
        None => {
            let m = emit_val(pos, p, vmap, splats, smemo, addrs, a, depth + 1);
            Arm::Mask(if pos.func.dfg.value_type(m) != ct {
                pos.ins().bitcast(ct, MemFlagsData::new(), m)
            } else {
                m
            })
        }
    };
    let x = arm(pos, args[1]);
    let y = arm(pos, args[2]);
    match (x, y) {
        (Arm::Ones, Arm::Zero) => c,
        (Arm::Zero, Arm::Ones) => pos.ins().bnot(c),
        (Arm::Ones, Arm::Ones) => {
            let n = pos.ins().bnot(c);
            pos.ins().bor(c, n)
        }
        (Arm::Zero, Arm::Zero) => pos.ins().bxor(c, c),
        (Arm::Ones, Arm::Mask(b)) => pos.ins().bor(c, b),
        (Arm::Mask(a), Arm::Zero) => pos.ins().band(c, a),
        (Arm::Zero, Arm::Mask(b)) => {
            let n = pos.ins().bnot(c);
            pos.ins().band(n, b)
        }
        (Arm::Mask(a), Arm::Ones) => {
            let n = pos.ins().bnot(c);
            pos.ins().bor(n, a)
        }
        (Arm::Mask(a), Arm::Mask(b)) => pos.ins().bitselect(c, a, b),
    }
}

/// `band` lane mask `m` into the accumulator of its type in `accs`.
fn band_acc(pos: &mut FuncCursor, accs: &mut Vec<Value>, m: Value) {
    let ty = pos.func.dfg.value_type(m);
    match accs.iter_mut().find(|a| pos.func.dfg.value_type(**a) == ty) {
        Some(a) => *a = pos.ins().band(*a, m),
        None => accs.push(m),
    }
}

/// Lane-ok masks for one group's early-exit conds, band-accumulated per
/// mask type. Each check normalizes to a lane-ok mask — `bnot` for
/// exit-on-hit. A data cond (`band x, 1` of a 0/1 select) holds {0,1}-style
/// lanes, not a mask: `bnot` would make every lane nonzero, so compare
/// against zero instead (rayon's split_ascii_whitespace skipped whole
/// 64-byte groups).
fn early_masks(
    pos: &mut FuncCursor,
    p: &Plan,
    vmap: &mut FxHashMap<Value, Value>,
    splats: &mut FxHashMap<Value, Value>,
    smemo: &mut FxHashMap<Value, Value>,
    addrs: &[(Value, i64)],
) -> Vec<Value> {
    let mut gaccs: Vec<Value> = Vec::new();
    for &(cv, exits_true) in &p.early {
        let cv = mask_under_band1(pos.func, &p.masks, cv);
        let m = emit_val(pos, p, vmap, splats, smemo, addrs, cv, 0);
        let m = if p.masks.contains(&pos.func.dfg.resolve_aliases(cv)) {
            if exits_true { pos.ins().bnot(m) } else { m }
        } else {
            let mt = pos.func.dfg.value_type(m);
            let z = pos.ins().iconst(mt.lane_type(), 0);
            let z = pos.ins().splat(mt, z);
            let cc = if exits_true { IntCC::Equal } else { IntCC::NotEqual };
            pos.ins().icmp(cc, m, z)
        };
        band_acc(pos, &mut gaccs, m);
    }
    gaccs
}

/// Emit an early-exit resume tail at the cursor: re-enter the scalar loop
/// at `base + lane*step` (or `base` when `lane` is `None` — the scalar
/// loop re-walks the window and finds the exit itself). `Step` params
/// advance `s` per elapsed iteration — `iters = (base - iv0)/step + lane`
/// (`base` is in iv units; for a pointer iv `step` is the per-iteration
/// byte advance). Used by both the vector loop's resume (`base = ivv`)
/// and `PLIRON_VECPROBE`'s (`base = iv0`).
fn resume_args(pos: &mut FuncCursor, p: &Plan, iv_ty: Type, base: Value, lane: Option<Value>) {
    let ivr = match lane {
        Some(l) => {
            let off = pos.ins().imul_imm(l, p.step);
            pos.ins().iadd(base, off)
        }
        None => base,
    };
    let mut it = None;
    let mut it_of = |pos: &mut FuncCursor| {
        *it.get_or_insert_with(|| {
            let d = pos.ins().isub(base, p.iv0);
            let d = if p.step == 1 {
                d
            } else {
                let sk = pos.ins().iconst(iv_ty, p.step);
                pos.ins().udiv(d, sk)
            };
            match lane {
                Some(l) => pos.ins().iadd(d, l),
                None => d,
            }
        })
    };
    let params = pos.func.dfg.block_params(p.h).to_vec();
    let mut args: Vec<Value> = Vec::new();
    for (j, _) in params.iter().enumerate() {
        if j == p.iv_idx {
            args.push(ivr);
            continue;
        }
        match p.kinds[j] {
            Param::Inv => args.push(p.entry_args[j]),
            Param::Step(_) if p.lagged.contains_key(&j) => {
                // Deferred value filled in below once `args` is complete.
                args.push(p.entry_args[j]);
            }
            Param::Step(s) => {
                let it = it_of(pos);
                args.push(step_resume(pos, iv_ty, p.entry_args[j], it, s));
            }
            Param::Other => unreachable!(),
        }
    }
    // Same deferred resume as the epilogue: `q(t) = bv(p(t-1))` for
    // `t = it ≥ 1`, `entry` when the scalar loop restarts at 0.
    let mut dmemo: FxHashMap<Value, Value> = FxHashMap::default();
    for (j, _) in params.iter().enumerate() {
        let Some(&bv) = p.lagged.get(&j) else {
            continue;
        };
        let d = emit_deferred(pos, p, &args, &mut dmemo, bv, 0);
        let z = pos.ins().iconst(iv_ty, 0);
        let t = it_of(pos);
        let c = pos.ins().icmp(IntCC::Equal, t, z);
        args[j] = pos.ins().select(c, p.entry_args[j], d);
    }
    let bargs: Vec<BlockArg> = args.iter().map(|&v| BlockArg::Value(v)).collect();
    pos.ins().jump(p.h, &bargs);
}

/// `PLIRON_VEC_EXACT`: at the bottom of `r`, find the first group whose
/// lane-ok mask in `oks` has a failing lane (the last one must, since the
/// fused test failed) and return the failing lane's index in the
/// iteration, `g*vf + ctz(!vhigh_bits(ok_g))`, with the cursor at the
/// bottom of the block that computed it.
fn exact_lane(pos: &mut FuncCursor, r: Block, oks: &[Value], vf: i64, ty: Type) -> Value {
    let found = pos.func.dfg.make_block();
    let base = pos.func.dfg.append_block_param(found, ty);
    let mt = pos.func.dfg.value_type(oks[0]);
    let mask = pos.func.dfg.append_block_param(found, mt);
    let mut cur = r;
    for (g, &ok) in oks.iter().enumerate() {
        pos.goto_bottom(cur);
        let b = pos.ins().iconst(ty, g as i64 * vf);
        let args = [BlockArg::Value(b), BlockArg::Value(ok)];
        if g + 1 == oks.len() {
            pos.ins().jump(found, &args);
        } else {
            let next = pos.func.dfg.make_block();
            pos.func.layout.insert_block_after(next, cur);
            let t = pos.ins().vall_true(ok);
            pos.ins().brif(t, next, &[], found, &args);
            cur = next;
        }
    }
    pos.func.layout.insert_block_after(found, cur);
    pos.goto_bottom(found);
    let bits = pos.ins().vhigh_bits(ty, mask);
    let fail = pos.ins().bnot(bits);
    let lane = pos.ins().ctz(fail);
    pos.ins().iadd(base, lane)
}

/// Reverse `v`'s element lanes (a descending stream's contiguous block runs
/// opposite to iteration order). On aarch64 a full reversal lowers to
/// `revXX`+`ext`, no `tbl`.
fn rev_mask(vt: Type) -> ConstantData {
    let e = vt.lane_type().bytes() as usize;
    let n = vt.bytes() as usize;
    let mut mask = vec![0u8; n];
    for i in 0..n {
        mask[i] = ((n - e - i / e * e) + i % e) as u8;
    }
    ConstantData::from(mask.as_slice())
}

fn vreverse(pos: &mut FuncCursor, p: &Plan, v: Value) -> Value {
    if p.vt.bytes() > 16 {
        // `shuffle` is i8x16-typed in this Cranelift — wide reversals go
        // through `vswizzle` with a descending index vconst. The index
        // lane width matches the element (vpermd/vpermps at 256,
        // vpermq/vpermpd for qword lanes at 512); narrow elements never
        // reach this path — the plan caps them to 128-bit lanes.
        let ity = if p.elem.bytes() == 4 {
            types::I32
        } else {
            types::I64
        };
        let eb = p.elem.bytes() as usize;
        let mut bytes = Vec::with_capacity(p.vt.bytes() as usize);
        for k in 0..p.vf {
            bytes.extend_from_slice(&(p.vf - 1 - k).to_le_bytes()[..eb]);
        }
        let c = pos.func.dfg.constants.insert(bytes.into());
        let idx = pos.ins().vconst(ity.by(p.vf as u32).unwrap(), c);
        return pos.ins().vswizzle(v, idx);
    }
    // `shuffle` is typed i8x16x2 in this Cranelift; bitcast in and out.
    // The lane-count change needs an explicit endianness: `little` keeps
    // byte i of the i8x16 view equal to byte i of each lane, so the mask
    // permutes lanes while preserving intra-element byte order.
    let le = MemFlagsData::new().with_endianness(Endianness::Little);
    let b = pos.ins().bitcast(types::I8X16, le, v);
    let b = pos.ins().shuffle(b, b, p.rev_imm.unwrap());
    pos.ins().bitcast(p.vt, le, b)
}

/// Emit a conditional-update predicate's lane mask: `icmp ne v, 0` when the
/// root is a plain flag value, `bnot` when the delta sat on the false arm.
fn emit_mask(
    pos: &mut FuncCursor,
    p: &Plan,
    vmap: &mut FxHashMap<Value, Value>,
    splats: &mut FxHashMap<Value, Value>,
    smemo: &mut FxHashMap<Value, Value>,
    addrs: &[(Value, i64)],
    cd: &Cond,
) -> Value {
    let mut terms = cd.cs.iter();
    let Some(t0) = terms.next() else {
        unreachable!("Cond without terms");
    };
    // `needs_ne` compares the emitted term against zero — its type follows
    // the term's emitted mask vector, which is not necessarily `p.vt`
    // (non-`elem` lanes still need `iconst` on an int lane type).
    let mut m = emit_val(pos, p, vmap, splats, smemo, addrs, t0.c, 0);
    if t0.needs_ne {
        let mt = pos.func.dfg.value_type(m);
        let z = pos.ins().iconst(mt.lane_type(), 0);
        let z = pos.ins().splat(mt, z);
        m = pos.ins().icmp(IntCC::NotEqual, m, z);
    }
    if t0.invert {
        m = pos.ins().bnot(m);
    }
    for t in terms {
        let mut m2 = emit_val(pos, p, vmap, splats, smemo, addrs, t.c, 0);
        if t.needs_ne {
            let mt = pos.func.dfg.value_type(m2);
            let z = pos.ins().iconst(mt.lane_type(), 0);
            let z = pos.ins().splat(mt, z);
            m2 = pos.ins().icmp(IntCC::NotEqual, m2, z);
        }
        if t.invert {
            m2 = pos.ins().bnot(m2);
        }
        m = pos.ins().band(m, m2);
    }
    m
}

/// Validate a widening reduction `acc:T += delta` where T is wider than the
/// element type. Sets `r.widen`/`r.delta` on success.
///
/// `delta` may be wrapped in `ireduce`s (rustc widens then truncates when the
/// cast type exceeds the acc type — truncating a wider extension is the
/// extension). The remaining chain must be one of:
/// - `uextend`/`sextend` of an elem-typed lane value → `Widen::Add`
/// - an extending load (`uload8.i64` &co) → `Widen::Add`
/// - `imul` of two such extensions → `Widen::Mul` (widening dot product)
///
/// Wide intermediate values may only feed the delta chain: anything else in
/// the body reading them would be replicated at the wrong width.
fn widen_delta(
    func: &Function,
    info: &Info,
    can_vec: &FxHashSet<Value>,
    bools: &FxHashSet<Value>,
    kinds: &[Param],
    splat_cache: &mut FxHashMap<Value, bool>,
    elem: Type,
    r: &mut Reduc,
    extra_ok: &FxHashSet<Inst>,
    x64: bool,
) -> bool {
    if r.op != Opcode::Iadd || !r.aty.is_int() || r.aty.bits() > 64 || r.aty.bits() <= elem.bits() {
        return false;
    }
    let mut d = func.dfg.resolve_aliases(r.delta);
    let mut chain: Vec<Inst> = Vec::new();
    let di = loop {
        let ValueDef::Result(i, _) = func.dfg.value_def(d) else {
            return false;
        };
        match func.dfg.insts[i] {
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } => {
                chain.push(i);
                d = func.dfg.resolve_aliases(arg);
            }
            _ => break i,
        }
    };
    // Uses of `v` inside the body must stay within `ok_insts` — anything else
    // would try to read it as a scalar or replicate it at the wrong width.
    let uses_ok = |func: &Function, v: Value, ok_insts: &[Inst]| {
        info.body
            .iter()
            .flat_map(|&b| func.layout.block_insts(b))
            .all(|i| {
                ok_insts.contains(&i)
                    || !func
                        .dfg
                        .inst_args(i)
                        .iter()
                        .any(|&a| func.dfg.resolve_aliases(a) == v)
            })
    };
    // One extension edge: `(x as wide)` or an extending load → (elem value,
    // signed), possibly wrapped in `ireduce`s (rustc widens to i64 then
    // truncates to the acc type). `ext_insts` accumulates the insts whose
    // results participate.
    let mut ext_insts: Vec<Inst> = vec![di];
    let ext_of = |func: &Function, v: Value, ext_insts: &mut Vec<Inst>| {
        let mut v = func.dfg.resolve_aliases(v);
        loop {
            let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
                return None;
            };
            match func.dfg.insts[i] {
                InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg,
                } => {
                    ext_insts.push(i);
                    v = func.dfg.resolve_aliases(arg);
                }
                InstructionData::Unary { opcode, arg }
                    if matches!(opcode, Opcode::Uextend | Opcode::Sextend) =>
                {
                    ext_insts.push(i);
                    return Some((func.dfg.resolve_aliases(arg), opcode == Opcode::Sextend));
                }
                InstructionData::Load { opcode, .. }
                    if matches!(
                        opcode,
                        Opcode::Uload8
                            | Opcode::Sload8
                            | Opcode::Uload16
                            | Opcode::Sload16
                            | Opcode::Uload32
                            | Opcode::Sload32
                    ) =>
                {
                    ext_insts.push(i);
                    return Some((
                        v,
                        matches!(opcode, Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32),
                    ));
                }
                _ => return None,
            }
        }
    };
    // One multiplicand operand: an extension edge, or an integer constant —
    // `(x as wide) * C` splats `C` at element lanes and widens it there, so
    // `C` must survive a lane round-trip exactly.
    let opnd = |func: &Function, v: Value, ext_insts: &mut Vec<Inst>| {
        if let Some(x) = ext_of(func, v, ext_insts) {
            return Some(x);
        }
        let v = func.dfg.resolve_aliases(v);
        let e = elem.bits();
        let c = iconst(func, v)?;
        if e >= 64 {
            return None;
        }
        if c >= 0 && (c as u64) < (1u64 << e) {
            Some((v, false))
        } else if c >= -(1i64 << (e - 1)) && c < (1i64 << (e - 1)) {
            Some((v, true))
        } else {
            None
        }
    };
    match func.dfg.insts[di] {
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args,
        } => {
            let Some((a, sa)) = opnd(func, args[0], &mut ext_insts) else {
                return false;
            };
            let Some((b, sb)) = opnd(func, args[1], &mut ext_insts) else {
                return false;
            };
            // The `usdot` lowering pattern only matches unsigned×signed —
            // normalize signed×unsigned into it (imul is commutative).
            let (a, sa, b, sb) = if sa && !sb {
                (b, sb, a, sa)
            } else {
                (a, sa, b, sb)
            };
            if (!can_vec.contains(&a)
                && !(is_splat(func, info, kinds, splat_cache, a)
                    && splat_lane_ok(func, a, elem)))
                || (!can_vec.contains(&b)
                    && !(is_splat(func, info, kinds, splat_cache, b)
                        && splat_lane_ok(func, b, elem)))
            {
                return false;
            }
            // Product lanes need 2*elem bits — cap at i64.
            if 2 * elem.bits() > 64 {
                return false;
            }
            // `imul` isn't native on 64-bit lanes (see `vec_op_ok`): the
            // i32→i64 product emits `imul.i64x2`, which SSE2 expands to ~6
            // insts of pmuludq/pshufd glue per 2 lanes — costlier than the
            // scalar mul it replaces. aarch64's smull/umlal folds keep it
            // profitable there.
            if x64 && 2 * elem.bits() == 64 {
                return false;
            }
            let mut ok = vec![r.upd];
            ok.extend(r.aux.iter().copied());
            ok.extend(chain.iter().copied());
            ok.extend(ext_insts.iter().copied());
            ok.extend(extra_ok.iter().copied());
            for &i in &ext_insts {
                let v = func.dfg.resolve_aliases(func.dfg.first_result(i));
                if !uses_ok(func, v, &ok) {
                    return false;
                }
            }
            r.widen = Some(Widen::Mul {
                sa,
                sb,
                a,
                b,
                chain: 2 * elem.bits() <= 32 && r.aty.bits() == 64,
            });
            true
        }
        _ => {
            let mut mask = None;
            let mut d = d;
            // `band(extend(x), k)` masks the widened lanes — identical
            // lane-wise under either extension. `k` may hide behind a
            // widening cast of a narrow constant.
            if let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = func.dfg.insts[di]
            {
                let cst = |v: Value| -> Option<i64> {
                    let v = func.dfg.resolve_aliases(v);
                    if let Some(k) = iconst(func, v) {
                        return Some(k);
                    }
                    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
                        return None;
                    };
                    let InstructionData::Unary {
                        opcode: Opcode::Uextend,
                        arg,
                    } = func.dfg.insts[i]
                    else {
                        return None;
                    };
                    let k = iconst(func, arg)?;
                    let nb = func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits();
                    if nb >= 64 {
                        return None;
                    }
                    Some(k & ((1i64 << nb) - 1))
                };
                let (k, nn) = if let Some(k) = cst(args[1]) {
                    (k, args[0])
                } else if let Some(k) = cst(args[0]) {
                    (k, args[1])
                } else {
                    return false;
                };
                mask = Some(k);
                d = func.dfg.resolve_aliases(nn);
            }
            let dbg = pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG);
            let (x, mut signed) = match ext_of(func, d, &mut ext_insts) {
                Some(x) => x,
                // `cnt += select(pred, 1, 0)` with no widening cast: the
                // acc-typed value is already a lane bool. A bare `0`/`1`
                // constant delta under a conditional update is the same
                // count (`acc += 1` gated by the filter arm).
                None if bools.contains(&d) || matches!(iconst(func, d), Some(0 | 1)) => (d, false),
                None => {
                    if dbg {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loopvec", "widen_delta: no ext in {d:?}")
                        };
                    }
                    return false;
                }
            };
            // Emission applies the constant mask at element width before the
            // widening sum. That is exact for an unsigned extension of any
            // mask: the high lanes are zero either way. For a signed extension
            // look at the mask bits above the element width. All zero makes
            // the masked lane a zero-extension (the element sign bit itself
            // may be either way — zero-extension preserves it). All ones plus
            // a kept element sign bit makes it a sign-extension. Anything
            // else genuinely depends on the widened sign bits and cannot be
            // masked before the pairwise sum.
            if signed && let Some(k) = mask {
                let ebits = elem.bits();
                let abits = r.aty.bits();
                debug_assert!(ebits < abits && abits <= 64);
                let amask = if abits == 64 { u64::MAX } else { (1u64 << abits) - 1 };
                let ku = (k as u64) & amask;
                let above_mask = (u64::MAX << ebits) & amask;
                let above = ku & above_mask;
                let signbit = 1u64 << (ebits - 1);
                if above == 0 {
                    signed = false;
                } else if above != above_mask || ku & signbit == 0 {
                    if dbg {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loopvec", "widen_delta: signed mask {k:#x} not element-reproducible")
                        };
                    }
                    return false;
                }
            }
            let mut ok = vec![r.upd];
            ok.extend(r.aux.iter().copied());
            ok.extend(chain.iter().copied());
            ok.extend(ext_insts.iter().copied());
            ok.extend(extra_ok.iter().copied());
            for &i in &ext_insts {
                let v = func.dfg.resolve_aliases(func.dfg.first_result(i));
                if !uses_ok(func, v, &ok) {
                    if dbg {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loopvec", "widen_delta: extra use of {}", func.dfg.display_inst(i))
                        };
                    }
                    return false;
                }
            }
            if !can_vec.contains(&x) {
                // `cnt += (pred as i64)`: the extension leaf is a lane bool.
                // `band 1` normalizes 0/-1 mask lanes to 0/1 counts before
                // the unsigned widening sum — an outer `band d, k` is only
                // identity when `k == 1`.
                let x_bool = bools.contains(&x) || matches!(iconst(func, x), Some(0 | 1));
                if !x_bool || !matches!(mask, None | Some(1)) {
                    if dbg {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loopvec", "widen_delta: {:?} not can_vec/bool", x)
                        };
                    }
                    return false;
                }
                // Bool-tree nodes may have other in-body readers. Collect
                // the emitted tree (x plus its bool operands); every
                // reader of a node must be in `ok` or itself produce a
                // bool — a numeric reader would see a mask lane's -1 as
                // data (non-emitted readers only see scalars, and a
                // bool-producing reader propagates the mod-2 invariant).
                let mut tree: FxHashSet<Value> = [x].into_iter().collect();
                let mut todo = vec![x];
                while let Some(v) = todo.pop() {
                    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
                        continue;
                    };
                    for &a in func.dfg.inst_args(i) {
                        let a = func.dfg.resolve_aliases(a);
                        if bools.contains(&a) && tree.insert(a) {
                            todo.push(a);
                        }
                    }
                }
                let mut bad = false;
                for &v in &tree {
                    for i in info.body.iter().flat_map(|&b| func.layout.block_insts(b)) {
                        if ok.contains(&i)
                            || !func
                                .dfg
                                .inst_args(i)
                                .iter()
                                .any(|&a| func.dfg.resolve_aliases(a) == v)
                        {
                            continue;
                        }
                        let rs = func.dfg.inst_results(i);
                        if rs.is_empty()
                            || !rs
                                .iter()
                                .all(|&rr| bools.contains(&func.dfg.resolve_aliases(rr)))
                        {
                            if dbg {
                                if pliron_cfg::tracing_on() {
                                    tracing::debug!(target: "pliron::loopvec", "widen_delta: bool reader {}", func.dfg.display_inst(i))
                                };
                            }
                            bad = true;
                        }
                    }
                }
                if bad {
                    return false;
                }
                r.delta = x;
                r.widen = Some(Widen::Cnt);
                return true;
            }
            r.delta = x;
            r.widen = Some(Widen::Add { signed, mask });
            true
        }
    }
}

/// Proven unsigned bit-width of a scalar value: `Some(w)` means the value is
/// always in `0..2^w`. Falls back to the value's own type width; `None` only
/// when even that can't be determined. Used to decide whether a wide scalar
/// compare may be evaluated on truncated element lanes.
fn ubits(func: &Function, v: Value) -> Option<u32> {
    let v = func.dfg.resolve_aliases(v);
    let own = || func.dfg.value_type(v).bits();
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return Some(own());
    };
    Some(match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => {
            let c = imm.bits() as u64;
            if c == 0 { 1 } else { 64 - c.leading_zeros() }
        }
        InstructionData::Load { opcode, .. } => match opcode {
            Opcode::Uload8 => 8,
            Opcode::Uload16 => 16,
            Opcode::Uload32 => 32,
            _ => own(),
        },
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits(),
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            ..
        } => own(),
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => ubits(func, args[0])?.min(ubits(func, args[1])?),
        InstructionData::Binary {
            opcode: Opcode::Bor | Opcode::Bxor,
            args,
        } => ubits(func, args[0])?.max(ubits(func, args[1])?),
        InstructionData::Binary {
            opcode: Opcode::Ushr,
            args,
        } => ubits(func, args[0])?.saturating_sub(iconst(func, args[1])?.max(0) as u32),
        InstructionData::IntCompare { .. } | InstructionData::FloatCompare { .. } => 1,
        _ => own(),
    })
}

/// The value provably fits a signed `ebits`-bit lane: its `sext` from
/// `ebits` reproduces the scalar value, so signed lane compares are exact.
fn sfits(func: &Function, v: Value, ebits: u32) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if let Some(w) = ubits(func, v)
        && w < ebits
    {
        return true;
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return func.dfg.value_type(v).bits() <= ebits;
    };
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => {
            let c = imm.bits();
            ebits < 64 && c >= -(1i64 << (ebits - 1)) && c < (1i64 << (ebits - 1))
        }
        InstructionData::Load { opcode, .. } => match opcode {
            Opcode::Sload8 => ebits >= 8,
            Opcode::Sload16 => ebits >= 16,
            Opcode::Sload32 => ebits >= 32,
            _ => false,
        },
        InstructionData::Unary {
            opcode: Opcode::Sextend,
            arg,
        } => func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits() <= ebits,
        _ => func.dfg.value_type(v).bits() <= ebits,
    }
}

/// Validate a conditional-update predicate tree. `mask_tree` walks values
/// that must evaluate to all-ones/all-zeros lane masks (icmp/fcmp results
/// combined bitwise); `data_tree` walks values evaluated on truncated
/// element lanes — exact for ops that commute with truncation, and each
/// compare operand gets a width check matching the condition code's
/// signedness. `acc` may appear nowhere in the tree: vector accumulator
/// lanes are partial sums, not the scalar value. In-body insts the emit will
/// need are collected in `insts`.
fn cond_data(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    can_vec: &FxHashSet<Value>,
    splat_cache: &mut FxHashMap<Value, bool>,
    elem: Type,
    acc: Value,
    v: Value,
    insts: &mut FxHashSet<Inst>,
    depth: usize,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if v == acc || depth > 8 || insts.len() > 8 {
        return false;
    }
    if can_vec.contains(&v) {
        return true;
    }
    if is_splat(func, info, kinds, splat_cache, v) {
        // Emit remats `iconst`s at lane width and truncates wider values;
        // a narrower invariant would need a signedness-aware extend — reject.
        // Float scalars can't splat into int lanes at all (and vice versa).
        let t = func.dfg.value_type(v);
        return splat_lane_ok(func, v, elem) && (t.bits() >= elem.bits() || is_const(func, v));
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    if !info
        .body
        .contains(&func.layout.inst_block(i).unwrap_or(info.h))
    {
        return false;
    }
    let d = |func: &Function,
             info: &Info,
             kinds: &[Param],
             can_vec: &FxHashSet<Value>,
             splat_cache: &mut FxHashMap<Value, bool>,
             v: Value,
             insts: &mut FxHashSet<Inst>| {
        cond_data(
            func,
            info,
            kinds,
            can_vec,
            splat_cache,
            elem,
            acc,
            v,
            insts,
            depth + 1,
        )
    };
    let ok = match func.dfg.insts[i] {
        InstructionData::Binary { opcode, args }
            if matches!(
                opcode,
                Opcode::Iadd
                    | Opcode::Isub
                    | Opcode::Band
                    | Opcode::Bor
                    | Opcode::Bxor
                    | Opcode::Ishl
                    | Opcode::Ushr
            ) || (opcode == Opcode::Imul && elem.bits() <= 32) =>
        {
            let shift_ok = !matches!(opcode, Opcode::Ishl | Opcode::Ushr)
                || is_splat(func, info, kinds, splat_cache, args[1]);
            shift_ok
                && d(func, info, kinds, can_vec, splat_cache, args[0], insts)
                && d(func, info, kinds, can_vec, splat_cache, args[1], insts)
        }
        // Widening to `w >= elem` bits then truncating to lanes is just the
        // truncation; extending a narrower value can't be expressed at elem
        // lane count.
        InstructionData::Unary {
            opcode: Opcode::Uextend | Opcode::Sextend,
            arg,
        } => {
            func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits() >= elem.bits()
                && d(func, info, kinds, can_vec, splat_cache, arg, insts)
        }
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => {
            func.dfg.value_type(v).bits() >= elem.bits()
                && d(func, info, kinds, can_vec, splat_cache, arg, insts)
        }
        InstructionData::Unary {
            opcode: Opcode::Ineg | Opcode::Bnot,
            arg,
        } => d(func, info, kinds, can_vec, splat_cache, arg, insts),
        _ => false,
    };
    if ok {
        insts.insert(i);
    }
    ok
}

/// A mask-tree node: evaluates to an all-ones/all-zeros lane mask — a
/// compare whose operands survive lane truncation, or a bitwise combination
/// of such nodes (a data operand inside `band`/`bor`/`bxor` would leak 0/1
/// values into what must stay a full mask).
fn mask_node(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    can_vec: &FxHashSet<Value>,
    splat_cache: &mut FxHashMap<Value, bool>,
    elem: Type,
    acc: Value,
    v: Value,
    insts: &mut FxHashSet<Inst>,
    depth: usize,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if v == acc || depth > 8 || insts.len() > 8 {
        return false;
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    if !info
        .body
        .contains(&func.layout.inst_block(i).unwrap_or(info.h))
    {
        return false;
    }
    let ebits = elem.bits();
    let ok = match func.dfg.insts[i] {
        InstructionData::IntCompare { cond, args, .. } => {
            let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
            let tb = ty.bits();
            cond_data(
                func,
                info,
                kinds,
                can_vec,
                splat_cache,
                elem,
                acc,
                args[0],
                insts,
                depth + 1,
            ) && cond_data(
                func,
                info,
                kinds,
                can_vec,
                splat_cache,
                elem,
                acc,
                args[1],
                insts,
                depth + 1,
            ) && match cond {
                IntCC::Equal | IntCC::NotEqual => true,
                // Unsigned order survives truncation exactly when both
                // operands fit the lane width; narrower compares
                // zero-extend into the lane identically.
                IntCC::UnsignedLessThan
                | IntCC::UnsignedLessThanOrEqual
                | IntCC::UnsignedGreaterThan
                | IntCC::UnsignedGreaterThanOrEqual => {
                    tb <= ebits
                        || args
                            .iter()
                            .all(|&a| ubits(func, a).is_some_and(|w| w <= ebits))
                }
                // Signed compares need sign-preserving lanes: exact when
                // the compare is at lane width; a wider scalar compare
                // needs each operand provably in signed lane range; a
                // narrower one would lose the sign under zext.
                _ => tb == ebits || (tb > ebits && args.iter().all(|&a| sfits(func, a, ebits))),
            }
        }
        InstructionData::FloatCompare { args, .. } => {
            func.dfg.value_type(func.dfg.resolve_aliases(args[0])) == elem
                && cond_data(
                    func,
                    info,
                    kinds,
                    can_vec,
                    splat_cache,
                    elem,
                    acc,
                    args[0],
                    insts,
                    depth + 1,
                )
                && cond_data(
                    func,
                    info,
                    kinds,
                    can_vec,
                    splat_cache,
                    elem,
                    acc,
                    args[1],
                    insts,
                    depth + 1,
                )
        }
        InstructionData::Binary {
            opcode: Opcode::Band | Opcode::Bor | Opcode::Bxor,
            args,
        } => {
            mask_node(
                func,
                info,
                kinds,
                can_vec,
                splat_cache,
                elem,
                acc,
                args[0],
                insts,
                depth + 1,
            ) && mask_node(
                func,
                info,
                kinds,
                can_vec,
                splat_cache,
                elem,
                acc,
                args[1],
                insts,
                depth + 1,
            )
        }
        InstructionData::Unary {
            opcode: Opcode::Bnot,
            arg,
        } => mask_node(
            func,
            info,
            kinds,
            can_vec,
            splat_cache,
            elem,
            acc,
            arg,
            insts,
            depth + 1,
        ),
        _ => false,
    };
    if ok {
        insts.insert(i);
    }
    ok
}

/// Validate a conditional-update predicate `c`: either a mask tree, or a
/// plain flag value the emit wraps in `icmp ne v, 0` — safe only when `c`'s
/// nonzero-ness survives lane truncation (`c < 2^ebits`). `acc` may appear
/// nowhere in the tree: vector accumulator lanes are partial sums, not the
/// scalar value. In-body insts the emit will need land in `cd.insts`.
fn cond_mask(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    can_vec: &FxHashSet<Value>,
    bools: &FxHashSet<Value>,
    splat_cache: &mut FxHashMap<Value, bool>,
    elem: Type,
    acc: Value,
    cd: &mut Cond,
) -> bool {
    cd.cs.iter_mut().all(|t| {
        cond_term(
            func,
            info,
            kinds,
            can_vec,
            bools,
            splat_cache,
            elem,
            acc,
            t,
            &mut cd.insts,
        )
    })
}

/// One `Cond` term (see `cond_mask`): same validation, applied to `t.c`
/// with needs-`ne` recorded on the term.
fn cond_term(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    can_vec: &FxHashSet<Value>,
    bools: &FxHashSet<Value>,
    splat_cache: &mut FxHashMap<Value, bool>,
    elem: Type,
    acc: Value,
    t: &mut CondTerm,
    insts: &mut FxHashSet<Inst>,
) -> bool {
    // A lane bool (mod-2 0/1 tree over masks — e.g. the ifconv-flattened
    // `select(band(cmp,1), cmp, 0)` range-check) emits through `emit_val`
    // as 0/1 lanes; the `icmp ne` wrap makes it a proper mask. Record the
    // tree's insts so the use-check treats them as emitted, and reject a
    // tree reading `acc` (lanes hold partial sums, not the scalar acc).
    let cv = func.dfg.resolve_aliases(t.c);
    if bools.contains(&cv) && ubits(func, cv).is_some_and(|w| w <= elem.bits()) {
        let mut todo = vec![cv];
        let mut found: FxHashSet<Inst> = FxHashSet::default();
        let mut ok = true;
        while let Some(v) = todo.pop() {
            let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
                continue;
            };
            if !info
                .body
                .contains(&func.layout.inst_block(i).unwrap_or(info.h))
            {
                continue;
            }
            found.insert(i);
            for &a in func.dfg.inst_args(i) {
                let a = func.dfg.resolve_aliases(a);
                if a == acc {
                    ok = false;
                } else if bools.contains(&a) {
                    todo.push(a);
                } else if !can_vec.contains(&a)
                    && !(is_splat(func, info, kinds, splat_cache, a)
                        && splat_lane_ok(func, a, elem))
                {
                    // emit_val must produce every non-bool operand too:
                    // lane-replicated or splatted. An unemittable in-body
                    // value would miscompile as a uniform splat (or ICE on
                    // a side-effecting def).
                    ok = false;
                }
            }
        }
        if ok {
            insts.extend(found);
            t.needs_ne = true;
            return true;
        }
    }
    if mask_node(
        func,
        info,
        kinds,
        can_vec,
        splat_cache,
        elem,
        acc,
        t.c,
        insts,
        0,
    ) {
        return true;
    }
    if !ubits(func, t.c).is_some_and(|w| w <= elem.bits()) {
        return false;
    }
    t.needs_ne = true;
    cond_data(
        func,
        info,
        kinds,
        can_vec,
        splat_cache,
        elem,
        acc,
        t.c,
        insts,
        0,
    )
}

/// The identity element for a reduction op at lane type `elem`.
fn red_identity(op: Opcode, elem: Type) -> i64 {
    let bits = elem.bits();
    let mask = if bits < 64 { (1i64 << bits) - 1 } else { -1 };
    match op {
        Opcode::Iadd | Opcode::Bor | Opcode::Bxor | Opcode::Umax => 0,
        Opcode::Imul => 1,
        Opcode::Band | Opcode::Umin => mask,
        Opcode::Smin => ((mask as u64) >> 1) as i64,
        Opcode::Smax => (((mask as u64) >> 1) + 1) as i64, // = INT_MIN once sign-extended
        _ => unreachable!(),
    }
}

/// Scalar `a ⊕ b` for a reduction op.
fn red_emit(pos: &mut FuncCursor, op: Opcode, a: Value, b: Value) -> Value {
    match op {
        Opcode::Iadd => pos.ins().iadd(a, b),
        Opcode::Imul => pos.ins().imul(a, b),
        Opcode::Band => pos.ins().band(a, b),
        Opcode::Bor => pos.ins().bor(a, b),
        Opcode::Bxor => pos.ins().bxor(a, b),
        Opcode::Smin => pos.ins().smin(a, b),
        Opcode::Smax => pos.ins().smax(a, b),
        Opcode::Umin => pos.ins().umin(a, b),
        Opcode::Umax => pos.ins().umax(a, b),
        Opcode::Fadd => pos.ins().fadd(a, b),
        Opcode::Fmul => pos.ins().fmul(a, b),
        _ => unreachable!(),
    }
}

/// Signed or unsigned `widen_low`/`widen_high` pair.
fn widen_halves(pos: &mut FuncCursor, signed: bool, v: Value) -> (Value, Value) {
    if signed {
        (pos.ins().swiden_low(v), pos.ins().swiden_high(v))
    } else {
        (pos.ins().uwiden_low(v), pos.ins().uwiden_high(v))
    }
}

fn lane_bits(pos: &FuncCursor, v: Value) -> u32 {
    pos.func.dfg.value_type(v).lane_type().bits()
}

/// The widening-sum tree chained onto the accumulator pair: the last level
/// emits `iadd(accs[0], wl)` / `iadd(accs[1], wh)` so each add folds to a widening
/// add (`uaddw`/`saddw` + `*2`) with the acc as its wide operand, and the two
/// halves land on separate accumulators to keep the dependency chain short.
/// The intermediate levels still pairwise-sum.
fn widen_vec_into(
    pos: &mut FuncCursor,
    signed: bool,
    mut v: Value,
    aty: Type,
    accs: &[Value; 2],
    x64: bool,
) -> (Value, Value) {
    let abits = aty.bits();
    // u8→u64 byte sums: `x86_psadbw(v, 0)` + `paddq` replaces the whole
    // 3-level widen tree (~10 ops → 2). One accumulator per group; the
    // second one is carried unchanged.
    if x64 && !signed && lane_bits(pos, v) == 8 && abits == 64 {
        let vty = pos.func.dfg.value_type(v);
        let z = pos.ins().iconst(types::I8, 0);
        let zv = pos.ins().splat(vty, z);
        let sad = pos.ins().x86_psadbw(v, zv);
        return (pos.ins().iadd(accs[0], sad), accs[1]);
    }
    loop {
        let lb = lane_bits(pos, v);
        debug_assert!(lb < abits);
        let (wl, wh) = widen_halves(pos, signed, v);
        if 2 * lb == abits {
            return (pos.ins().iadd(accs[0], wl), pos.ins().iadd(accs[1], wh));
        }
        v = pos.ins().iadd_pairwise(wl, wh);
    }
}

/// Widening dot product `acc += (a as T) * (b as T)` where `a`/`b` are
/// elem-width vectors: products of the widened halves (exact at 2*elem bits),
/// then pairwise-summed down to `aty` lanes. The emitted `iadd` tree keeps the
/// shapes the aarch64 folds match: detached `iadd(pair, acc)` for the
/// `sdot`/`umlal`-family rules, and — when products sit one widen below i64
/// lanes — halves chained onto `acc` so each folds to `uaddw`/`uaddw2`.
fn widen_mul(
    pos: &mut FuncCursor,
    sa: bool,
    sb: bool,
    av: Value,
    bv: Value,
    aty: Type,
    accs: &[Value],
) -> Vec<Value> {
    let abits = aty.bits();
    let (al, ah) = widen_halves(pos, sa, av);
    let (bl, bh) = widen_halves(pos, sb, bv);
    let mut parts = vec![pos.ins().imul(al, bl), pos.ins().imul(ah, bh)];
    // The product lanes' own sign for further widening (u*u products fit
    // unsigned; anything else is a signed quantity).
    let ps = sa || sb;
    loop {
        let w = lane_bits(pos, parts[0]);
        if w == abits {
            // Fold the part vectors into one: pairwise only for the i8→i32
            // tree (the `sdot`/`udot`/`usdot` shape). Everywhere else a plain
            // elementwise `iadd` keeps the `smlal`/`umlal` folds lane-exact.
            let i8_dot = w == 32 && lane_bits(pos, av) == 8;
            let mut it = parts.into_iter();
            let mut acc_v = it.next().unwrap();
            if let Some(p2) = it.next() {
                acc_v = if it.len() == 0 && i8_dot {
                    pos.ins().iadd_pairwise(acc_v, p2)
                } else {
                    pos.ins().iadd(acc_v, p2)
                };
            }
            for p in it {
                acc_v = pos.ins().iadd(acc_v, p);
            }
            return vec![pos.ins().iadd(acc_v, accs[0])];
        }
        if 2 * w == abits && abits == 64 {
            debug_assert_eq!(accs.len(), 2 * parts.len());
            // Products one widen below i64 lanes: each widened half lands on
            // its own accumulator so every add folds to `uaddw`/`saddw`
            // (+`2`) with a depth-1 dependency chain.
            let mut accs = accs.to_vec();
            for (i, p) in parts.iter().enumerate() {
                let (l, h) = widen_halves(pos, ps, *p);
                accs[2 * i] = pos.ins().iadd(accs[2 * i], l);
                accs[2 * i + 1] = pos.ins().iadd(accs[2 * i + 1], h);
            }
            return accs;
        }
        let mut next = Vec::with_capacity(parts.len());
        for p in parts {
            let (l, h) = widen_halves(pos, ps, p);
            // `iadd_pairwise` isn't defined at i64 lanes.
            next.push(if 2 * w == 64 {
                pos.ins().iadd(l, h)
            } else {
                pos.ins().iadd_pairwise(l, h)
            });
        }
        parts = next;
    }
}

/// Vector-body unroll factor: two 128-bit groups per iteration hide load
/// latency and halve loop overhead, matching part of LLVM's default unroll.
const UNROLL: usize = 4;

/// A fresh block laid out right after `after`.
fn pos_block(func: &mut Function, after: Block) -> Block {
    let b = func.dfg.make_block();
    func.layout.insert_block_after(b, after);
    b
}

fn apply(func: &mut Function, p: &Plan, pty: Type, x64: bool) {
    let unroll = p.unroll;
    let pb = func.layout.inst_block(p.entry.inst).unwrap();
    let (cb, vh, vb, ve) = (
        func.dfg.make_block(),
        func.dfg.make_block(),
        func.dfg.make_block(),
        func.dfg.make_block(),
    );
    func.layout.insert_block_after(cb, pb);
    func.layout.insert_block_after(vh, cb);
    func.layout.insert_block_after(vb, vh);
    func.layout.insert_block_after(ve, vb);
    let iv_ty = p.iv_ty;
    // `PLIRON_VECPROBE` (`=1`, opt-in): peel the first vector iteration's
    // early-exit lane test into `vb0`, ahead of the vector loop's entry —
    // see the `vb0` emission at the bottom of `apply`. `vb0` runs only
    // behind `pre`'s `iters >= vf*unroll` guard (its loads cover the whole
    // first window), so it needs `short`.
    let probe = !p.early.is_empty()
        && crate::pass_enabled("PLIRON_VEC_SHORT")
        && crate::env_is("PLIRON_VECPROBE", "1");
    let (vb0, pr) = if probe {
        let vb0 = func.dfg.make_block();
        func.layout.insert_block_after(vb0, cb);
        let pr = func.dfg.make_block();
        (Some(vb0), Some(pr))
    } else {
        (None, None)
    };
    // Redirect the scalar loop's entry edge through the check block.
    {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[p.entry.inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[p.entry.slot];
        *bc = BlockCall::new(cb, core::iter::empty(), &mut dfg.value_lists);
    }
    let ivv = func.dfg.append_block_param(vh, iv_ty);
    let endv = func.dfg.append_block_param(vh, iv_ty);
    let nm = func.dfg.append_block_param(vh, iv_ty);
    // Count-down induction: when nothing inside the vector body reads the
    // scalar iv (every stream base was strength-reduced to a carried
    // pointer and no lane early-exit resume needs the index), carry
    // `rem = end_v - iv` instead of `iv` and test `rem != 0` on the guard.
    // The latch then lowers to `sub` + `cbnz`/`b.ne` like LLVM, one
    // instruction cheaper than `add` + `cmp` + `b.lo`; the epilogue resume
    // index is just `end_v` since rem hits 0 exactly on exit. iv-stream
    // loops read `ivv` for the lane base, so they keep the count-up form.
    let countdown = p.step > 0
        && !p.iv_stream
        && p.early.is_empty()
        && p.streams.iter().all(|s| !s.direct)
        && !p
            .reducs
            .iter()
            .any(|r| r.bitpack.as_ref().is_some_and(|bp| bp.is_iv));
    // Short trips first (`PLIRON_VEC_SHORT=0` off): a run of fewer than
    // one vector group never enters the vector loop, so it should not
    // pay for the dispatch either — the range-overlap tests, the trip
    // rounding, the splats. One compare decides, as LLVM's
    // `min.iters.check` does ahead of its memory checks. lol_html
    // lowercases tag and attribute names of a few bytes
    // (`tests/parity/lowercase.rs`): about thirty instructions of
    // dispatch ran before the first byte on every call.
    // `iters` is pure arithmetic and was already computed ahead of the
    // predicates; with them false it is garbage, and whichever way the
    // compare goes the scalar loop (directly, or via the failed
    // predicates in `cb`) is where control ends up.
    let short = crate::pass_enabled("PLIRON_VEC_SHORT");
    let iters = if short {
        let pre = pos_block(func, pb);
        // Redirect the entry edge once more, through `pre`.
        {
            let dfg = &mut func.dfg;
            let bc = &mut dfg.insts[p.entry.inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[p.entry.slot];
            *bc = BlockCall::new(pre, core::iter::empty(), &mut dfg.value_lists);
        }
        let h_args: Vec<BlockArg> = p.entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
        let mut pos = FuncCursor::new(func).at_bottom(pre);
        let iters = emit(&mut pos, iv_ty, &p.iters);
        // One group, plus the iteration a body-first epilogue keeps.
        let full_floor = (!p.post_tested || p.exit_bare.is_some()) && !p.keep_last;
        let need = p.vf * unroll as i64 + i64::from(!full_floor);
        let k = pos.ins().iconst(iv_ty, need);
        let c = pos.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, iters, k);
        pos.ins().brif(c, cb, &[], p.h, &h_args);
        Some(iters)
    } else {
        None
    };
    let mut pos = FuncCursor::new(func).at_bottom(cb);
    // nm = iters & -(VF*unroll) ; end_v = iv0 + nm*step. A post-tested
    // epilogue can't run 0 iters (the body precedes its test), so round
    // `iters-1` down instead and leave ≥1 scalar iteration (preds give
    // `iters ≥ 1` on this path).
    let iters = match iters {
        Some(v) => v,
        None => emit(&mut pos, iv_ty, &p.iters),
    };
    // `base - (base & (K-1))` == `base & -K`, but unlike `band x, iconst`
    // the result isn't in the egraph's remat set, so the trip bound stays
    // hoisted instead of being re-executed on every vector-loop backedge.
    let mk = pos.ins().iconst(iv_ty, p.vf * unroll as i64 - 1);
    // A post-tested epilogue can be skipped entirely when the vector count
    // consumes all `iters` and the exit takes no args, so only then is it
    // safe to cover the final group (`iters & -K`); otherwise drop the
    // count by one so ≥1 scalar iteration remains for the body-first
    // epilogue.
    let full_floor = (!p.post_tested || p.exit_bare.is_some()) && !p.keep_last;
    let nmv = {
        let base = if full_floor {
            iters
        } else {
            pos.ins().iadd_imm_s(iters, -1)
        };
        let r = pos.ins().band(base, mk);
        pos.ins().isub(base, r)
    };
    let sk = pos.ins().iconst(iv_ty, p.step);
    let off = pos.ins().imul(nmv, sk);
    let end = pos.ins().iadd(p.iv0, off);
    // iv-stream lane offsets `{0..vf} * step` as an elem-typed vconst;
    // each group adds it to the splatted group base.
    let iota = p.iv_stream.then(|| {
        let eb = p.elem.bytes() as usize;
        let lane_mask = if eb == 8 {
            u64::MAX
        } else {
            (1u64 << (eb * 8)) - 1
        };
        let mut bytes = Vec::with_capacity(p.vt.bytes() as usize);
        for k in 0..p.vf {
            let lane = ((k * p.step) as u64) & lane_mask;
            bytes.extend_from_slice(&lane.to_le_bytes()[..eb]);
        }
        let c = pos.func.dfg.constants.insert(bytes.into());
        pos.ins().vconst(p.vt, c)
    });
    // Predicates; all must hold to take the fast path.
    let mut ok: Option<Value> = None;
    for pr in &p.preds {
        let c = match pr {
            VPred::Cmp(cc, a, b) => {
                let (a, b) = (emit(&mut pos, iv_ty, a), emit(&mut pos, iv_ty, b));
                pos.ins().icmp(*cc, a, b)
            }
            VPred::Aligned(a, size) => {
                let m = emit(&mut pos, pty, a);
                let k = pos.ins().iconst(pty, size - 1);
                let r = pos.ins().band(m, k);
                let z = pos.ins().iconst(pty, 0);
                pos.ins().icmp(IntCC::Equal, r, z)
            }
            VPred::Pair(a, a_neg, a_str, b, b_neg, b_str) => {
                let len_of = |str_: i64| {
                    Ins::Mul(Box::new(p.iters.clone()), Box::new(Ins::K(str_)))
                };
                let lena = emit(&mut pos, pty, &len_of(*a_str));
                if !a_neg && !b_neg && a_str == b_str {
                    // Same-length forward ranges `[alo, alo+L)`,
                    // `[blo, blo+L)`: disjoint iff `|alo-blo| >=u L`,
                    // i.e. `(alo-blo) + (L-1) >=u 2L-1`. The ring
                    // interval arithmetic is exact for wrapped ranges
                    // too, so no no-wrap guards; `L < 2^63` since a
                    // real slice is <= isize::MAX bytes.
                    let alo = emit(&mut pos, pty, &subst(a, p.iv, p.iv0));
                    let blo = emit(&mut pos, pty, &subst(b, p.iv, p.iv0));
                    let d = pos.ins().isub(alo, blo);
                    let lm1 = pos.ins().iadd_imm_s(lena, -1);
                    let u = pos.ins().iadd(d, lm1);
                    let lim = pos.ins().iadd(lm1, lena);
                    pos.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, u, lim)
                } else {
                    let lenb = emit(&mut pos, pty, &len_of(*b_str));
                    // A descending stream touches `[a(iv_last), a(iv0)+e)`:
                    // evaluate its base at the last iteration's iv instead.
                    let last = Ins::Add(
                        Box::new(Ins::Val(p.iv0)),
                        Box::new(Ins::Mul(
                            Box::new(Ins::Sub(Box::new(p.iters.clone()), Box::new(Ins::K(1)))),
                            Box::new(Ins::K(p.step)),
                        )),
                    );
                    let ivl = emit(&mut pos, iv_ty, &last);
                    let lo = |e: &Ins, neg: bool, pos: &mut FuncCursor| {
                        emit(pos, pty, &subst(e, p.iv, if neg { ivl } else { p.iv0 }))
                    };
                    let (alo, blo) = (lo(a, *a_neg, &mut pos), lo(b, *b_neg, &mut pos));
                    let hi = |e: &Ins, neg: bool, lo: Value, len: Value, pos: &mut FuncCursor| {
                        if neg {
                            // Top of the range is one element past `e(iv0)`.
                            let t = emit(pos, pty, &subst(e, p.iv, p.iv0));
                            let eb = pos.ins().iconst(pty, i64::from(p.elem.bytes()));
                            pos.ins().iadd(t, eb)
                        } else {
                            pos.ins().iadd(lo, len)
                        }
                    };
                    let ahi = hi(a, *a_neg, alo, lena, &mut pos);
                    let bhi = hi(b, *b_neg, blo, lenb, &mut pos);
                    let nwa = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, alo, ahi);
                    let nwb = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, blo, bhi);
                    let x = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, ahi, blo);
                    let y = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, bhi, alo);
                    let nw = pos.ins().band(nwa, nwb);
                    let xy = pos.ins().bor(x, y);
                    pos.ins().band(nw, xy)
                }
            }
        };
        ok = Some(match ok {
            None => c,
            Some(o) => pos.ins().band(o, c),
        });
    }
    // The vector iv must not wrap: end_v >= iv0.
    let nw = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, p.iv0, end);
    ok = Some(match ok {
        None => nw,
        Some(o) => pos.ins().band(o, nw),
    });
    let ok = ok.unwrap();
    // Vector accumulators (one per unroll group per reduction) start at the
    // op's identity splatted to all lanes; acc0 is folded in on exit.
    let splits: Vec<usize> = p.reducs.iter().map(|r| r.split()).collect();
    // The carried counter: count-up iv (iv0 -> end), or remaining count
    // (end - iv0 = nm*step -> 0) for the countdown latch.
    let mut v_arg_vals = vec![if countdown { off } else { p.iv0 }, end, nmv];
    for (r, &sp) in p.reducs.iter().zip(&splits) {
        let n = if r.ordered || r.bitpack.is_some() { 1 } else { unroll * sp };
        for _ in 0..n {
            if r.ordered {
                // The scalar acc enters the vector loop directly — lanes
                // fold into it in order.
                v_arg_vals.push(p.entry_args[r.idx]);
            } else {
                let id = pos.ins().iconst(r.aty, red_identity(r.op, r.aty));
                let v = pos.ins().splat(r.vty(), id);
                v_arg_vals.push(v);
            }
        }
    }
    // Strength-reduced stream bases: a `base + iv*rate` address would
    // otherwise recompute a scaled-index `mul`/`iadd` tree every
    // iteration; carry the per-iteration base as a vector-loop
    // parameter stepped ±vf*unroll elements per backedge instead.
    // Descending streams anchor at the unroll block's lowest byte so
    // every group's load/store offset is a non-negative displacement —
    // the unsigned amode form the emit-time ldp/stp fusion requires.
    let mut sr_steps: Vec<i64> = Vec::new();
    let mut srbases: Vec<Option<Value>> = Vec::new();
    for s in &p.streams {
        if s.direct {
            sr_steps.push(0);
            srbases.push(None);
            continue;
        }
        let e = s.eb;
        // Evaluate the stream base at the iv whose address is group 0's
        // lowest byte — for a descending stream its last lane.
        let adj = if s.neg { (p.vf - 1) * p.step } else { 0 };
        let w0 = if adj == 0 {
            p.iv0
        } else {
            let c = pos.ins().iconst(iv_ty, adj);
            pos.ins().iadd(p.iv0, c)
        };
        let mut base = emit(&mut pos, pty, &subst(&s.base, p.iv, w0));
        if s.neg {
            let c = pos.ins().iconst(pty, -(unroll as i64 - 1) * p.vf * e);
            base = pos.ins().iadd(base, c);
        }
        v_arg_vals.push(base);
        srbases.push(Some(base));
        // A lane-gather stream steps `stride` elements per iteration —
        // its carried base advances `stride`× the unit-stream rate.
        sr_steps.push(if s.neg { -e } else { e * s.stride } * p.vf * unroll as i64);
    }
    // Carried iv-affine vectors (`iv_affines`): lane value at outer
    // iteration t, group g is `coeff*(iv_t + g*vf*step + k*step) + off` —
    // the param holds group 0's vector `splat(coeff*iv_t + off) ± iota`
    // and steps `coeff*unroll*vf*step` per backedge. Init and the
    // per-group/backedge step constants emit once here in `cb` (they
    // dominate the whole vector loop).
    let mut aff_gstep: Vec<Vec<Value>> = Vec::new();
    let mut aff_bstep: Vec<Value> = Vec::new();
    let mut w0s: Vec<Value> = Vec::new();
    for a in &p.iv_affines {
        let off_v = emit(&mut pos, iv_ty, &a.off);
        let s0 = if a.coeff == 1 {
            pos.ins().iadd(off_v, p.iv0)
        } else {
            pos.ins().isub(off_v, p.iv0)
        };
        let sp = pos.ins().splat(p.vt, s0);
        let iot = iota.unwrap();
        let w0 = if a.coeff == 1 {
            pos.ins().iadd(sp, iot)
        } else {
            pos.ins().isub(sp, iot)
        };
        v_arg_vals.push(w0);
        w0s.push(w0);
        let mut gs = Vec::new();
        for g in 1..unroll {
            let k = pos
                .ins()
                .iconst(iv_ty, a.coeff * g as i64 * p.vf * p.step);
            gs.push(pos.ins().splat(p.vt, k));
        }
        aff_gstep.push(gs);
        let bk = pos
            .ins()
            .iconst(iv_ty, a.coeff * unroll as i64 * p.vf * p.step);
        aff_bstep.push(pos.ins().splat(p.vt, bk));
    }
    // Bit-packing reductions: hoist per-group bit-weight `vconst`s and
    // initial shift counters into `cb` (dominates `vb`).
    let bp_w = p.vf * unroll as i64;
    let mut bp_wconsts: Vec<Vec<Value>> = Vec::with_capacity(p.reducs.len());
    let mut bp_aligned: Vec<bool> = Vec::with_capacity(p.reducs.len());
    for r in &p.reducs {
        if let Some(bp) = &r.bitpack {
            let m_elem = p.elem.as_int();
            bp_wconsts.push(emit_bitpack_wconsts(&mut pos, m_elem, p.vf as usize, unroll, bp.dir));
            let s0_expr = if bp.dir > 0 {
                bp.shift0.clone()
            } else {
                Ins::Sub(Box::new(bp.shift0.clone()), Box::new(Ins::K(bp_w - 1)))
            };
            let al = trip_eval(pos.func, &s0_expr)
                .is_some_and(|k| (k as u64) % (bp_w as u64) == 0);
            bp_aligned.push(al);
            if !bp.is_iv {
                let s0 = emit(&mut pos, types::I32, &s0_expr);
                v_arg_vals.push(s0);
            }
        } else {
            bp_wconsts.push(Vec::new());
            bp_aligned.push(false);
        }
    }
    // First-order recurrences: carry a vector whose last lane is the
    // previous iteration's scalar value (`splat(entry_arg)` initializes it).
    for fp in &p.for_params {
        v_arg_vals.push(pos.ins().splat(p.vt, p.entry_args[fp.idx]));
    }
    let h_args: Vec<BlockArg> = p.entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
    match vb0 {
        // `vb0` runs the first iteration's lane test and enters `vh` at
        // iteration 1, building the stepped entry args itself.
        Some(vb0) => pos.ins().brif(ok, vb0, &[], p.h, &h_args),
        None => {
            let v_args: Vec<BlockArg> =
                v_arg_vals.iter().map(|&v| BlockArg::Value(v)).collect();
            pos.ins().brif(ok, vh, &v_args, p.h, &h_args)
        }
    };
    // vh: the vector guard. The exit goes through `ve`, which folds each
    // vector accumulator to a scalar so the epilogue resumes mid-accumulation.
    let vaccs: Vec<Vec<Value>> = p
        .reducs
        .iter()
        .zip(&splits)
        .map(|(r, &sp)| {
            let n = if r.ordered || r.bitpack.is_some() { 1 } else { unroll * sp };
            (0..n)
                .map(|_| {
                    pos.func
                        .dfg
                        .append_block_param(vh, if r.ordered { r.aty } else { r.vty() })
                })
                .collect()
        })
        .collect();
    // Carried stream bases (strength-reduced above) follow the accumulators
    // in `vh`'s parameter list.
    let sr_ptrs: Vec<Option<Value>> = p
        .streams
        .iter()
        .map(|s| (!s.direct).then(|| pos.func.dfg.append_block_param(vh, pty)))
        .collect();
    // Carried iv-affine vectors follow the stream bases.
    let wparams: Vec<Value> = p
        .iv_affines
        .iter()
        .map(|_| pos.func.dfg.append_block_param(vh, p.vt))
        .collect();
    // Carried bit-pack shift counters (for bitpacks whose shift is not `ivv`).
    let bp_shifts: Vec<Option<Value>> = p
        .reducs
        .iter()
        .map(|r| {
            r.bitpack
                .as_ref()
                .is_some_and(|bp| !bp.is_iv)
                .then(|| pos.func.dfg.append_block_param(vh, types::I32))
        })
        .collect();
    // Carried first-order recurrence previous-vector params.
    let for_vh: Vec<Value> = p
        .for_params
        .iter()
        .map(|_| pos.func.dfg.append_block_param(vh, p.vt))
        .collect();
    let mut pos = FuncCursor::new(pos.func).at_bottom(vh);
    let c = if countdown {
        let z = pos.ins().iconst(iv_ty, 0);
        pos.ins().icmp(IntCC::NotEqual, ivv, z)
    } else {
        pos.ins().icmp(IntCC::UnsignedLessThan, ivv, endv)
    };
    let vh_br = pos.ins().brif(c, vb, &[], ve, &[]);
    // ve: scalar epilogue entry — resume at iv_v with stepping params advanced
    // by s*nm and each reduction acc = acc0 ⊕ fold(vacc).
    let params = pos.func.dfg.block_params(p.h).to_vec();
    let mut pos = FuncCursor::new(pos.func).at_bottom(ve);
    let mut epi: Vec<Value> = Vec::new();
    for (j, _) in params.iter().enumerate() {
        if j == p.iv_idx {
            // Countdown loops exit with rem == 0, i.e. iv == end_v.
            epi.push(if countdown { endv } else { ivv });
            continue;
        }
        if let Some((k, r)) = p.reducs.iter().enumerate().find(|(_, r)| r.idx == j) {
            if r.ordered {
                // Lanes already folded scalarly in order inside the loop.
                epi.push(vaccs[k][0]);
                continue;
            }
            // Combine the group accumulators lane-wise, then fold the
            // single vector to a scalar through a log2(lanes)
            // shuffle+op tree — extractlane-per-element is linear and
            // serializes on the scalar ALU. (Reassociation is exact for
            // the whitelisted ops.)
            let mut acc = p.entry_args[j];
            let mut v = vaccs[k][0];
            for &a in &vaccs[k][1..] {
                v = red_emit(&mut pos, r.op, v, a);
            }
            // `PLIRON_LOOPVEC_BAND1_ALLTRUE` (default on; `=0` off): for a 128-bit
            // `band` reduction masked by `& 1`, `((acc0 & v[0] & ...) & 1)` is
            // exact-equal to `acc0 & vall_true(v & splat(1))`. Emits `uminv.16b`
            // on aarch64 and `pcmpeq`+`pmovmskb`/`ptest` on x86-64 instead of
            // a 4-step `shuffle`+`band` (`ext.16b`+`and.16b`) tree.
            if r.op == Opcode::Band
                && r.post_mask == Some(1)
                && r.vty().bytes() == 16
                && crate::env_is("PLIRON_LOOPVEC_BAND1_ALLTRUE", "1")
            {
                let one = pos.ins().iconst(r.aty, 1);
                let ones = pos.ins().splat(r.vty(), one);
                let v1 = pos.ins().band(v, ones);
                let all = pos.ins().vall_true(v1);
                let s = if r.aty == types::I8 {
                    all
                } else {
                    pos.ins().uextend(r.aty, all)
                };
                acc = pos.ins().band(acc, s);
                epi.push(acc);
                continue;
            }
            let mut lanes = r.lanes();
            let mut vty = r.vty();
            let le = MemFlagsData::new().with_endianness(Endianness::Little);
            if vty.bytes() == 32 {
                // `shuffle` is 128-bit (`i8x16`) in CLIF: fold the upper
                // 128-bit half of a 256-bit AVX2 vector into the lower half
                // via `x86_vextract128` before the 128-bit shuffle tree.
                let half_ty = r.aty.by((lanes / 2) as u32).unwrap();
                let v64 = if vty == types::I64X4 {
                    v
                } else {
                    pos.ins().bitcast(types::I64X4, le, v)
                };
                let lo64 = pos.ins().x86_vextract128(v64, 0);
                let hi64 = pos.ins().x86_vextract128(v64, 1);
                let lo = if half_ty == types::I64X2 {
                    lo64
                } else {
                    pos.ins().bitcast(half_ty, le, lo64)
                };
                let hi = if half_ty == types::I64X2 {
                    hi64
                } else {
                    pos.ins().bitcast(half_ty, le, hi64)
                };
                v = red_emit(&mut pos, r.op, lo, hi);
                vty = half_ty;
                lanes /= 2;
            }
            debug_assert_eq!(vty.bytes(), 16);
            while lanes > 1 {
                // Rotate the vector by half its live width so the upper
                // half lands in the low lanes, then combine lane-wise;
                // only the low half stays meaningful after each step.
                let half = (lanes as usize * r.aty.bytes() as usize) / 2;
                let mut m = [0u8; 16];
                for b in 0..16 {
                    m[b] = ((b + half) % 16) as u8;
                }
                let imm = pos.func.dfg.immediates.push(ConstantData::from(&m[..]));
                let b8 = pos.ins().bitcast(types::I8X16, le, v);
                let sh = pos.ins().shuffle(b8, b8, imm);
                let hi = pos.ins().bitcast(vty, le, sh);
                v = red_emit(&mut pos, r.op, v, hi);
                lanes /= 2;
            }
            let s = pos.ins().extractlane(v, 0);
            acc = red_emit(&mut pos, r.op, acc, s);
            if let Some(k) = r.post_mask {
                let kv = pos.ins().iconst(r.aty, k);
                acc = pos.ins().band(acc, kv);
            }
            epi.push(acc);
            continue;
        }
        if let Some((fi, _)) = p.for_params.iter().enumerate().find(|(_, fp)| fp.idx == j) {
            epi.push(pos.ins().extractlane(for_vh[fi], (p.vf - 1) as u8));
            continue;
        }
        match p.kinds[j] {
            Param::Inv => epi.push(p.entry_args[j]),
            Param::Step(_) if p.lagged.contains_key(&j) => {
                // Deferred value filled in below once `epi` is complete.
                epi.push(p.entry_args[j]);
            }
            Param::Step(s) => {
                epi.push(step_resume(&mut pos, iv_ty, p.entry_args[j], nm, s));
            }
            Param::Other => unreachable!(),
        }
    }
    // Lagged params resume at the deferred latch value `bv(p(nm-1))` —
    // exact for `nm ≥ 1`; `nm == 0` means no vector iterations ran, so the
    // param is still its entry value.
    let mut dmemo: FxHashMap<Value, Value> = FxHashMap::default();
    for (j, _) in params.iter().enumerate() {
        let Some(&bv) = p.lagged.get(&j) else {
            continue;
        };
        let d = emit_deferred(&mut pos, p, &epi, &mut dmemo, bv, 0);
        let z = pos.ins().iconst(iv_ty, 0);
        let c = pos.ins().icmp(IntCC::Equal, nm, z);
        epi[j] = pos.ins().select(c, p.entry_args[j], d);
    }
    let eargs: Vec<BlockArg> = epi.iter().map(|&v| BlockArg::Value(v)).collect();
    let mut jumped = false;
    if let Some(xb) = p.exit_bare {
        // `rem = iters - nm` scalar iterations remain. When none do, the
        // loop is done — branch to `vx`, a clone of the counting exit's
        // target with in-body values replaced by their at-exit forms,
        // instead of re-entering the scalar loop (whose post-tested body
        // would over-run by one iteration, and whose in-body SSA uses in
        // `xb` a plain jump couldn't dominate anyway).
        let mut xmap: FxHashMap<Value, Value> = FxHashMap::default();
        // A header param read at the exit test sees the last iteration's
        // value — one step back from the resume value `epi` for a
        // post-tested loop (the exit fires inside the last body), `epi`
        // itself for a pre-tested one (the failed test runs first).
        for (j, &pv) in params.iter().enumerate() {
            match p.kinds[j] {
                Param::Step(s) => {
                    let v = if p.post_tested {
                        pos.ins().iadd_imm_s(epi[j], -s)
                    } else {
                        epi[j]
                    };
                    xmap.insert(pv, v);
                }
                Param::Inv => {
                    xmap.insert(pv, p.entry_args[j]);
                }
                Param::Other => {
                    if p.for_params.iter().any(|fp| fp.idx == j) {
                        xmap.insert(pv, epi[j]);
                    }
                }
            }
        }
        // Backedge args — the "next" values latch edges pass to `p.h`,
        // e.g. a reduc's `acc ⊕ delta` or `iv + step` — equal the resume
        // value `epi` once the loop has run all `iters` iterations.
        let mut latch_args: Vec<(Value, usize)> = Vec::new();
        for &b in &p.body {
            let Some(t) = pos.func.layout.last_inst(b) else {
                continue;
            };
            let dests = pos.func.dfg.insts[t]
                .branch_destination(&pos.func.dfg.jump_tables, &pos.func.dfg.exception_tables)
                .to_vec();
            for bc in dests {
                if bc.block(&pos.func.dfg.value_lists) != p.h {
                    continue;
                }
                for (j, ba) in bc.args(&pos.func.dfg.value_lists).enumerate() {
                    if let BlockArg::Value(v) = ba {
                        latch_args.push((v, j));
                    }
                }
            }
        }
        for (v, j) in latch_args {
            let v = pos.func.dfg.resolve_aliases(v);
            xmap.insert(v, epi[j]);
        }
        // Resolve every `xb` arg once — `map_values` below can't query the
        // dfg while it mutably borrows the pools.
        let xb_insts: Vec<Inst> = pos.func.layout.block_insts(xb).collect();
        let xb_local: FxHashSet<Value> = xb_insts
            .iter()
            .flat_map(|&i| pos.func.dfg.inst_results(i).iter().copied())
            .collect();
        let mut raw_args: Vec<Value> = Vec::new();
        for &i in &xb_insts {
            raw_args.extend(pos.func.dfg.inst_args(i).iter().copied());
            for bc in pos.func.dfg.insts[i]
                .branch_destination(&pos.func.dfg.jump_tables, &pos.func.dfg.exception_tables)
            {
                for ba in bc.args(&pos.func.dfg.value_lists) {
                    if let BlockArg::Value(v) = ba {
                        raw_args.push(v);
                    }
                }
            }
        }
        let mut resolved: FxHashMap<Value, Value> = FxHashMap::default();
        for a in raw_args {
            let r = pos.func.dfg.resolve_aliases(a);
            resolved.insert(a, r);
        }
        // `plan` already proved every in-body use maps; re-check cheaply
        // so an unmapped arg falls back to the plain epilogue entry.
        // Pure `Iconst`/`F32const`/`F64const` defs sitting in `p.body` are
        // rematerialized here (dominating `vx`) rather than gating `exit_bare`.
        let bodyconst = bodyconst_on();
        let mut const_ok = true;
        for &a in resolved.values() {
            if !xmap.contains_key(&a)
                && !xb_local.contains(&a)
                && def_block(pos.func, a).is_some_and(|b| p.body.contains(&b))
            {
                if bodyconst && is_pure_const_def(pos.func, a) {
                    if let Some(c) = remat_pure_const(&mut pos, a) {
                        xmap.insert(a, c);
                    } else {
                        const_ok = false;
                        break;
                    }
                } else {
                    const_ok = false;
                    break;
                }
            }
        }
        let ok = const_ok
            && resolved.values().all(|&a| {
                xmap.contains_key(&a)
                    || xb_local.contains(&a)
                    || !def_block(pos.func, a).is_some_and(|b| p.body.contains(&b))
            });
        if ok {
            let vx = pos.func.dfg.make_block();
            pos.func.layout.insert_block_after(vx, ve);
            let mut cmap: FxHashMap<Value, Value> = FxHashMap::default();
            for i in xb_insts {
                let ni = pos.func.dfg.clone_inst(i);
                // `-g`: the copy is the same source operation.
                pos.func.set_srcloc(ni, pos.func.srcloc(i));
                let olds = pos.func.dfg.inst_results(i).to_vec();
                let news = pos.func.dfg.inst_results(ni).to_vec();
                for (o, n) in olds.into_iter().zip(news) {
                    cmap.insert(o, n);
                }
                pos.func.layout.append_inst(ni, vx);
                let mut data = pos.func.dfg.insts[ni];
                let (cmap_r, xmap_r, resolved_r) = (&cmap, &xmap, &resolved);
                let dfg = &mut pos.func.dfg;
                data.map_values(
                    &mut dfg.value_lists,
                    &mut dfg.jump_tables,
                    &mut dfg.exception_tables,
                    |a| {
                        let a = resolved_r.get(&a).copied().unwrap_or(a);
                        cmap_r
                            .get(&a)
                            .or_else(|| xmap_r.get(&a))
                            .copied()
                            .unwrap_or(a)
                    },
                );
                pos.func.dfg.insts[ni] = data;
            }
            let rem = pos.ins().isub(iters, nmv);
            let z = pos.ins().iconst(iv_ty, 0);
            let c = pos.ins().icmp(IntCC::NotEqual, rem, z);
            pos.ins().brif(c, p.h, &eargs, vx, &[]);
            jumped = true;
        }
    }
    if !jumped {
        pos.ins().jump(p.h, &eargs);
    }
    // vb: unroll groups of the body. Group g's streams are offset g*VF
    // elements ahead; same-stream program order is preserved within each
    // group, and groups advance together (a cross-group read-back hazard
    // would need a store->load distance < VF*unroll, which can't exist:
    // same-stream addresses differ by whole iterations).
    //
    // Early-exit loops put each group in its own block (the fused lane
    // test ends the last one), with an extra tail block for the backedge
    // and one `resume` block that re-enters the scalar loop at the
    // iteration's first lane.
    let mut vbs = vec![vb];
    let mut resume = None;
    if !p.early.is_empty() {
        for _ in 0..unroll {
            let b = pos.func.dfg.make_block();
            pos.func.layout.insert_block_after(b, *vbs.last().unwrap());
            vbs.push(b);
        }
        // The fused lane test branches to a single resume: scalar re-walks
        // from this iteration's first lane and finds the exit itself.
        let r = pos.func.dfg.make_block();
        pos.func.layout.insert_block_after(r, *vbs.last().unwrap());
        resume = Some(r);
        // The probe's own resume sits right after.
        if let Some(pr) = pr {
            pos.func.layout.insert_block_after(pr, r);
        }
    }
    let mut splats: FxHashMap<Value, Value> = FxHashMap::default();
    let mut smemo: FxHashMap<Value, Value> = FxHashMap::default();
    let mut back_accs: Vec<Vec<Value>> = p.reducs.iter().map(|_| Vec::new()).collect();
    let mut bp_masks: Vec<Vec<Value>> = p.reducs.iter().map(|_| Vec::with_capacity(unroll)).collect();
    // Ordered reductions thread one scalar acc through all groups in order.
    let mut ord_accs: Vec<Value> = p
        .reducs
        .iter()
        .enumerate()
        .map(|(k, _)| vaccs[k][0])
        .collect();
    let mut for_prev: Vec<Value> = for_vh.clone();
        // Loads that precede the group's first store hoist into a shared
    // pass: batching `ldr`s across groups lets the CPU overlap their
    // latency (and pairs them for ldp fusion). A load behind a store on
    // the same stream reads back the stored vector — keep its position.
    let first_store = p
        .mems
        .iter()
        .position(|&(i, _)| matches!(pos.func.dfg.insts[i], InstructionData::Store { .. }))
        .unwrap_or(p.mems.len());
    let hoist = p.early.is_empty();
    let mut groups: Vec<(Vec<(Value, i64)>, FxHashMap<Value, Value>)> = Vec::new();
    for g in 0..unroll {
        let mut pos = FuncCursor::new(pos.func).at_bottom(vbs[g.min(vbs.len() - 1)]);
        // Per-stream (base, byte-offset): the base is emitted once per
        // iteration (sharing `iv*rate` across groups), the group shift
        // rides the load/store's immediate operand.
        let mut addrs = Vec::new();
        for (j, s) in p.streams.iter().enumerate() {
            let e = s.eb;
            let (a, off) = if s.direct {
                if s.neg {
                    // Descending pointer iv: the contiguous block ends at
                    // `ivv - g*vf*e`, so load at its lowest address.
                    let c = pos.ins().iconst(iv_ty, -(p.vf - 1) * e);
                    (pos.ins().iadd(ivv, c), -(g as i64) * p.vf * e)
                } else {
                    (ivv, e * p.vf * g as i64)
                }
            } else {
                // Strength-reduced carried base: the group shift rides
                // the load/store's immediate operand. Descending bases
                // are anchored at the unroll block's lowest byte, so
                // group offsets count up from there. A lane-gather stream
                // shifts `stride` elements per iteration.
                let a = sr_ptrs[j].unwrap();
                let off = if s.neg {
                    (unroll as i64 - 1 - g as i64) * p.vf * e
                } else {
                    (g as i64) * p.vf * e * s.stride
                };
                (a, off)
            };
            addrs.push((a, off));
        }
        groups.push((addrs, FxHashMap::default()));
    }
    if hoist {
        // Loads inst-major: all unroll groups of one memory inst emit
        // consecutively, so a stream's group loads land on adjacent
        // addresses next to each other (`ldr [b+k], ldr [b+k+sz]`),
        // which the emit-time `ldp` fusion and post-index writeback
        // sweep can pick up. Lane reversals go in a second pass so a
        // `rev`/`ext` chain doesn't split the load run. All loads here
        // precede `first_store`, and loads commute with each other, so
        // the reorder is unobservable. (`hoist` implies
        // `early.is_empty()`, so `vbs == [vb]`.)
        let mut pos = FuncCursor::new(pos.func).at_bottom(vbs[0]);
        for &(i, j) in &p.mems[..first_store] {
            if let InstructionData::Load { .. } = pos.func.dfg.insts[i] {
                let r = pos.func.dfg.resolve_aliases(pos.func.dfg.first_result(i));
                if !p.can_vec.contains(&r) {
                    continue;
                }
                let mut raws: Vec<(usize, Value)> = Vec::with_capacity(unroll);
                for g in 0..unroll {
                    let (addrs, vmap) = &mut groups[g];
                    if vmap.contains_key(&r) {
                        continue;
                    }
                    let vl = emit_vload(&mut pos, p, j, addrs, true);
                    raws.push((g, vl));
                }
                for (g, vl) in raws {
                    let mut vl = vl;
                    if p.streams[j].neg {
                        vl = vreverse(&mut pos, p, vl);
                    }
                    groups[g].1.insert(r, vl);
                }
            }
        }
    }
    // When every load precedes the first store, store values are pure
    // computation on the hoisted loads — compute them all, then issue the
    // stores consecutively in the tail so `str` pairs stay adjacent
    // (stp-fusible) across all unrolled groups.
    let batch_stores = hoist
        && !p.mems[first_store..]
            .iter()
            .any(|&(i, _)| matches!(pos.func.dfg.insts[i], InstructionData::Load { .. }));
    let mut pending_stores: Vec<(usize, Value, Value, i64)> = Vec::new();
    if pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::loopvec", "loopvec {}: hoist={hoist} batch={batch_stores} first_store={first_store} mems={:?}",
                pos.func.name,
                p.mems
                    .iter()
                    .map(|&(i, j)| (pos.func.dfg.insts[i].opcode(), j))
                    .collect::<Vec<_>>()
            )
        };
    }
    // Lane-wise early-exit checks accumulate across all groups into
    // `exit_accs` — see the fused test emitted at the last group below.
    let mut exit_accs: Vec<Value> = Vec::new();
    // Per-group lane-ok mask (one mask type of `vf` lanes), for the exact
    // resume lane.
    let mut group_oks: Vec<Value> = Vec::new();
    let mut exact = !p.early.is_empty() && crate::env_is("PLIRON_VEC_EXACT", "1");
    for g in 0..unroll {
        let (addrs, mut vmap) = core::mem::take(&mut groups[g]);
        let mut ig_pend: FxHashMap<usize, Vec<Option<Value>>> = FxHashMap::default();
        let mut pos = FuncCursor::new(pos.func).at_bottom(vbs[g.min(vbs.len() - 1)]);
        // iv-stream lanes: the group's first scalar iv is `ivv +
        // g*vf*step`; lane k adds `k*step` via the iota vconst. Carried
        // iv-affine params cover `p.iv` itself when it qualified — the
        // splat+iota seed is skipped then.
        let iv_carried = p.iv_affines.iter().any(|a| a.res == p.iv);
        if let Some(iota) = iota
            && !iv_carried
        {
            let wg = if g == 0 {
                ivv
            } else {
                let c = pos.ins().iconst(iv_ty, g as i64 * p.vf * p.step);
                pos.ins().iadd(ivv, c)
            };
            let sp = pos.ins().splat(p.vt, wg);
            vmap.insert(p.iv, pos.ins().iadd(sp, iota));
        }
        // Carried affines: group g's vector is the header param plus
        // `coeff*g*vf*step` splatted (a `cb` constant).
        for (ai, a) in p.iv_affines.iter().enumerate() {
            let w = wparams[ai];
            let wg = if g == 0 {
                w
            } else {
                pos.ins().iadd(w, aff_gstep[ai][g - 1])
            };
            vmap.insert(a.res, wg);
        }
        // First-order recurrences: compute `v_next` (pure current-iteration
        // lanes, using hoisted loads already in `vmap`), shift in `for_prev`'s
        // last lane so lane `k` sees `next[k-1]` (lane 0 sees `prev[vf-1]`),
        // then bind `fp.param` and `fp.next` before stores and reductions.
        for (fi, fp) in p.for_params.iter().enumerate() {
            let v_next = emit_val(
                &mut pos,
                p,
                &mut vmap,
                &mut splats,
                &mut smemo,
                &addrs,
                fp.next,
                0,
            );
            let v_cur = shift_in_prev(&mut pos, p.vt, for_prev[fi], v_next);
            vmap.insert(fp.param, v_cur);
            vmap.insert(fp.next, v_next);
            for_prev[fi] = v_next;
        }
        // Loads eagerly in program order: a `store; load` pair on one
        // stream reads back the stored vector, so ordering is observable.
        for &(i, j) in &p.mems {
            match pos.func.dfg.insts[i] {
                InstructionData::Load { .. } => {
                    let r = pos.func.dfg.resolve_aliases(pos.func.dfg.first_result(i));
                    if p.can_vec.contains(&r) && !vmap.contains_key(&r) {
                        let vl = emit_vload(&mut pos, p, j, &addrs, false);
                        vmap.insert(r, vl);
                    }
                }
                InstructionData::Store { args, .. } => {
                    let narrow = (p.mixed && p.streams[j].eb < i64::from(p.elem.bytes()))
                        .then(|| narrow_store_src(pos.func, args[0]))
                        .flatten();
                    let mut vv = emit_val(
                        &mut pos,
                        p,
                        &mut vmap,
                        &mut splats,
                        &mut smemo,
                        &addrs,
                        narrow.unwrap_or(args[0]),
                        0,
                    );
                    if narrow.is_some() {
                        vv = narrow_lanes(&mut pos, vv, p.streams[j].eb, p.vf);
                    }
                    if p.streams[j].neg {
                        vv = vreverse(&mut pos, p, vv);
                    }
                    if let Some((gi, f)) = p.ig_of[j]
                        && p.igroups[gi].store
                    {
                        // Interleave group: hold the field vector until the
                        // group has all `S`, then store `S` vectors whose lane
                        // `k` of vector `m` is element `m*vf + k`: field
                        // `(m*vf + k) % S` of lane `(m*vf + k) / S`.
                        let g = &p.igroups[gi];
                        let pend = ig_pend.entry(gi).or_insert_with(|| vec![None; g.s as usize]);
                        pend[f as usize] = Some(vv);
                        if pend.iter().all(Option::is_some) {
                            let fv: Vec<Value> = pend.iter().map(|v| v.unwrap()).collect();
                            ig_pend.remove(&gi);
                            let vt = pos.func.dfg.value_type(fv[0]);
                            let j0 = g.fields[0].0;
                            let (a, off) = addrs[j0];
                            for m in 0..g.s {
                                let lanes: Vec<(Value, u8)> = (0..p.vf)
                                    .map(|k| {
                                        let e = m * p.vf + k;
                                        let (src, l) = (fv[(e % g.s) as usize], (e / g.s) as u8);
                                        match p.lanemap.borrow().get(&src) {
                                            Some(ls) => ls[usize::from(l)],
                                            None => (src, l),
                                        }
                                    })
                                    .collect();
                                let ov = build_lanes(&mut pos, vt, &lanes);
                                if batch_stores {
                                    pending_stores.push((j0, ov, a, off + m * 16));
                                } else {
                                    pos.ins().store(MemFlagsData::new().with_notrap(), ov, a, (off + m * 16) as i32);
                                }
                            }
                        }
                    } else if batch_stores {
                        pending_stores.push((j, vv, addrs[j].0, addrs[j].1));
                    } else {
                        pos.ins().store(
                            MemFlagsData::new().with_notrap(),
                            vv,
                            addrs[j].0,
                            addrs[j].1 as i32,
                        );
                    }
                }
                _ => unreachable!(),
            }
        }
        // Lane-wise early-exit checks: early-exit loops are pure scans
        // (no stores, no reductions), so every group's checks defer to one
        // fused test at the last group. Each check normalizes to a
        // lane-ok mask — `bnot` for exit-on-hit — and `band`-accumulates
        // per mask type; `vall_true` of the whole lot means continue.
        // On a hit the scalar loop resumes at this iteration's first lane
        // and re-finds the exact lane itself — correct for both
        // polarities, and the rare path is just a few extra scalar lanes.
        // (`PLIRON_VEC_EXACT=1`: the resume finds the first failing lane
        // from `group_oks` instead, see the resume block.)
        let gaccs = early_masks(&mut pos, p, &mut vmap, &mut splats, &mut smemo, &addrs);
        for &m in &gaccs {
            band_acc(&mut pos, &mut exit_accs, m);
        }
        match gaccs[..] {
            [m] if pos.func.dfg.value_type(m).lane_count() as i64 == p.vf => group_oks.push(m),
            _ => exact = false,
        }
        if !p.early.is_empty() {
            if g + 1 == unroll {
                let mut ok = pos.ins().vall_true(exit_accs[0]);
                for &a in &exit_accs[1..] {
                    let t = pos.ins().vall_true(a);
                    ok = pos.ins().band(ok, t);
                }
                pos.ins().brif(ok, vbs[unroll], &[], resume.unwrap(), &[]);
            } else {
                pos.ins().jump(vbs[g + 1], &[]);
            }
        }
        // vacc = vacc ⊕ delta per group; deltas come after the group's
        // memory ops so their loads are already in `vmap`.
        for (k, r) in p.reducs.iter().enumerate() {
            if r.ordered {
                // `fadd`/`fmul` can't reassociate: keep the scalar acc and
                // fold each lane in iteration order. Loads and the delta
                // still vectorize; only the combine serializes.
                let vd = emit_val(
                    &mut pos,
                    p,
                    &mut vmap,
                    &mut splats,
                    &mut smemo,
                    &addrs,
                    r.delta,
                    0,
                );
                if r.last {
                    // The group's last element is the newest value.
                    ord_accs[k] = pos.ins().extractlane(vd, (p.vf - 1) as u8);
                    continue;
                }
                if let Some(rhs) = r.fma_rhs {
                    let vb = emit_val(
                        &mut pos,
                        p,
                        &mut vmap,
                        &mut splats,
                        &mut smemo,
                        &addrs,
                        rhs,
                        0,
                    );
                    let mut acc = ord_accs[k];
                    for l in 0..p.vf {
                        let la = pos.ins().extractlane(vd, l as u8);
                        let lb = pos.ins().extractlane(vb, l as u8);
                        acc = pos.ins().fma(la, lb, acc);
                    }
                    ord_accs[k] = acc;
                    continue;
                }
                let mut acc = ord_accs[k];
                for l in 0..p.vf {
                    let lane = pos.ins().extractlane(vd, l as u8);
                    acc = red_emit(&mut pos, r.op, acc, lane);
                }
                ord_accs[k] = acc;
                continue;
            }
            // A conditional update masks its delta: `d & mask`, applied at
            // element lanes — before any widening (`widen(d & m)` sums the
            // kept lanes; `(a & m) * b` zeroes the dropped products).
            let mask = |pos: &mut FuncCursor,
                        vmap: &mut FxHashMap<Value, Value>,
                        splats: &mut FxHashMap<Value, Value>,
                        smemo: &mut FxHashMap<Value, Value>,
                        addrs: &[(Value, i64)],
                        v: Value|
             -> Value {
                let Some(cd) = &r.cond else { return v };
                let m = emit_mask(pos, p, vmap, splats, smemo, addrs, cd);
                pos.ins().band(v, m)
            };
            if let Some(bp) = &r.bitpack {
                let mut v = emit_val(
                    &mut pos,
                    p,
                    &mut vmap,
                    &mut splats,
                    &mut smemo,
                    &addrs,
                    r.delta,
                    0,
                );
                if !bp.is_mask {
                    let m_elem = p.elem.as_int();
                    let m_vt = m_elem.by(p.vf as u32).unwrap();
                    let one = pos.ins().iconst(m_elem, 1);
                    let ones = pos.ins().splat(m_vt, one);
                    v = pos.ins().band(v, ones);
                    v = pos.ins().ineg(v);
                }
                v = mask(&mut pos, &mut vmap, &mut splats, &mut smemo, &addrs, v);
                bp_masks[k].push(v);
                continue;
            }
            let sp = splits[k];
            let accs = &vaccs[k][g * sp..(g + 1) * sp];
            // A widening iadd reduction chains the widened halves onto the
            // accs directly (`uaddw`/`saddw` fold). Its scalar `band` mask is
            // applied at element lanes first: `sum((x as wide) & k)` is not
            // `(sum(x as wide)) & k`, and the widening tree starts summing
            // adjacent lanes immediately.
            if let Some(Widen::Add { signed, mask: cmask }) = &r.widen {
                let mut v = emit_val(
                    &mut pos,
                    p,
                    &mut vmap,
                    &mut splats,
                    &mut smemo,
                    &addrs,
                    r.delta,
                    0,
                );
                v = mask(&mut pos, &mut vmap, &mut splats, &mut smemo, &addrs, v);
                if let Some(k) = cmask {
                    // Only the element-width low bits participate after the
                    // analysis above. Materialize them in iconst's canonical
                    // sign-extended form; the wide mask's upper bits must not
                    // leak into a narrow `iconst` immediate.
                    let ebits = p.elem.bits();
                    debug_assert!(ebits < 64);
                    let emask = (1u64 << ebits) - 1;
                    let mut ke = (*k as u64) & emask;
                    if ke & (1u64 << (ebits - 1)) != 0 {
                        ke |= !emask;
                    }
                    let kk = pos.ins().iconst(p.elem, ke as i64);
                    let sp = pos.ins().splat(p.vt, kk);
                    v = pos.ins().band(v, sp);
                }
                let (lo, hi) =
                    widen_vec_into(&mut pos, *signed, v, r.aty, accs.try_into().unwrap(), x64);
                back_accs[k].push(lo);
                back_accs[k].push(hi);
                continue;
            }
            // `cnt += (pred as i64)`: `band 1` normalizes 0/-1 mask lanes
            // to 0/1, then the unsigned widening sum counts them —
            // aarch64 folds the chain to `cmXX` + `uaddlp`.
            if matches!(r.widen, Some(Widen::Cnt)) {
                let mut v = emit_val(
                    &mut pos,
                    p,
                    &mut vmap,
                    &mut splats,
                    &mut smemo,
                    &addrs,
                    r.delta,
                    0,
                );
                v = mask(&mut pos, &mut vmap, &mut splats, &mut smemo, &addrs, v);
                let one = pos.ins().iconst(p.elem, 1);
                let ones = pos.ins().splat(p.vt, one);
                let v = pos.ins().band(v, ones);
                let (lo, hi) =
                    widen_vec_into(&mut pos, false, v, r.aty, accs.try_into().unwrap(), x64);
                back_accs[k].push(lo);
                back_accs[k].push(hi);
                continue;
            }
            if let Some(Widen::Mul { sa, sb, a, b, .. }) = &r.widen {
                let mut av = emit_val(
                    &mut pos,
                    p,
                    &mut vmap,
                    &mut splats,
                    &mut smemo,
                    &addrs,
                    *a,
                    0,
                );
                av = mask(&mut pos, &mut vmap, &mut splats, &mut smemo, &addrs, av);
                let bv = emit_val(
                    &mut pos,
                    p,
                    &mut vmap,
                    &mut splats,
                    &mut smemo,
                    &addrs,
                    *b,
                    0,
                );
                back_accs[k].extend(widen_mul(&mut pos, *sa, *sb, av, bv, r.aty, accs));
                continue;
            }
            let acc = accs[0];
            debug_assert!(r.widen.is_none(), "all widening forms are handled above");
            let mut vd = emit_val(
                &mut pos,
                p,
                &mut vmap,
                &mut splats,
                &mut smemo,
                &addrs,
                r.delta,
                0,
            );
            vd = mask(&mut pos, &mut vmap, &mut splats, &mut smemo, &addrs, vd);
            back_accs[k].push(red_emit(&mut pos, r.op, acc, vd));
        }
    }
    let mut pos = FuncCursor::new(pos.func).at_bottom(*vbs.last().unwrap());
    // Finish bit-packing reductions once across all unroll groups: pack
    // `W = vf * unroll` mask bits into `r.vty()`, shift into position by
    // the iteration's base shift, and OR into the single vector acc.
    for (k, r) in p.reducs.iter().enumerate() {
        let Some(bp) = &r.bitpack else { continue };
        let m_elem = p.elem.as_int();
        let t = pack_masks_to_vec(
            &mut pos,
            &bp_masks[k],
            m_elem,
            r.aty,
            bp.dir,
            &bp_wconsts[k],
        );
        let s_cur = if bp.is_iv { ivv } else { bp_shifts[k].unwrap() };
        let t_sh = if bp_aligned[k] {
            pos.ins().ishl(t, s_cur)
        } else {
            let shl = pos.ins().ishl(t, s_cur);
            let neg_s = pos.ins().ineg(s_cur);
            let shr = pos.ins().ushr(t, neg_s);
            pos.ins().bor(shl, shr)
        };
        let next_acc = pos.ins().bor(vaccs[k][0], t_sh);
        back_accs[k].push(next_acc);
    }
    // Group each stream's stores consecutively (stable within a stream):
    // the lo/hi interleave produced by program order measurably stalls
    // store drain on converging streams (the `slice::reverse` swap loop),
    // and same-stream adjacency is what `stp` pair fusion needs on
    // aarch64. Streams were proven disjoint at plan time, so reordering
    // stores across streams is unobservable.
    pending_stores.sort_by_key(|&(j, ..)| j);
    for (_, vv, a, off) in pending_stores {
        pos.ins()
            .store(MemFlagsData::new().with_notrap(), vv, a, off as i32);
    }
    let k = pos.ins().iconst(iv_ty, p.step * p.vf * unroll as i64);
    let iv2 = if countdown {
        pos.ins().isub(ivv, k)
    } else {
        pos.ins().iadd(ivv, k)
    };
    let mut back: Vec<Value> = vec![iv2, endv, nm];
    for (i, accs) in back_accs.iter_mut().enumerate() {
        if p.reducs[i].ordered {
            accs.push(ord_accs[i]);
        }
    }
    for accs in &back_accs {
        back.extend(accs);
    }
    // Step the strength-reduced stream bases: ±vf*unroll elements per
    // vector iteration.
    for (j, s) in p.streams.iter().enumerate() {
        if s.direct {
            continue;
        }
        let c = pos.ins().iconst(pty, sr_steps[j]);
        back.push(pos.ins().iadd(sr_ptrs[j].unwrap(), c));
    }
    // Step the carried iv-affine vectors: coeff*unroll*vf*step per
    // outer iteration.
    for (ai, _) in p.iv_affines.iter().enumerate() {
        back.push(pos.ins().iadd(wparams[ai], aff_bstep[ai]));
    }
    // Step the carried bit-pack shift counters: dir*vf*unroll per iteration.
    for (k, r) in p.reducs.iter().enumerate() {
        if let Some(bp) = &r.bitpack
            && let Some(sp) = bp_shifts[k]
        {
            back.push(pos.ins().iadd_imm_s(sp, bp.dir * bp_w));
        }
    }
    // Carry the last group's first-order recurrence vectors to the next iter.
    back.extend(&for_prev);
    let bargs: Vec<BlockArg> = back.iter().map(|&v| BlockArg::Value(v)).collect();
    let latch = pos.ins().jump(vh, &bargs);
    // `PLIRON_VEC_ONETRIP=1`: a constant trip that is exactly one vector
    // iteration (png's `chunks_exact(32)` filters: 32 bytes, two 16-byte
    // vectors) runs the body once, straight from `vh` to `ve`, instead of
    // keeping a loop whose second header visit always exits. Only when
    // nothing past the body reads a header param the back edge changes
    // (no reductions, no early-exit resume, no carried vectors).
    if onetrip_on()
        && countdown
        && p.reducs.is_empty()
        && p.for_params.is_empty()
        && resume.is_none()
        && p.iv_affines.is_empty()
        && let Some(t) = trip_eval(pos.func, &p.iters)
        && t > 0
    {
        let k = p.vf * unroll as i64;
        let full_floor = (!p.post_tested || p.exit_bare.is_some()) && !p.keep_last;
        let base = if full_floor { t } else { t - 1 };
        let changed: Vec<Value> = pos
            .func
            .dfg
            .block_params(vh)
            .iter()
            .zip(&back)
            .filter(|(pv, bv)| pos.func.dfg.resolve_aliases(**bv) != **pv)
            .map(|(pv, _)| *pv)
            .collect();
        let inside: FxHashSet<Block> = vbs.iter().copied().chain([vh]).collect();
        let outside_use = pos.func.layout.blocks().filter(|b| !inside.contains(b)).any(|b| {
            pos.func.layout.block_insts(b).any(|i| {
                pos.func.dfg.inst_values(i).any(|v| changed.contains(&pos.func.dfg.resolve_aliases(v)))
            })
        });
        if base & -k == k && !outside_use {
            pos.func.replace(vh_br).jump(vb, &[]);
            pos.func.replace(latch).jump(ve, &[]);
        }
    }
    // Resume block: re-enter the scalar loop at the iteration's first
    // lane (`ivv`). `Step` params advance s per elapsed iteration —
    // `iters = (ivv - iv0) / step` (`ivv` is in iv units; for a pointer iv
    // `step` is the per-iteration byte advance).
    // With `PLIRON_VEC_EXACT=1` it re-enters at the first failing lane
    // instead (`ivv + lane*step`), so a hit deep in the 64-byte window is
    // not walked again lane by lane.
    if let Some(r) = resume {
        let mut pos = FuncCursor::new(pos.func).at_bottom(r);
        let lane = (exact && group_oks.len() == unroll)
            .then(|| exact_lane(&mut pos, r, &group_oks, p.vf, iv_ty));
        resume_args(&mut pos, p, iv_ty, ivv, lane);
    }
    // `vb0` (`PLIRON_VECPROBE`): group 0's lane test, peeled ahead of the
    // loop — a search loop's hit often lands in the first vector group,
    // and paying the whole first window's test (~40 instructions) plus
    // the vector loop's entry (trip rounding, splats, carried bases)
    // where the scalar loop pays ~15 was the `PLIRON_JTVEC` regression.
    // The peeled test is the same lane-mask emission the groups use,
    // over the iteration-0 stream bases, restricted to group 0: on a
    // hit `pr` re-enters the scalar loop at the exact failing lane (or
    // `iv0`), on all-ok the vector loop starts at iteration 0 —
    // re-testing group 0 is wasted work but the window test is pure
    // loads and compares, which is the same assumption the exact-lane
    // resume already makes when it scans past the failing lane.
    if let (Some(vb0), Some(pr)) = (vb0, pr) {
        let mut pos = FuncCursor::new(pos.func).at_bottom(vb0);
        let mut splats: FxHashMap<Value, Value> = FxHashMap::default();
        let mut smemo: FxHashMap<Value, Value> = FxHashMap::default();
        let mut paccs: Vec<Value> = Vec::new();
        let mut poks: Vec<Value> = Vec::new();
        let mut pexact = true;
        {
            let mut addrs = Vec::new();
            for (j, s) in p.streams.iter().enumerate() {
                let e = s.eb;
                let (a, off) = if s.direct {
                    if s.neg {
                        let c = pos.ins().iconst(iv_ty, -(p.vf - 1) * e);
                        (pos.ins().iadd(p.iv0, c), 0)
                    } else {
                        (p.iv0, 0)
                    }
                } else {
                    let a = srbases[j].unwrap();
                    let off = if s.neg {
                        (unroll as i64 - 1) * p.vf * e
                    } else {
                        0
                    };
                    (a, off)
                };
                addrs.push((a, off));
            }
            let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
            let iv_carried = p.iv_affines.iter().any(|a| a.res == p.iv);
            if let Some(iota) = iota
                && !iv_carried
            {
                let sp = pos.ins().splat(p.vt, p.iv0);
                vmap.insert(p.iv, pos.ins().iadd(sp, iota));
            }
            for (ai, a) in p.iv_affines.iter().enumerate() {
                vmap.insert(a.res, w0s[ai]);
            }
            let gaccs = early_masks(&mut pos, p, &mut vmap, &mut splats, &mut smemo, &addrs);
            for &m in &gaccs {
                band_acc(&mut pos, &mut paccs, m);
            }
            match gaccs[..] {
                [m] if pos.func.dfg.value_type(m).lane_count() as i64 == p.vf => poks.push(m),
                _ => pexact = false,
            }
        }
        let mut ok = pos.ins().vall_true(paccs[0]);
        for &a in &paccs[1..] {
            let t = pos.ins().vall_true(a);
            ok = pos.ins().band(ok, t);
        }
        // All-ok: enter `vh` at iteration 0 with `cb`'s entry args (the
        // loop re-tests group 0 — pure, see above).
        let v_args: Vec<BlockArg> =
            v_arg_vals.iter().map(|&v| BlockArg::Value(v)).collect();
        pos.ins().brif(ok, vh, &v_args, pr, &[]);
        // `pr`: the probe's resume — same re-entry as the loop's resume
        // block, based at `iv0` with the probe's own lane masks.
        let mut pos = FuncCursor::new(pos.func).at_bottom(pr);
        let lane = (pexact && crate::env_is("PLIRON_VEC_EXACT", "1"))
            .then(|| exact_lane(&mut pos, pr, &poks, p.vf, iv_ty));
        resume_args(&mut pos, p, iv_ty, p.iv0, lane);
    }
}

/// Read-only parameters for [`wants_loop`] queries made by other loop passes
/// (such as `unroll`) before flattening a loop.
pub struct VecProbe<'a> {
    pub noalias: &'a FxHashSet<Value>,
    pub fname: &'a str,
    pub cmp64: bool,
    pub x64: bool,
    pub wc: WideCaps,
    /// When `true` (pre-`egraph` callers such as `s_unroll`), also defer
    /// loops that satisfy [`may_vectorize`] so `clifpeep`/`egraph`/`bcheck`
    /// can normalize them before `loopvec` decides.
    pub defer_pre_egraph: bool,
}

fn plan_with_band1(
    func: &Function,
    ps: &VMap<Value>,
    facts: &proots::Facts,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    noalias: &FxHashSet<Value>,
    fname: &str,
    cmp64: bool,
    x64: bool,
    wc: WideCaps,
) -> Option<Plan> {
    let base_unroll = if wc.unroll > 0 { wc.unroll } else { UNROLL };
    plan(
        func, ps, facts, cfg, dt, la, lp, noalias, fname, cmp64, x64, wc, base_unroll,
    )
    .or_else(|| {
        if crate::env_is("PLIRON_LOOPVEC_BAND1", "1") {
            let p = plan(
                func, ps, facts, cfg, dt, la, lp, noalias, fname, cmp64, x64, wc, 1,
            )?;
            p.reducs.iter().any(|r| r.post_mask == Some(1)).then_some(p)
        } else {
            None
        }
    })
}

/// Ask `loopvec` whether it could vectorize the natural loop headed at
/// `header` using the same [`plan_with_band1`] analysis as [`run`].
pub fn wants_loop(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    header: Block,
    probe: &VecProbe<'_>,
) -> bool {
    let mut la = LoopAnalysis::new();
    la.compute(func, cfg, dt);
    let Some(lp) = la.loops().find(|&l| la.loop_header(l) == header) else {
        return false;
    };
    let facts = proots::facts_cfg(func, cfg);
    let ps = proots::alias_of(&facts);
    plan_with_band1(
        func,
        &ps,
        &facts,
        cfg,
        dt,
        &la,
        lp,
        probe.noalias,
        probe.fname,
        probe.cmp64,
        probe.x64,
        probe.wc,
    )
    .is_some()
}

/// Conservative pre-`egraph` check for callers (such as `s_unroll`) that run
/// before `clifpeep`/`egraph`/`indvars`/`bcheck` normalize a loop into the
/// shape [`wants_loop`] expects.
///
/// Returns `true` only for small, innermost, call-free, non-atomic, `notrap`
/// loops without `fdiv`/`sqrt`/`div`/`rem`/`i128`, without indirect (loaded)
/// addresses or non-unit-stride `imul` address scaling, without stores mixed
/// with early exits, and with at least one non-stack-slot scalar load or store
/// and no stack-slot stores (preserving early unrolling for fixed-size stack
/// arrays like `md5`'s `[u32; 16]`).
pub fn may_vectorize(
    func: &Function,
    dt: &DominatorTree,
    header: Block,
    body: &FxHashSet<Block>,
) -> bool {
    if body.is_empty() || body.len() > 8 {
        return false;
    }
    // Reject nested loops and count exit blocks inside `body`.
    let mut exits = 0usize;
    for &b in body {
        if let Some(t) = func.layout.last_inst(b) {
            let mut leaves = false;
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let s = bc.block(&func.dfg.value_lists);
                if body.contains(&s) {
                    if s != header && dt.block_dominates(s, b) {
                        return false;
                    }
                } else {
                    leaves = true;
                }
            }
            if leaves {
                exits += 1;
            }
        }
    }
    let is_stack_ptr = |mut v: Value| -> bool {
        for _ in 0..8 {
            v = func.dfg.resolve_aliases(v);
            let Some(i) = func.dfg.value_def(v).inst() else {
                return false;
            };
            match func.dfg.insts[i] {
                d if d.opcode() == Opcode::StackAddr => return true,
                InstructionData::Binary {
                    opcode: Opcode::Iadd | Opcode::Isub,
                    args: [a, b],
                } => {
                    if func
                        .dfg
                        .value_def(func.dfg.resolve_aliases(a))
                        .inst()
                        .is_some_and(|di| func.dfg.insts[di].opcode() == Opcode::StackAddr)
                    {
                        return true;
                    }
                    if func
                        .dfg
                        .value_def(func.dfg.resolve_aliases(b))
                        .inst()
                        .is_some_and(|di| func.dfg.insts[di].opcode() == Opcode::StackAddr)
                    {
                        return true;
                    }
                    v = a;
                }
                _ => return false,
            }
        }
        false
    };
    let in_body_inst = |i: Inst| func.layout.inst_block(i).is_some_and(|b| body.contains(&b));
    let is_load_op = |op: Opcode| {
        matches!(
            op,
            Opcode::Load
                | Opcode::Sload8
                | Opcode::Uload8
                | Opcode::Sload16
                | Opcode::Uload16
                | Opcode::Sload32
                | Opcode::Uload32
        )
    };
    // Reject gather/indirect addresses (depending on an in-body load) and
    // non-unit-stride `imul(idx, C)` scaling (`C != 1 && C != elem_bytes`).
    let addr_ok = |root: Value, elem_bytes: i64| -> bool {
        let mut stack = vec![(root, 0u8)];
        while let Some((mut v, depth)) = stack.pop() {
            if depth >= 6 {
                return true;
            }
            v = func.dfg.resolve_aliases(v);
            let Some(i) = func.dfg.value_def(v).inst() else {
                // Reject interior block params used as load/store addresses
                // (e.g. `ptr::swap` loops before `clifpeep` forwards params).
                if let ValueDef::Param(pb, _) = func.dfg.value_def(v)
                    && pb != header
                    && body.contains(&pb)
                {
                    return false;
                }
                continue;
            };
            if !in_body_inst(i) {
                continue;
            }
            let d = func.dfg.insts[i];
            let op = d.opcode();
            if is_load_op(op) {
                return false;
            }
            match d {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, .. } => continue,
                InstructionData::Binary {
                    opcode: Opcode::Iadd | Opcode::Isub,
                    args: [a, b],
                } => {
                    stack.push((a, depth + 1));
                    stack.push((b, depth + 1));
                }
                InstructionData::Binary {
                    opcode: Opcode::Imul,
                    args: [a, b],
                } => {
                    if let Some(k) = iconst(func, b)
                        && (k == 1 || k == elem_bytes)
                    {
                        stack.push((a, depth + 1));
                    } else if let Some(k) = iconst(func, a)
                        && (k == 1 || k == elem_bytes)
                    {
                        stack.push((b, depth + 1));
                    } else {
                        return false;
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    args: [a, b],
                } => {
                    match iconst(func, b) {
                        Some(sh) if (0..=3).contains(&sh) && (1i64 << sh) == elem_bytes => {
                            stack.push((a, depth + 1));
                        }
                        _ => return false,
                    }
                }
                _ => return false,
            }
        }
        true
    };
    let mut mem = false;
    let mut stores = 0usize;
    for &b in body {
        for i in func.layout.block_insts(b) {
            let d = func.dfg.insts[i];
            let op = d.opcode();
            if op.is_call()
                || matches!(
                    op,
                    Opcode::BlackBox
                        | Opcode::AtomicRmw
                        | Opcode::AtomicCas
                        | Opcode::AtomicLoad
                        | Opcode::AtomicStore
                        | Opcode::Fence
                        | Opcode::Trap
                        | Opcode::Fdiv
                        | Opcode::Sqrt
                        | Opcode::Sdiv
                        | Opcode::Udiv
                        | Opcode::Srem
                        | Opcode::Urem
                )
            {
                return false;
            }
            if func
                .dfg
                .inst_results(i)
                .iter()
                .any(|&r| func.dfg.value_type(r).bits() == 128)
                || func
                    .dfg
                    .inst_args(i)
                    .iter()
                    .any(|&a| func.dfg.value_type(a).bits() == 128)
            {
                return false;
            }
            if d.memflags().is_some() && !loadfwd::notrap(func, i) {
                return false;
            }
            if is_load_op(op) {
                let ty = func.dfg.value_type(func.dfg.first_result(i));
                if ty.is_vector() || ty.bits() > 64 {
                    return false;
                }
                let ptr = func.dfg.inst_args(i)[0];
                if !is_stack_ptr(ptr) {
                    if !addr_ok(ptr, ty.bytes() as i64) {
                        return false;
                    }
                    mem = true;
                }
            } else if matches!(
                op,
                Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32
            ) {
                let args = func.dfg.inst_args(i);
                let ty = func.dfg.value_type(args[0]);
                if ty.is_vector() || ty.bits() > 64 {
                    return false;
                }
                if is_stack_ptr(args[1]) {
                    return false;
                }
                if !addr_ok(args[1], ty.bytes() as i64) {
                    return false;
                }
                stores += 1;
                mem = true;
            }
        }
    }
    if stores > 0 && exits > 1 {
        return false;
    }
    mem
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    fname: &str,
    noalias: &FxHashSet<Value>,
    tcfg: cranelift_codegen::isa::TargetFrontendConfig,
    simd: bool,
    x64: bool,
    cmp64: bool,
    prof: &FxHashMap<Block, u64>,
    wc: WideCaps,
) -> usize {
    if !simd {
        return 0;
    }
    // PGO ablation: PLIRON_PGO_LOOP=0 blinds all profile reads.
    let empty_prof = FxHashMap::default();
    let prof: &FxHashMap<Block, u64> = if crate::pass_enabled("PLIRON_PGO_LOOP") {
        prof
    } else {
        &empty_prof
    };
    // Bisection gate: PLIRON_VEC_SKIP=foo,bar skips vectorizing matching fns.
    if let Some(skip) = crate::env_get("PLIRON_VEC_SKIP")
        && !skip.is_empty()
        && skip.split(',').any(|s| fname.contains(&*s))
    {
        return 0;
    }
    let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
    // Deepest-first: parent loops always fail `gather`'s innermost check,
    // so iterating them first would just burn the MAX_LOOPS budget.
    let loops = deepest_first(&la);
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::loopvec", tracing::Level::DEBUG);
    let pty = tcfg.pointer_type();
    let mut n = 0;
    let mut done: Vec<Block> = Vec::new();
    let max_loops = crate::env_get("PLIRON_LOOPVEC_LOOPS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(MAX_LOOPS);
    let max_conv = crate::env_get("PLIRON_LOOPVEC_CONV")
        .and_then(|s| s.parse().ok())
        .unwrap_or(MAX_CONV);
    let mut cached_fp: Option<(proots::Facts, VMap<Value>)> = None;
    for lp in loops.into_iter().take(max_loops) {
        // PGO: measured-dead loop — vector clones are pure code size.
        if prof.get(&la.loop_header(lp)) == Some(&0) {
            continue;
        }
        // `facts_cfg` and `alias_of` are whole-function analyses; compute
        // once per unchanged `func`/`cfg` instead of once per loop.
        let (facts, ps) = cached_fp.get_or_insert_with(|| {
            let facts = proots::facts_cfg(func, &cfg);
            let ps = proots::alias_of(&facts);
            (facts, ps)
        });
        let Some(mut p) = plan_with_band1(
            func, ps, facts, &cfg, &dt, &la, lp, noalias, fname, cmp64, x64, wc,
        ) else {
            continue;
        };
        // `PLIRON_VEC_XLCSSA=1` (opt-in): a post-tested constant-trip loop
        // whose counting exit reaches a dedicated exit block `xb` (no params)
        // can still fail `exit_bare` when a later block uses an in-body
        // reduction/latch value (preventing cloning `xb`). When the trip is
        // an exact multiple of `vf * unroll` and `xb` dominates every outside
        // use of in-body values, LCSSA-closing `xb` turns those uses into
        // `xb` block params so `XARGS` below splits the edge and the vector
        // loop consumes all `iters` with zero scalar epilogue.
        if p.post_tested
            && p.exit_bare.is_none()
            && xargs_on()
            && xlcssa_on()
            && trip_eval(func, &p.iters)
                .is_some_and(|t| t > 0 && t % (p.vf * p.unroll as i64) == 0)
            && edge_args(func, p.exit_edge).is_empty()
        {
            let _ = lcssa_close_exit(func, &cfg, &dt, &p);
        }
        // `PLIRON_VEC_XARGS=1` (opt-in): a post-tested loop whose counting
        // exit passes args (an inner loop jumping back to its outer loop's
        // header) gets no exit-skip, so its vector count leaves the last
        // group to the scalar epilogue: a 32-trip `chunks_exact(32)` loop
        // ran no vector group at all. Split the edge so the exit is
        // arg-free and plan again; the landing block only jumps on.
        if p.post_tested
            && p.exit_bare.is_none()
            && xargs_on()
            // A constant trip, where the last group is known to be whole
            // or not; a runtime trip pays the skip test for an exit that
            // rarely lands on a group boundary.
            && trip_eval(func, &p.iters).is_some_and(|t| t >= p.vf * p.unroll as i64)
            && !edge_args(func, p.exit_edge).is_empty()
            && crate::licm::split_edge(func, p.exit_edge.inst, p.exit_edge.slot).is_some()
        {
            let h = p.h;
            let cfg2 = ControlFlowGraph::with_function(func);
            let dt2 = DominatorTree::with_function(func, &cfg2);
            let mut la2 = LoopAnalysis::new();
            la2.compute(func, &cfg2, &dt2);
            let Some(lp2) = la2.loops().find(|&l| la2.loop_header(l) == h) else { continue };
            let facts2 = proots::facts_cfg(func, &cfg2);
            let ps2 = proots::alias_of(&facts2);
            let Some(p2) = plan_with_band1(
                func, &ps2, &facts2, &cfg2, &dt2, &la2, lp2, noalias, fname, cmp64, x64, wc,
            ) else {
                continue;
            };
            p = p2;
        }
        if p.has_rev {
            p.rev_imm = Some(func.dfg.immediates.push(rev_mask(p.vt)));
        }
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::loopvec", "vec {:?}: {}x{}", p.h, p.vf, p.elem)
            };
        }
        apply(func, &p, pty, x64);
        cached_fp = None;
        done.push(p.h);
        n += 1;
        if n >= max_conv {
            break;
        }
    }
    // `PLIRON_VEC_REM=1` (opt-in): the scalar loop a conversion keeps runs
    // up to `vf * UNROLL - 1` iterations (63 bytes for `u8`), and every
    // shorter trip count never reaches the vector body at all. Convert that
    // loop once more with one vector per iteration, as LLVM's epilogue
    // vectorization does: `make_ascii_lowercase` on 16..63 bytes was 3.9x to
    // 5.7x LLVM's instructions. One CFG rebuild for all of them.
    if !done.is_empty() && pliron_cfg::env_is("PLIRON_VEC_REM", "1") {
        // The kept loop is entered from the short-trip bypass, the vector
        // loop's resume and its exit-skip: merge them in a preheader so
        // `gather` sees one entry edge. One analysis rebuild per converted
        // loop (at most `MAX_CONV`): a conversion leaves them stale.
        for &h in &done {
            let cfg = ControlFlowGraph::with_function(func);
            let dt = DominatorTree::with_function(func, &cfg);
            let mut la = LoopAnalysis::new();
            la.compute(func, &cfg, &dt);
            let Some(lp) = la.loops().find(|&l| la.loop_header(l) == h) else { continue };
            let entries: Vec<Inst> =
                cfg.pred_iter(h).filter(|pr| !la.is_in_loop(pr.block, lp)).map(|pr| pr.inst).collect();
            let (cfg, dt, la, lp) = if entries.len() > 1 {
                make_preheader(func, h, &entries);
                let cfg = ControlFlowGraph::with_function(func);
                let dt = DominatorTree::with_function(func, &cfg);
                let mut la = LoopAnalysis::new();
                la.compute(func, &cfg, &dt);
                let Some(lp) = la.loops().find(|&l| la.loop_header(l) == h) else { continue };
                (cfg, dt, la, lp)
            } else {
                (cfg, dt, la, lp)
            };
            let facts = proots::facts_cfg(func, &cfg);
            let ps = proots::alias_of(&facts);
            let Some(mut p) = plan(func, &ps, &facts, &cfg, &dt, &la, lp, noalias, fname, cmp64, x64, wc, 1) else {
                continue;
            };
            if p.has_rev {
                p.rev_imm = Some(func.dfg.immediates.push(rev_mask(p.vt)));
            }
            if debug {
                tracing::debug!(target: "pliron::loopvec", "vec rem {:?}: {}x{}", p.h, p.vf, p.elem);
            }
            apply(func, &p, pty, x64);
            n += 1;
        }
    }
    // `PLIRON_VEC_MASKSHL` is in `DEFAULT_ON` (the fold is
    // semantics-equal and linear; `mask*C` covers the `imul` form too).
    // `=0` off.
    if n > 0 && pliron_cfg::env_is("PLIRON_VEC_MASKSHL", "1") {
        fold_mask_shifts(func);
    }
    n
}

/// The per-lane value of a splat integer vector — a `vconst` whose lanes
/// are all equal or a `splat` of an `iconst` — or `None`.
fn splat_const(func: &Function, v: Value) -> Option<u64> {
    let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryConst { opcode: Opcode::Vconst, constant_handle, .. } => {
            let lb = func.dfg.value_type(v).lane_type().bytes() as usize;
            let bytes = func.dfg.constants.get(constant_handle).as_slice();
            let lane = |k: usize| {
                bytes[k * lb..(k + 1) * lb].iter().rev().fold(0u64, |a, &b| (a << 8) | u64::from(b))
            };
            let first = lane(0);
            (1..bytes.len() / lb).all(|k| lane(k) == first).then_some(first)
        }
        InstructionData::Unary { opcode: Opcode::Splat, arg } => {
            iconst(func, arg).map(|k| k as u64)
        }
        _ => None,
    }
}

/// `ishl(band(m, splat 1), k)` with `m` a vector compare (lanes all ones or
/// zero) is `band(m, splat(1 << k))`, and `imul(band(m, splat 1), C)` is
/// `band(m, splat(C))`: one op instead of two per vector. `imul(m, C)` on a
/// bare mask is `band(m, splat(-C))` (`-1 * C` wraps to `0 - C`).
/// `u8::to_ascii_lowercase`'s `is_ascii_uppercase() as u8 * 32` lowered as
/// `cmhi; and #1; shl #5`, LLVM's as `cmhi; and #0x20`. One scan of the
/// function after `loopvec` converted something.
fn fold_mask_shifts(func: &mut Function) {
    // (inst, mask value, per-lane constant of the folded `band`)
    let mut todo: Vec<(Inst, Value, i64)> = Vec::new();
    let is_cmp = |func: &Function, v: Value| {
        func.dfg.value_def(func.dfg.resolve_aliases(v)).inst().is_some_and(|ci| {
            matches!(func.dfg.insts[ci].opcode(), Opcode::Icmp | Opcode::Fcmp)
        })
    };
    // `(m, unit)` when `v` is `band(m, splat 1)` — the 0/1 form of mask `m`.
    let band_mask1 = |func: &Function, v: Value| {
        let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
        let InstructionData::Binary { opcode: Opcode::Band, args: ba } = func.dfg.insts[i] else {
            return None;
        };
        if is_cmp(func, ba[0]) && splat_const(func, ba[1]) == Some(1) {
            Some(ba[0])
        } else if is_cmp(func, ba[1]) && splat_const(func, ba[0]) == Some(1) {
            Some(ba[1])
        } else {
            None
        }
    };
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else { continue };
            let vt = func.dfg.value_type(func.dfg.first_result(i));
            if !vt.is_vector() || !vt.lane_type().is_int() {
                continue;
            }
            let lb = i64::from(vt.lane_bits());
            match opcode {
                Opcode::Ishl => {
                    let Some(k) = iconst(func, args[1]) else { continue };
                    if !(0..lb).contains(&k) {
                        continue;
                    }
                    let Some(m) = band_mask1(func, args[0]) else { continue };
                    todo.push((i, m, 1i64 << k));
                }
                Opcode::Imul => {
                    for (a, b) in [(0, 1), (1, 0)] {
                        let Some(c) = splat_const(func, args[b]) else { continue };
                        if let Some(m) = band_mask1(func, args[a]) {
                            todo.push((i, m, c as i64));
                            break;
                        }
                        if is_cmp(func, args[a]) {
                            todo.push((i, args[a], (c as i64).wrapping_neg()));
                            break;
                        }
                    }
                }
                _ => continue,
            }
        }
    }
    for (i, m, c) in todo {
        let vt = func.dfg.value_type(func.dfg.first_result(i));
        let lb = vt.lane_type().bytes() as usize;
        let mut bytes = Vec::with_capacity(vt.bytes() as usize);
        while bytes.len() < vt.bytes() as usize {
            bytes.extend_from_slice(&c.to_le_bytes()[..lb]);
        }
        let h = func.dfg.constants.insert(bytes.into());
        let mut pos = FuncCursor::new(func).at_inst(i);
        let cv = pos.ins().vconst(vt, h);
        pos.func.replace(i).band(m, cv);
    }
}

/// A new block in front of `h` that takes every edge `entries` sends to `h`
/// (with their arguments as its parameters) and jumps to `h`.
fn make_preheader(func: &mut Function, h: Block, entries: &[Inst]) -> Block {
    let ph = func.dfg.make_block();
    let tys: Vec<Type> = func.dfg.block_params(h).iter().map(|&v| func.dfg.value_type(v)).collect();
    let args: Vec<BlockArg> = tys.iter().map(|&t| BlockArg::Value(func.dfg.append_block_param(ph, t))).collect();
    func.layout.insert_block(ph, h);
    for &t in entries {
        let dfg = &mut func.dfg;
        for bc in dfg.insts[t].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
            if bc.block(&dfg.value_lists) == h {
                bc.set_block(ph, &mut dfg.value_lists);
            }
        }
    }
    let mut pos = FuncCursor::new(func).at_bottom(ph);
    pos.ins().jump(h, &args);
    ph
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use target_lexicon::PointerWidth;

    /// `select(band(popcnt(x), 1), acc+1, acc)` — a count-if whose
    /// condition is a `band x,1` "mod-2 bool" over a value that is
    /// neither lane-replicable (`popcnt` isn't in `vec_op_ok`) nor
    /// splattable. The loop must stay scalar: admitting the cond lets
    /// `emit_scalar` clone the operand chain down into an in-body load.
    /// Regression test for the `u0:0` ICE in vendored cranelift-codegen
    /// during self-host stage2.
    #[test]
    fn band1_bool_operand_must_be_emittable() {
        let mut func = Function::new();
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut builder_ctx);
            let entry = b.create_block();
            let head = b.create_block();
            let body = b.create_block();
            let exit = b.create_block();
            b.append_block_param(head, types::I64);
            b.append_block_param(head, types::I64);
            b.append_block_param(exit, types::I64);

            b.switch_to_block(entry);
            let p0 = b.ins().iconst(types::I64, 0);
            let n = b.ins().iconst(types::I64, 64);
            let st = b.ins().iconst(types::I64, 8);
            let nb = b.ins().imul(n, st);
            let end = b.ins().iadd(p0, nb);
            let zero = b.ins().iconst(types::I64, 0);
            b.ins().jump(head, &[p0.into(), zero.into()]);

            b.switch_to_block(head);
            let (p, acc) = (b.block_params(head)[0], b.block_params(head)[1]);
            let done = b.ins().icmp(IntCC::Equal, p, end);
            b.ins().brif(done, exit, &[acc.into()], body, &[]);

            b.switch_to_block(body);
            let x = b
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), p, 0);
            let pc = b.ins().popcnt(x);
            let c = b.ins().band_imm_u(pc, 1);
            let acc1 = b.ins().iadd(acc, x);
            let acc2 = b.ins().select(c, acc1, acc);
            let p1 = b.ins().iadd_imm_s(p, 8);
            b.ins().jump(head, &[p1.into(), acc2.into()]);

            b.switch_to_block(exit);
            let r = b.block_params(exit)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
        }
        let tcfg = TargetFrontendConfig {
            default_call_conv: CallConv::SystemV,
            pointer_width: PointerWidth::U64,
            page_size_align_log2: 12,
        };
        run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "band1_cond",
            &FxHashSet::default(),
            tcfg,
            true,
            false,
            true,
            &FxHashMap::default(),
            WideCaps::BASE,
        );
    }

    /// `acc += (x as i64) * (x as i64)` over i32 elements — a `Widen::Mul`
    /// reduction whose products land on i64 lanes. aarch64 folds it to
    /// `smull`/`umlal`; on x64 `imul.i64x2` expands to pmuludq glue costing
    /// more than the scalar mul, so the loop must stay scalar there.
    /// Regression test for iterw (~2x slower vectorized than scalar on SSE2).
    fn widening_mul_i64_loop() -> Function {
        let mut func = Function::new();
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut builder_ctx);
            let entry = b.create_block();
            let head = b.create_block();
            let body = b.create_block();
            let exit = b.create_block();
            b.append_block_param(head, types::I64);
            b.append_block_param(head, types::I64);
            b.append_block_param(exit, types::I64);

            b.switch_to_block(entry);
            let p0 = b.ins().iconst(types::I64, 0);
            let n = b.ins().iconst(types::I64, 64);
            let st = b.ins().iconst(types::I64, 4);
            let nb = b.ins().imul(n, st);
            let end = b.ins().iadd(p0, nb);
            let zero = b.ins().iconst(types::I64, 0);
            b.ins().jump(head, &[p0.into(), zero.into()]);

            b.switch_to_block(head);
            let (p, acc) = (b.block_params(head)[0], b.block_params(head)[1]);
            let done = b.ins().icmp(IntCC::Equal, p, end);
            b.ins().brif(done, exit, &[acc.into()], body, &[]);

            b.switch_to_block(body);
            let x = b
                .ins()
                .load(types::I32, MemFlagsData::new().with_notrap(), p, 0);
            let w = b.ins().sextend(types::I64, x);
            let sq = b.ins().imul(w, w);
            let acc1 = b.ins().iadd(acc, sq);
            let p1 = b.ins().iadd_imm_s(p, 4);
            b.ins().jump(head, &[p1.into(), acc1.into()]);

            b.switch_to_block(exit);
            let r = b.block_params(exit)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
        }
        func
    }

    #[test]
    fn widening_mul_i64_stays_scalar_on_x64() {
        let tcfg = TargetFrontendConfig {
            default_call_conv: CallConv::SystemV,
            pointer_width: PointerWidth::U64,
            page_size_align_log2: 12,
        };
        let mut func = widening_mul_i64_loop();
        let n = run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "widen_mul_i64",
            &FxHashSet::default(),
            tcfg,
            true,
            true,
            true,
            &FxHashMap::default(),
            WideCaps {
                vbits: 256,
                fma: true,
                avx512bw: true,
                sse2_only: false,
                ..WideCaps::BASE
            },
        );
        assert_eq!(n, 0);
    }

    #[test]
    fn widening_mul_i64_vectorizes_on_aarch64() {
        let tcfg = TargetFrontendConfig {
            default_call_conv: CallConv::SystemV,
            pointer_width: PointerWidth::U64,
            page_size_align_log2: 12,
        };
        let mut func = widening_mul_i64_loop();
        let n = run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "widen_mul_i64",
            &FxHashSet::default(),
            tcfg,
            true,
            false,
            true,
            &FxHashMap::default(),
            WideCaps::BASE,
        );
        assert_eq!(n, 1);
    }

    /// `acc += a[i] * w[i]` over f32 with `w` read descending
    /// (`w[n-1-i]`): two contiguous streams, one reversed. Every op has
    /// a 256-bit x64 lowering, so `vbits:256` must emit F32X8 lanes —
    /// and the descending stream's lane reversal a `vswizzle`.
    fn f32_dot_desc_loop() -> Function {
        let mut func = Function::new();
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut builder_ctx);
            let entry = b.create_block();
            let head = b.create_block();
            let body = b.create_block();
            let exit = b.create_block();
            b.append_block_param(head, types::I64);
            b.append_block_param(head, types::F32);
            b.append_block_param(exit, types::F32);

            b.switch_to_block(entry);
            let p0 = b.ins().iconst(types::I64, 0);
            let n = b.ins().iconst(types::I64, 64);
            let st = b.ins().iconst(types::I64, 4);
            let nb = b.ins().imul(n, st);
            let end = b.ins().iadd(p0, nb);
            let wend = b.ins().iadd_imm_s(p0, 64 * 4 - 4);
            let zero = b
                .ins()
                .f32const(cranelift_codegen::ir::immediates::Ieee32::with_bits(0));
            b.ins().jump(head, &[p0.into(), zero.into()]);

            b.switch_to_block(head);
            let (p, acc) = (b.block_params(head)[0], b.block_params(head)[1]);
            let done = b.ins().icmp(IntCC::Equal, p, end);
            b.ins().brif(done, exit, &[acc.into()], body, &[]);

            b.switch_to_block(body);
            let x = b
                .ins()
                .load(types::F32, MemFlagsData::new().with_notrap(), p, 0);
            let a2 = b.ins().isub(wend, p);
            let y = b
                .ins()
                .load(types::F32, MemFlagsData::new().with_notrap(), a2, 0);
            let m = b.ins().fmul(x, y);
            let acc1 = b.ins().fadd(acc, m);
            let p1 = b.ins().iadd_imm_s(p, 4);
            b.ins().jump(head, &[p1.into(), acc1.into()]);

            b.switch_to_block(exit);
            let r = b.block_params(exit)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
        }
        func
    }

    /// `acc += a[i]` over f32 ascending: plain wide-elementwise + ordered
    /// reduction. Emits F32X8 lanes at `vbits:256`, F32X16 at 512.
    fn f32_sum_loop() -> Function {
        let mut func = Function::new();
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut builder_ctx);
            let entry = b.create_block();
            let head = b.create_block();
            let body = b.create_block();
            let exit = b.create_block();
            b.append_block_param(head, types::I64);
            b.append_block_param(head, types::F32);
            b.append_block_param(exit, types::F32);

            b.switch_to_block(entry);
            let p0 = b.ins().iconst(types::I64, 0);
            let n = b.ins().iconst(types::I64, 64);
            let st = b.ins().iconst(types::I64, 4);
            let nb = b.ins().imul(n, st);
            let end = b.ins().iadd(p0, nb);
            let zero = b
                .ins()
                .f32const(cranelift_codegen::ir::immediates::Ieee32::with_bits(0));
            b.ins().jump(head, &[p0.into(), zero.into()]);

            b.switch_to_block(head);
            let (p, acc) = (b.block_params(head)[0], b.block_params(head)[1]);
            let done = b.ins().icmp(IntCC::Equal, p, end);
            b.ins().brif(done, exit, &[acc.into()], body, &[]);

            b.switch_to_block(body);
            let x = b
                .ins()
                .load(types::F32, MemFlagsData::new().with_notrap(), p, 0);
            let acc1 = b.ins().fadd(acc, x);
            let p1 = b.ins().iadd_imm_s(p, 4);
            b.ins().jump(head, &[p1.into(), acc1.into()]);

            b.switch_to_block(exit);
            let r = b.block_params(exit)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
        }
        func
    }

    fn tcfg64() -> TargetFrontendConfig {
        TargetFrontendConfig {
            default_call_conv: CallConv::SystemV,
            pointer_width: PointerWidth::U64,
            page_size_align_log2: 12,
        }
    }

    fn has_typed_inst(func: &Function, ty: Type) -> bool {
        func.layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .any(|i| func.dfg.ctrl_typevar(i) == ty)
    }

    /// `dst[i] = src[i] | (((src[i] - 'A') u< 26) & 1) << 5)` — the
    /// ascii_lowercase idiom: `band(icmp mask, 1)` is lane-exact {0,1}, so
    /// the `ishl`/`bor` chain over it vectorizes. The mixed mask/data
    /// `band` used to classify as neither a mask nor lane-replicable.
    #[test]
    fn band_mask_splat_chain_vectorizes() {
        let mut func = Function::new();
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut builder_ctx);
            let entry = b.create_block();
            let head = b.create_block();
            let exit = b.create_block();
            b.append_block_param(head, types::I64);
            b.append_block_param(head, types::I64);
            b.append_block_param(exit, types::I64);

            b.switch_to_block(entry);
            let dst = b.ins().iconst(types::I64, 0x2000);
            let src = b.ins().iconst(types::I64, 0x1000);
            let n = b.ins().iconst(types::I64, 64);
            let end = b.ins().iadd(src, n);
            let zero = b.ins().iconst(types::I64, 0);
            b.ins().jump(head, &[zero.into(), src.into()]);

            b.switch_to_block(head);
            let (idx, p) = (b.block_params(head)[0], b.block_params(head)[1]);
            let wa = b.ins().iadd(dst, idx);
            let x = b
                .ins()
                .load(types::I8, MemFlagsData::new().with_notrap(), p, 0);
            let c65 = b.ins().iconst(types::I8, 65);
            let s = b.ins().isub(x, c65);
            let c26 = b.ins().iconst(types::I8, 26);
            let m = b.ins().icmp(IntCC::UnsignedLessThan, s, c26);
            let c1 = b.ins().iconst(types::I8, 1);
            let q = b.ins().band(m, c1);
            let c5 = b.ins().iconst(types::I8, 5);
            let k = b.ins().ishl(q, c5);
            let y = b.ins().bor(x, k);
            b.ins().store(MemFlagsData::new().with_notrap(), y, wa, 0);
            let p1 = b.ins().iadd_imm_s(p, 1);
            let i1 = b.ins().iadd_imm_s(idx, 1);
            let done = b.ins().icmp(IntCC::Equal, p1, end);
            b.ins()
                .brif(done, exit, &[i1.into()], head, &[i1.into(), p1.into()]);

            b.switch_to_block(exit);
            let r = b.block_params(exit)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
        }
        let n = run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "lowercase",
            &FxHashSet::default(),
            tcfg64(),
            true,
            false,
            true,
            &FxHashMap::default(),
            WideCaps::BASE,
        );
        assert_eq!(n, 1);
        assert!(has_typed_inst(&func, types::I8X16));
    }

    #[test]
    fn f32_sum_emits_f32x8_at_256() {
        let mut func = f32_sum_loop();
        let n = run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "f32_sum",
            &FxHashSet::default(),
            tcfg64(),
            true,
            true,
            true,
            &FxHashMap::default(),
            WideCaps {
                vbits: 256,
                fma: true,
                avx512bw: false,
                sse2_only: false,
                ..WideCaps::BASE
            },
        );
        assert_eq!(n, 1);
        assert!(has_typed_inst(&func, types::F32X8));
        assert!(!has_typed_inst(&func, types::F32X16));
    }

    #[test]
    fn f32_sum_emits_f32x16_at_512() {
        let mut func = f32_sum_loop();
        let n = run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "f32_sum",
            &FxHashSet::default(),
            tcfg64(),
            true,
            true,
            true,
            &FxHashMap::default(),
            WideCaps {
                vbits: 512,
                fma: true,
                avx512bw: true,
                sse2_only: false,
                ..WideCaps::BASE
            },
        );
        assert_eq!(n, 1);
        assert!(has_typed_inst(&func, types::F32X16));
    }

    /// Regression for x86-64 AVX2 `test_workgroup_uniform_load_synchronizes`:
    /// unordered integer reductions (`sum += k`) at `vbits = 256` previously
    /// bitcast `i32x8` directly to 128-bit `i8x16` (verifier-illegal) and
    /// shuffled with `half = 16 % 16 = 0` (identity), doubling the low 4 lanes
    /// and dropping the high 4 lanes. At `vbits = 256` it must halve via
    /// `x86_vextract128` before the 128-bit shuffle tree, and at `vbits = 512`
    /// it must also produce verifier-valid CLIF.
    #[test]
    fn i32_unordered_sum_reduction_256_and_512_verify_cleanly() {
        let mk_loop = || {
            let mut func = Function::new();
            func.signature
                .params
                .push(cranelift_codegen::ir::AbiParam::new(types::I32));
            func.signature
                .returns
                .push(cranelift_codegen::ir::AbiParam::new(types::I32));
            let mut ctx = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut func, &mut ctx);
                let entry = b.create_block();
                let header = b.create_block();
                let body = b.create_block();
                let exit = b.create_block();
                b.append_block_params_for_function_params(entry);
                b.append_block_param(header, types::I32); // sum
                b.append_block_param(header, types::I32); // k
                b.switch_to_block(entry);
                let n = b.block_params(entry)[0];
                let z = b.ins().iconst(types::I32, 0);
                b.ins().jump(header, &[BlockArg::Value(z), BlockArg::Value(z)]);
                b.switch_to_block(header);
                let sum = b.block_params(header)[0];
                let k = b.block_params(header)[1];
                let c = b.ins().icmp(IntCC::UnsignedLessThan, k, n);
                b.ins().brif(c, body, &[], exit, &[]);
                b.switch_to_block(body);
                let sum2 = b.ins().iadd(sum, k);
                let one = b.ins().iconst(types::I32, 1);
                let k2 = b.ins().iadd(k, one);
                b.ins().jump(header, &[BlockArg::Value(sum2), BlockArg::Value(k2)]);
                b.switch_to_block(exit);
                b.ins().return_(&[sum]);
                b.seal_all_blocks();
            }
            func
        };

        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        for (vbits, avx512bw) in [(256u32, false), (512u32, true)] {
            let mut func = mk_loop();
            let n = run(
                &mut func,
                &mut crate::pipeline::Analysis::default(),
                "i32_sum",
                &FxHashSet::default(),
                tcfg64(),
                true,
                true,
                true,
                &FxHashMap::default(),
                WideCaps {
                    vbits,
                    fma: true,
                    avx512bw,
                    sse2_only: false,
                    ..WideCaps::BASE
                },
            );
            assert_eq!(n, 1, "vbits={vbits} should vectorize");
            cranelift_codegen::verify_function(&func, &flags)
                .unwrap_or_else(|e| panic!("vbits={vbits} verifier failed: {e}\n{func}"));
            assert!(
                has_typed_inst(&func, types::I32X8),
                "vbits={vbits} should keep 256-bit i32x8 vector loop:\n{func}"
            );
            let has_vextract = func.layout.blocks().any(|blk| {
                func.layout
                    .block_insts(blk)
                    .any(|i| func.dfg.insts[i].opcode() == Opcode::X86Vextract128)
            });
            assert!(
                has_vextract,
                "vbits={vbits} 256-bit reduction must halve via x86_vextract128:\n{func}"
            );
        }
    }

    #[test]
    fn f32_desc_emits_vswizzle_at_256() {
        let mut func = f32_dot_desc_loop();
        let n = run(
            &mut func,
            &mut crate::pipeline::Analysis::default(),
            "f32_dot_desc",
            &FxHashSet::default(),
            tcfg64(),
            true,
            true,
            true,
            &FxHashMap::default(),
            WideCaps {
                vbits: 256,
                fma: true,
                avx512bw: false,
                sse2_only: false,
                ..WideCaps::BASE
            },
        );
        assert_eq!(n, 1);
        assert!(has_typed_inst(&func, types::F32X8));
        let has_swizzle = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .any(|i| func.dfg.insts[i].opcode() == Opcode::Vswizzle);
        assert!(has_swizzle);
    }

    /// `fold_mask_shifts` rewrites `ishl(band(m, splat 1), k)`,
    /// `imul(band(m, splat 1), C)` and `imul(m, C)` — m an all-ones-lane
    /// compare — as one `band` with a splat vconst each.
    #[test]
    fn mask_shift_and_mul_fold_to_band() {
        let mut func = Function::new();
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut builder_ctx);
            let entry = b.create_block();
            b.switch_to_block(entry);
            let p = b.append_block_param(entry, types::I8X16);
            let bound = b.ins().iconst(types::I8, 0x1a);
            let bound = b.ins().splat(types::I8X16, bound);
            let m = b.ins().icmp(IntCC::UnsignedLessThan, p, bound);
            let one = b.ins().iconst(types::I8, 1);
            let one = b.ins().splat(types::I8X16, one);
            let b1 = b.ins().band(m, one);
            let k = b.ins().iconst(types::I64, 5);
            let sh = b.ins().ishl(b1, k);
            let c7 = b.ins().iconst(types::I8, 7);
            let c7 = b.ins().splat(types::I8X16, c7);
            let m2 = b.ins().imul(b1, c7);
            let c9 = b.ins().iconst(types::I8, 9);
            let c9 = b.ins().splat(types::I8X16, c9);
            let m3 = b.ins().imul(m, c9);
            let r = b.ins().iadd(sh, m2);
            let r = b.ins().iadd(r, m3);
            b.ins().return_(&[r]);
            b.seal_all_blocks();
        }
        fold_mask_shifts(&mut func);
        let mut bands = 0;
        let mut consts: Vec<u64> = Vec::new();
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                match func.dfg.insts[i].opcode() {
                    Opcode::Ishl | Opcode::Imul => {
                        panic!("unfolded {}", func.dfg.display_inst(i))
                    }
                    Opcode::Band => {
                        bands += 1;
                        if let InstructionData::Binary { args, .. } = func.dfg.insts[i]
                            && let Some(c) = splat_const(&func, args[1])
                        {
                            consts.push(c);
                        }
                    }
                    _ => {}
                }
            }
        }
        // The original `band m, 1` plus three folded `band m, splat C`:
        // shl 5 -> 0x20, mul 7 -> 7, mul-by-(-9) -> 0xf7.
        assert_eq!(bands, 4, "{func}");
        consts.sort_unstable();
        assert_eq!(consts, [1, 7, 0x20, 0xf7]);
    }

    fn tcfg32() -> TargetFrontendConfig {
        TargetFrontendConfig {
            default_call_conv: CallConv::SystemV,
            pointer_width: PointerWidth::U32,
            page_size_align_log2: 12,
        }
    }

    /// Post-`cparm` loop shapes on wasm32: a 0-based byte-offset IV (`step=4`)
    /// whose exit test compares `base + iv` against an invariant end pointer
    /// (`k_sum_u32` post-tested `eq`, `k_dot_i32` pre-tested `ult`).
    #[test]
    fn base_inv_count_vectorizes() {
        let build_sum = || {
            use cranelift_codegen::ir::AbiParam;
            let mut func = Function::new();
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.returns.push(AbiParam::new(types::I32));
            let mut bctx = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut func, &mut bctx);
                let entry = b.create_block();
                let head = b.create_block();
                let exit = b.create_block();
                b.append_block_params_for_function_params(entry);
                let base = b.block_params(entry)[0];
                let end = b.block_params(entry)[1];
                b.append_block_param(head, types::I32); // acc
                b.append_block_param(head, types::I32); // off (step 4)
                b.append_block_param(exit, types::I32);

                b.switch_to_block(entry);
                let z = b.ins().iconst(types::I32, 0);
                b.ins().jump(head, &[z.into(), z.into()]);

                b.switch_to_block(head);
                let acc = b.block_params(head)[0];
                let off = b.block_params(head)[1];
                let addr = b.ins().iadd(base, off);
                let x = b
                    .ins()
                    .load(types::I32, MemFlagsData::new().with_notrap(), addr, 0);
                let acc1 = b.ins().iadd(acc, x);
                let done = b.ins().icmp(IntCC::Equal, addr, end);
                let c4 = b.ins().iconst(types::I32, 4);
                let off1 = b.ins().iadd(off, c4);
                b.ins().brif(done, exit, &[acc1.into()], head, &[acc1.into(), off1.into()]);

                b.switch_to_block(exit);
                let r = b.block_params(exit)[0];
                b.ins().return_(&[r]);
                b.seal_all_blocks();
            }
            func
        };

        let build_dot = || {
            use cranelift_codegen::ir::AbiParam;
            let mut func = Function::new();
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.returns.push(AbiParam::new(types::I32));
            let mut bctx = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut func, &mut bctx);
                let entry = b.create_block();
                let head = b.create_block();
                let body = b.create_block();
                let exit = b.create_block();
                b.append_block_params_for_function_params(entry);
                let a = b.block_params(entry)[0];
                let bp = b.block_params(entry)[1];
                let end = b.block_params(entry)[2];
                b.append_block_param(head, types::I32); // acc
                b.append_block_param(head, types::I32); // off (step 4)
                b.append_block_param(exit, types::I32);

                b.switch_to_block(entry);
                let z = b.ins().iconst(types::I32, 0);
                b.ins().jump(head, &[z.into(), z.into()]);

                b.switch_to_block(head);
                let acc = b.block_params(head)[0];
                let off = b.block_params(head)[1];
                let pa = b.ins().iadd(a, off);
                let pb = b.ins().iadd(bp, off);
                let go = b.ins().icmp(IntCC::UnsignedLessThan, pa, end);
                b.ins().brif(go, body, &[], exit, &[acc.into()]);

                b.switch_to_block(body);
                let xa = b
                    .ins()
                    .load(types::I32, MemFlagsData::new().with_notrap(), pa, 0);
                let xb = b
                    .ins()
                    .load(types::I32, MemFlagsData::new().with_notrap(), pb, 0);
                let prod = b.ins().imul(xa, xb);
                let acc1 = b.ins().iadd(acc, prod);
                let c4 = b.ins().iconst(types::I32, 4);
                let off1 = b.ins().iadd(off, c4);
                b.ins().jump(head, &[acc1.into(), off1.into()]);

                b.switch_to_block(exit);
                let r = b.block_params(exit)[0];
                b.ins().return_(&[r]);
                b.seal_all_blocks();
            }
            func
        };

        // Bidirectional check on `loopidiom::count_with`: fails when disabled,
        // matches with `base = Some(base)` when enabled.
        for mut f in [build_sum(), build_dot()] {
            let mut an = crate::pipeline::Analysis::default();
            let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(&f);
            let lp = la.loops().next().expect("one loop");
            let info = gather(&f, &cfg, &dt, &la, lp).expect("gather");
            let kinds = param_kinds(&f, &info);
            let mem = info
                .body
                .iter()
                .flat_map(|&b| f.layout.block_insts(b))
                .find(|&i| f.dfg.insts[i].opcode().can_load())
                .unwrap();
            assert!(
                crate::loopidiom::count_with(&f, &dt, &info, &kinds, info.exits[0], mem, false, false)
                    .is_none(),
                "must fail without baseinv"
            );
            let cnt = crate::loopidiom::count_with(
                &f,
                &dt,
                &info,
                &kinds,
                info.exits[0],
                mem,
                false,
                true,
            )
            .expect("must match with baseinv");
            assert!(cnt.base.is_some());

            // End-to-end `loopvec::run` check when `PLIRON_COUNT_BASEINV=1`.
            let on = pliron_cfg::env_is("PLIRON_COUNT_BASEINV", "1");
            let mut an2 = crate::pipeline::Analysis::default();
            let n = run(
                &mut f,
                &mut an2,
                "base_inv",
                &FxHashSet::default(),
                tcfg32(),
                true,
                false,
                true,
                &FxHashMap::default(),
                WideCaps::BASE,
            );
            if on {
                assert_eq!(n, 1, "must vectorize when PLIRON_COUNT_BASEINV=1:\n{f}");
                assert!(has_typed_inst(&f, types::I32X4), "expected i32x4:\n{f}");
                let flags = cranelift_codegen::settings::Flags::new(
                    cranelift_codegen::settings::builder(),
                );
                cranelift_codegen::verify_function(&f, &flags).unwrap();
            } else {
                assert_eq!(n, 0, "must stay scalar when PLIRON_COUNT_BASEINV=0:\n{f}");
            }
        }
    }

    /// `s += a[k] * b[k*64]` (i-j-k matmul inner loop): 1 contiguous load,
    /// 1 stride-64 gather, 1 fmul, 1 ordered fadd. Per 4 lanes, vectorization
    /// adds 4 pack ops + 4 extractlanes (8) to save 3 loads + 3 fmuls (6).
    /// `PLIRON_VEC_GATHER_COST=1` rejects it while still allowing a gather +
    /// ordered loop with enough vector ALU work to pay for the crossing.
    #[test]
    fn gather_ordered_cost_rejects_matmul() {
        use cranelift_codegen::ir::AbiParam;
        let build = |extra_alu: bool| {
            let mut func = Function::new();
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.returns.push(AbiParam::new(types::F32));
            let mut bctx = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut func, &mut bctx);
                let entry = b.create_block();
                let head = b.create_block();
                let body = b.create_block();
                let exit = b.create_block();
                b.append_block_params_for_function_params(entry);
                let a = b.block_params(entry)[0];
                let bp = b.block_params(entry)[1];
                b.append_block_param(head, types::I32); // k
                b.append_block_param(head, types::F32); // s
                b.append_block_param(exit, types::F32);

                b.switch_to_block(entry);
                let z = b.ins().iconst(types::I32, 0);
                let n = b.ins().iconst(types::I32, 64);
                let fz = b
                    .ins()
                    .f32const(cranelift_codegen::ir::immediates::Ieee32::with_bits(0));
                b.ins().jump(head, &[z.into(), fz.into()]);

                b.switch_to_block(head);
                let k = b.block_params(head)[0];
                let s = b.block_params(head)[1];
                let go = b.ins().icmp(IntCC::UnsignedLessThan, k, n);
                b.ins().brif(go, body, &[], exit, &[s.into()]);

                b.switch_to_block(body);
                let c4 = b.ins().iconst(types::I32, 4);
                let c256 = b.ins().iconst(types::I32, 256);
                let oa = b.ins().imul(k, c4);
                let pa = b.ins().iadd(a, oa);
                let ob = b.ins().imul(k, c256);
                let pb = b.ins().iadd(bp, ob);
                let xa = b
                    .ins()
                    .load(types::F32, MemFlagsData::new().with_notrap(), pa, 0);
                let xb = b
                    .ins()
                    .load(types::F32, MemFlagsData::new().with_notrap(), pb, 0);
                let mut prod = b.ins().fmul(xa, xb);
                if extra_alu {
                    let t1 = b.ins().fadd(prod, xa);
                    let t2 = b.ins().fmul(t1, xb);
                    prod = b.ins().fsub(t2, xa);
                }
                let s1 = b.ins().fadd(s, prod);
                let k1 = b.ins().iadd_imm_s(k, 1);
                b.ins().jump(head, &[k1.into(), s1.into()]);

                b.switch_to_block(exit);
                let r = b.block_params(exit)[0];
                b.ins().return_(&[r]);
                b.seal_all_blocks();
            }
            func
        };

        let on = gather_cost_on();
        let mut f_matmul = build(false);
        let mut an = crate::pipeline::Analysis::default();
        let n = run(
            &mut f_matmul,
            &mut an,
            "matmul_inner",
            &FxHashSet::default(),
            tcfg32(),
            true,
            false,
            true,
            &FxHashMap::default(),
            WideCaps::BASE,
        );
        if on {
            assert_eq!(n, 0, "matmul gather+ordered must stay scalar:\n{f_matmul}");
        } else {
            assert_eq!(n, 1, "expected baseline to vectorize:\n{f_matmul}");
        }

        // Positive control: 1 contig load + 4 ALU ops -> saved=15 > overhead=8.
        let mut f_heavy = build(true);
        let mut an2 = crate::pipeline::Analysis::default();
        let n2 = run(
            &mut f_heavy,
            &mut an2,
            "heavy_gather",
            &FxHashSet::default(),
            tcfg32(),
            true,
            false,
            true,
            &FxHashMap::default(),
            WideCaps::BASE,
        );
        assert_eq!(n2, 1, "heavy gather+ordered must still vectorize:\n{f_heavy}");
    }

    /// First-order recurrence (`PLIRON_VEC_FOR=1`):
    /// 1) Word-count loop (`ws = b==' ' || b=='\n'; if !ws && !inw { n += 1 }; inw = !ws`).
    /// 2) Byte delta loop (`out[i] = inp[i] - prev; prev = inp[i]`).
    #[test]
    fn for_param_vectorizes_word_count_and_delta() {
        use cranelift_codegen::ir::AbiParam;
        let build_ws = || {
            let mut func = Function::new();
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.returns.push(AbiParam::new(types::I32));
            let mut bctx = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut func, &mut bctx);
                let entry = b.create_block();
                let head = b.create_block();
                let body = b.create_block();
                let exit = b.create_block();
                b.append_block_params_for_function_params(entry);
                let ptr0 = b.block_params(entry)[0];
                let end = b.block_params(entry)[1];
                b.append_block_param(head, types::I32); // p
                b.append_block_param(head, types::I32); // n
                b.append_block_param(head, types::I8); // inw
                b.append_block_param(exit, types::I32);

                b.switch_to_block(entry);
                let z32 = b.ins().iconst(types::I32, 0);
                let z8 = b.ins().iconst(types::I8, 0);
                b.ins().jump(head, &[ptr0.into(), z32.into(), z8.into()]);

                b.switch_to_block(head);
                let p = b.block_params(head)[0];
                let n = b.block_params(head)[1];
                let inw = b.block_params(head)[2];
                let done = b.ins().icmp(IntCC::Equal, p, end);
                b.ins().brif(done, exit, &[n.into()], body, &[]);

                b.switch_to_block(body);
                let ch = b
                    .ins()
                    .load(types::I8, MemFlagsData::new().with_notrap(), p, 0);
                let c32 = b.ins().iconst(types::I8, 32);
                let c10 = b.ins().iconst(types::I8, 10);
                let is_sp = b.ins().icmp(IntCC::Equal, ch, c32);
                let is_nl = b.ins().icmp(IntCC::Equal, ch, c10);
                let one8 = b.ins().iconst(types::I8, 1);
                let ws = b.ins().select(is_sp, one8, is_nl);
                let inw_b = b.ins().band(inw, one8);
                let one32 = b.ins().iconst(types::I32, 1);
                let n_inc = b.ins().iadd(n, one32);
                let s1 = b.ins().select(inw_b, n, n_inc);
                let s2 = b.ins().select(is_nl, n, s1);
                let s3 = b.ins().select(is_sp, n, s2);
                let not_ws = b.ins().bnot(ws);
                let inw1 = b.ins().band(not_ws, one8);
                let p1 = b.ins().iadd_imm_s(p, 1);
                b.ins().jump(head, &[p1.into(), s3.into(), inw1.into()]);

                b.switch_to_block(exit);
                let r = b.block_params(exit)[0];
                b.ins().return_(&[r]);
                b.seal_all_blocks();
            }
            func
        };

        let build_delta = || {
            let mut func = Function::new();
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            func.signature.params.push(AbiParam::new(types::I32));
            let mut bctx = FunctionBuilderContext::new();
            {
                let mut b = FunctionBuilder::new(&mut func, &mut bctx);
                let entry = b.create_block();
                let head = b.create_block();
                let body = b.create_block();
                let exit = b.create_block();
                b.append_block_params_for_function_params(entry);
                let inp = b.block_params(entry)[0];
                let out = b.block_params(entry)[1];
                let len = b.block_params(entry)[2];
                b.append_block_param(head, types::I32); // i
                b.append_block_param(head, types::I8); // prev

                b.switch_to_block(entry);
                let z32 = b.ins().iconst(types::I32, 0);
                let z8 = b.ins().iconst(types::I8, 0);
                b.ins().jump(head, &[z32.into(), z8.into()]);

                b.switch_to_block(head);
                let i = b.block_params(head)[0];
                let prev = b.block_params(head)[1];
                let go = b.ins().icmp(IntCC::UnsignedLessThan, i, len);
                b.ins().brif(go, body, &[], exit, &[]);

                b.switch_to_block(body);
                let pi = b.ins().iadd(inp, i);
                let po = b.ins().iadd(out, i);
                let x = b
                    .ins()
                    .load(types::I8, MemFlagsData::new().with_notrap(), pi, 0);
                let d = b.ins().isub(x, prev);
                b.ins()
                    .store(MemFlagsData::new().with_notrap(), d, po, 0);
                let i1 = b.ins().iadd_imm_s(i, 1);
                b.ins().jump(head, &[i1.into(), x.into()]);

                b.switch_to_block(exit);
                b.ins().return_(&[]);
                b.seal_all_blocks();
            }
            func
        };

        let on = for_on();
        for mut f in [build_ws(), build_delta()] {
            let mut an = crate::pipeline::Analysis::default();
            let n = run(
                &mut f,
                &mut an,
                "for_test",
                &FxHashSet::default(),
                tcfg32(),
                true,
                false,
                true,
                &FxHashMap::default(),
                WideCaps::BASE,
            );
            if on {
                assert_eq!(n, 1, "must vectorize when PLIRON_VEC_FOR=1:\n{f}");
                assert!(has_typed_inst(&f, types::I8X16), "expected i8x16:\n{f}");
                let flags = cranelift_codegen::settings::Flags::new(
                    cranelift_codegen::settings::builder(),
                );
                cranelift_codegen::verify_function(&f, &flags).unwrap();
            } else {
                assert_eq!(n, 0, "must stay scalar when PLIRON_VEC_FOR=0:\n{f}");
            }
        }

        // Verify `WideCaps::big_unroll2` halves vector unroll from 4 to 2 on
        // heavy FOR/widening loops (2 I8X16 loads instead of 4).
        if on {
            let count_vloads = |f: &Function| -> usize {
                f.layout
                    .blocks()
                    .flat_map(|b| f.layout.block_insts(b))
                    .filter(|&i| {
                        f.dfg.insts[i].opcode() == Opcode::Load
                            && f.dfg.value_type(f.dfg.first_result(i)) == types::I8X16
                    })
                    .count()
            };
            let mut f4 = build_ws();
            let mut an4 = crate::pipeline::Analysis::default();
            assert_eq!(
                run(
                    &mut f4,
                    &mut an4,
                    "for_u4",
                    &FxHashSet::default(),
                    tcfg32(),
                    true,
                    false,
                    true,
                    &FxHashMap::default(),
                    WideCaps::BASE,
                ),
                1
            );
            assert_eq!(count_vloads(&f4), 4, "expected 4 vector loads at default unroll:\n{f4}");

            let mut f2 = build_ws();
            let mut an2 = crate::pipeline::Analysis::default();
            let wc2 = WideCaps {
                big_unroll2: true,
                ..WideCaps::BASE
            };
            assert_eq!(
                run(
                    &mut f2,
                    &mut an2,
                    "for_u2",
                    &FxHashSet::default(),
                    tcfg32(),
                    true,
                    false,
                    true,
                    &FxHashMap::default(),
                    wc2,
                ),
                1
            );
            assert_eq!(count_vloads(&f2), 2, "expected 2 vector loads with big_unroll2:\n{f2}");
        }

        // Case 3: multi-byte (`i32`) delta FOR (`out[i] = a[i] - prev; prev = a[i]`),
        // exercising `shift_in_prev`'s `bitcast.i8x16`/`bitcast.i32x4` endianness flags
        // under the Cranelift verifier.
        {
            use cranelift_codegen::ir::{Signature, UserFuncName};
            use cranelift_codegen::{settings, verify_function};
            let mut sig = Signature::new(CallConv::SystemV);
            sig.params.push(AbiParam::new(types::I32));
            sig.params.push(AbiParam::new(types::I32));
            sig.params.push(AbiParam::new(types::I32));
            sig.returns.push(AbiParam::new(types::I32));
            let mut f = Function::with_name_signature(UserFuncName::user(0, 3), sig);
            let b0 = f.dfg.make_block();
            let bh = f.dfg.make_block();
            let bb = f.dfg.make_block();
            let bx = f.dfg.make_block();
            f.layout.append_block(b0);
            f.layout.append_block(bh);
            f.layout.append_block(bb);
            f.layout.append_block(bx);
            let src = f.dfg.append_block_param(b0, types::I32);
            let dst = f.dfg.append_block_param(b0, types::I32);
            let len = f.dfg.append_block_param(b0, types::I32);
            let iv = f.dfg.append_block_param(bh, types::I32);
            let prev = f.dfg.append_block_param(bh, types::I32);
            {
                let mut cur = FuncCursor::new(&mut f);
                cur.goto_bottom(b0);
                let z = cur.ins().iconst(types::I32, 0);
                cur.ins().jump(bh, &[BlockArg::Value(z), BlockArg::Value(z)]);
                cur.goto_bottom(bh);
                let c = cur.ins().icmp(IntCC::UnsignedLessThan, iv, len);
                cur.ins().brif(c, bb, &[], bx, &[]);
                cur.goto_bottom(bb);
                let off = cur.ins().ishl_imm_u(iv, 2);
                let pa = cur.ins().iadd(src, off);
                let pb = cur.ins().iadd(dst, off);
                let x = cur.ins().load(types::I32, MemFlagsData::trusted(), pa, 0);
                let d = cur.ins().isub(x, prev);
                cur.ins().store(MemFlagsData::trusted(), d, pb, 0);
                let one = cur.ins().iconst(types::I32, 1);
                let ivn = cur.ins().iadd(iv, one);
                cur.ins().jump(bh, &[BlockArg::Value(ivn), BlockArg::Value(x)]);
                cur.goto_bottom(bx);
                cur.ins().return_(&[prev]);
            }
            let mut an = crate::pipeline::Analysis::default();
            assert_eq!(
                run(
                    &mut f,
                    &mut an,
                    "for_delta_i32",
                    &FxHashSet::default(),
                    tcfg32(),
                    true,
                    false,
                    true,
                    &FxHashMap::default(),
                    WideCaps::BASE,
                ),
                1,
                "multi-byte i32 FOR delta must vectorize"
            );
            let flags = settings::Flags::new(settings::builder());
            verify_function(&f, &flags)
                .unwrap_or_else(|e| panic!("verify failed on i32 FOR delta: {e}\n{f}"));
        }
    }
}

fn maskcmp_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_MASKCMP", "1"));
    *ON
}

fn xargs_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_XARGS", "1"));
    *ON
}

fn onetrip_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_ONETRIP", "1"));
    *ON
}

fn shortunroll_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_SHORTUNROLL", "1"));
    *ON
}

fn gather_cost_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_GATHER_COST", "1"));
    *ON
}

fn for_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_FOR", "1"));
    *ON
}

/// Build `[prev[vf-1], next[0], next[1], ..., next[vf-2]]` via one 128-bit
/// `shuffle` (bytes `[16 - eb .. 16, 16 .. 32 - eb]`).
fn shift_in_prev(pos: &mut FuncCursor, vt: Type, prev: Value, next: Value) -> Value {
    let eb = vt.lane_type().bytes() as usize;
    debug_assert_eq!(vt.bytes(), 16);
    let mut mask = [0u8; 16];
    for i in 0..eb {
        mask[i] = (16 - eb + i) as u8;
    }
    for i in eb..16 {
        mask[i] = (16 + i - eb) as u8;
    }
    let imm = pos.func.dfg.immediates.push(mask.as_slice().into());
    let le = MemFlagsData::new().with_endianness(Endianness::Little);
    let (a, b) = if vt == types::I8X16 {
        (prev, next)
    } else {
        (
            pos.ins().bitcast(types::I8X16, le, prev),
            pos.ins().bitcast(types::I8X16, le, next),
        )
    };
    let sh = pos.ins().shuffle(a, b, imm);
    if vt == types::I8X16 {
        sh
    } else {
        pos.ins().bitcast(vt, le, sh)
    }
}

fn bitpack_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_BITPACK", "1"));
    *ON
}

fn xlcssa_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VEC_XLCSSA", "1"));
    *ON
}

/// LCSSA-close a dedicated arg-free exit block `xb` of a post-tested loop:
/// every in-body value used outside `p.body` becomes a block parameter of
/// `xb` passed on `p.exit_edge`, provided `xb` is the sole predecessor target
/// of `p.exit_edge`, dominates all outside uses, and every such value is
/// reconstructible at exit (latch arg or non-`Other` header param).
fn lcssa_close_exit(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    p: &Plan,
) -> bool {
    let xb = edge_dest(func, p.exit_edge);
    if !func.dfg.block_params(xb).is_empty() {
        return false;
    }
    let mut preds = cfg.pred_iter(xb);
    let Some(first_pred) = preds.next() else {
        return false;
    };
    if first_pred.inst != p.exit_edge.inst || preds.next().is_some() {
        return false;
    }
    let same_dest_slots = func.dfg.insts[p.exit_edge.inst]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .filter(|bc| bc.block(&func.dfg.value_lists) == xb)
        .count();
    if same_dest_slots != 1 {
        return false;
    }
    // Reconstructible in-body values at exit: latch args and non-Other header params.
    let mut latch_args: FxHashSet<Value> = FxHashSet::default();
    for &b in &p.body {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        for bc in func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            if bc.block(&func.dfg.value_lists) != p.h {
                continue;
            }
            for ba in bc.args(&func.dfg.value_lists) {
                if let BlockArg::Value(v) = ba {
                    latch_args.insert(func.dfg.resolve_aliases(v));
                }
            }
        }
    }
    let can_reconstruct = |v: Value| match func.dfg.value_def(v) {
        ValueDef::Param(b, j) if b == p.h => !matches!(p.kinds[j], Param::Other),
        ValueDef::Result(di, _) => func
            .layout
            .inst_block(di)
            .is_some_and(|db| p.body.contains(&db))
            && latch_args.contains(&v),
        _ => false,
    };
    let mut live_out: Vec<Value> = Vec::new();
    let mut live_set: FxHashSet<Value> = FxHashSet::default();
    let mut raw_to_res: FxHashMap<Value, Value> = FxHashMap::default();
    let mut touched_insts: Vec<Inst> = Vec::new();
    for b in func.layout.blocks() {
        if p.body.contains(&b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let mut inst_uses = false;
            let mut check_val = |raw: Value| -> bool {
                let r = func.dfg.resolve_aliases(raw);
                let Some(db) = def_block(func, r) else {
                    return true;
                };
                if !p.body.contains(&db) {
                    return true;
                }
                if !dt.block_dominates(xb, b) || !can_reconstruct(r) {
                    return false;
                }
                if live_set.insert(r) {
                    live_out.push(r);
                }
                raw_to_res.insert(raw, r);
                inst_uses = true;
                true
            };
            for &a in func.dfg.inst_args(i) {
                if !check_val(a) {
                    return false;
                }
            }
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for ba in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = ba
                        && !check_val(v)
                    {
                        return false;
                    }
                }
            }
            if inst_uses {
                touched_insts.push(i);
            }
        }
    }
    if live_out.is_empty() {
        return false;
    }
    let mut res_to_param: FxHashMap<Value, Value> = FxHashMap::default();
    for &v in &live_out {
        let ty = func.dfg.value_type(v);
        let vp = func.dfg.append_block_param(xb, ty);
        res_to_param.insert(v, vp);
    }
    {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[p.exit_edge.inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            [p.exit_edge.slot];
        let args: Vec<BlockArg> = live_out.iter().map(|&v| BlockArg::Value(v)).collect();
        *bc = BlockCall::new(xb, args, &mut dfg.value_lists);
    }
    for i in touched_insts {
        let mut data = func.dfg.insts[i];
        let dfg = &mut func.dfg;
        data.map_values(
            &mut dfg.value_lists,
            &mut dfg.jump_tables,
            &mut dfg.exception_tables,
            |raw| {
                raw_to_res
                    .get(&raw)
                    .and_then(|r| res_to_param.get(r))
                    .copied()
                    .unwrap_or(raw)
            },
        );
        func.dfg.insts[i] = data;
    }
    true
}

/// Match `acc |= (pred as aty) << shift` where `pred` is a lane bool and
/// `shift` is affine in the loop iteration with stride ±1. Sets `r.delta` to
/// `pred` and `r.bitpack = Some(..)` on success.
#[allow(clippy::too_many_arguments)]
fn bitpack_delta(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    cnt: &Count,
    can_vec: &FxHashSet<Value>,
    masks: &FxHashSet<Value>,
    bools: &FxHashSet<Value>,
    elem: Type,
    r: &mut Reduc,
    extra_ok: &FxHashSet<Inst>,
    cmp64: bool,
) -> bool {
    if !r.aty.is_int() || !matches!(r.aty.bits(), 16 | 32 | 64) {
        return false;
    }
    // 64-bit integer compares have no cheap baseline SSE2 lowering.
    if !cmp64 && elem == types::I64 {
        return false;
    }
    let vf128 = 128 / elem.bits();
    if r.aty.bits() < elem.bits() || r.aty.bits() < vf128 {
        return false;
    }
    let d = func.dfg.resolve_aliases(r.delta);
    let ValueDef::Result(shi, _) = func.dfg.value_def(d) else {
        return false;
    };
    if !func
        .layout
        .inst_block(shi)
        .is_some_and(|b| info.body.contains(&b))
    {
        return false;
    }
    let InstructionData::Binary {
        opcode: Opcode::Ishl,
        args: [val_arg, sh_arg],
    } = func.dfg.insts[shi]
    else {
        return false;
    };
    let mut bp_insts: Vec<Inst> = vec![shi];
    let mut pred = func.dfg.resolve_aliases(val_arg);
    while !masks.contains(&pred) {
        let ValueDef::Result(i, _) = func.dfg.value_def(pred) else {
            break;
        };
        if !func
            .layout
            .inst_block(i)
            .is_some_and(|b| info.body.contains(&b))
        {
            break;
        }
        match func.dfg.insts[i] {
            InstructionData::Unary {
                opcode: Opcode::Ireduce | Opcode::Uextend | Opcode::Sextend,
                arg,
            } => {
                bp_insts.push(i);
                pred = func.dfg.resolve_aliases(arg);
            }
            InstructionData::Binary {
                opcode: Opcode::Band,
                args: [a, b],
            } => {
                let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
                if iconst(func, b) == Some(1) && masks.contains(&a) {
                    bp_insts.push(i);
                    pred = a;
                } else if iconst(func, a) == Some(1) && masks.contains(&b) {
                    bp_insts.push(i);
                    pred = b;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    let is_mask = masks.contains(&pred);
    if !is_mask && !(elem.is_int() && (bools.contains(&pred) || matches!(iconst(func, pred), Some(0 | 1)))) {
        return false;
    }
    // Check shift operand: strip integer casts inside the loop body (all
    // Cranelift integer types are >= 8 bits, preserving bits 0..6), then
    // prove `shift` steps ±1 per scalar iteration.
    let mut sh_base = func.dfg.resolve_aliases(sh_arg);
    for _ in 0..4 {
        let ValueDef::Result(i, _) = func.dfg.value_def(sh_base) else {
            break;
        };
        if !func
            .layout
            .inst_block(i)
            .is_some_and(|b| info.body.contains(&b))
        {
            break;
        }
        match func.dfg.insts[i] {
            InstructionData::Unary {
                opcode: Opcode::Ireduce | Opcode::Uextend | Opcode::Sextend,
                arg,
            } => {
                sh_base = func.dfg.resolve_aliases(arg);
            }
            _ => break,
        }
    }
    let Some((coeff, off)) = affine(func, info, kinds, cnt, sh_base, 0) else {
        return false;
    };
    let Some(dir) = coeff.checked_mul(cnt.step) else {
        return false;
    };
    if dir != 1 && dir != -1 {
        return false;
    }
    // Verify in one linear pass over `info.body` that:
    // 1. `bp_insts` results (`ishl`, `uextend`, ...) are only read within `ok`;
    // 2. any in-body reader of `pred`'s bool tree is in `ok` or itself
    //    produces a `bools` value (when `!can_vec.contains(&pred)`).
    let mut ok: FxHashSet<Inst> = FxHashSet::default();
    ok.insert(r.upd);
    ok.extend(r.aux.iter().copied());
    ok.extend(bp_insts.iter().copied());
    ok.extend(extra_ok.iter().copied());
    let bp_vals: FxHashSet<Value> = bp_insts
        .iter()
        .map(|&i| func.dfg.resolve_aliases(func.dfg.first_result(i)))
        .collect();
    let mut bool_tree: FxHashSet<Value> = FxHashSet::default();
    if !can_vec.contains(&pred) {
        bool_tree.insert(pred);
        let mut todo = vec![pred];
        while let Some(v) = todo.pop() {
            let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
                continue;
            };
            for &a in func.dfg.inst_args(i) {
                let a = func.dfg.resolve_aliases(a);
                if bools.contains(&a) && bool_tree.insert(a) {
                    todo.push(a);
                }
            }
        }
    }
    for &b in &info.body {
        for i in func.layout.block_insts(b) {
            if ok.contains(&i) {
                continue;
            }
            let args = func.dfg.inst_args(i);
            if args.iter().any(|&a| bp_vals.contains(&func.dfg.resolve_aliases(a))) {
                return false;
            }
            if !bool_tree.is_empty()
                && args.iter().any(|&a| bool_tree.contains(&func.dfg.resolve_aliases(a)))
            {
                let rs = func.dfg.inst_results(i);
                if rs.is_empty()
                    || !rs
                        .iter()
                        .all(|&rr| bools.contains(&func.dfg.resolve_aliases(rr)))
                {
                    return false;
                }
            }
        }
    }
    let is_iv = dir == 1
        && coeff == 1
        && ins_eval(func, &off) == Some(0)
        && func.dfg.resolve_aliases(sh_base) == cnt.iv;
    let shift0 = Ins::Add(
        Box::new(Ins::Mul(
            Box::new(Ins::K(coeff)),
            Box::new(Ins::Val(cnt.iv0)),
        )),
        Box::new(off),
    );
    r.delta = pred;
    r.bitpack = Some(BitPack {
        is_mask,
        dir,
        shift0,
        is_iv,
    });
    true
}

fn make_bitpack_vconst(pos: &mut FuncCursor, elem: Type, vf: usize, bits: &[u32]) -> Value {
    let eb = elem.bytes() as usize;
    let vt = elem.by(vf as u32).unwrap();
    let mut bytes = Vec::with_capacity(vt.bytes() as usize);
    for &b in bits {
        let w = 1u64 << b;
        bytes.extend_from_slice(&w.to_le_bytes()[..eb]);
    }
    let c = pos.func.dfg.constants.insert(bytes.into());
    pos.ins().vconst(vt, c)
}

/// Hoist the bit-weight `vconst` vectors needed by `pack_masks_to_vec` into `cb`.
fn emit_bitpack_wconsts(
    pos: &mut FuncCursor,
    m_elem: Type,
    vf: usize,
    unroll: usize,
    dir: i64,
) -> Vec<Value> {
    let m_bits = m_elem.bits() as usize;
    let w = vf * unroll;
    if w <= m_bits {
        (0..unroll)
            .map(|g| {
                let bits: Vec<u32> = (0..vf)
                    .map(|l| {
                        let p = g * vf + l;
                        (if dir > 0 { p } else { w - 1 - p }) as u32
                    })
                    .collect();
                make_bitpack_vconst(pos, m_elem, vf, &bits)
            })
            .collect()
    } else if vf <= m_bits {
        // Chunked (`i16x8` with unroll=4): every chunk reuses the same `cg` masks.
        let cg = m_bits / vf;
        let cw = cg * vf;
        (0..cg)
            .map(|g| {
                let bits: Vec<u32> = (0..vf)
                    .map(|l| {
                        let p = g * vf + l;
                        (if dir > 0 { p } else { cw - 1 - p }) as u32
                    })
                    .collect();
                make_bitpack_vconst(pos, m_elem, vf, &bits)
            })
            .collect()
    } else {
        // `i8x16`: both 8-byte halves share [0..8] or [7..=0].
        let bits: Vec<u32> = (0..vf)
            .map(|l| {
                let k = l % m_bits;
                (if dir > 0 { k } else { m_bits - 1 - k }) as u32
            })
            .collect();
        vec![make_bitpack_vconst(pos, m_elem, vf, &bits)]
    }
}

fn or_tree(pos: &mut FuncCursor, mut vs: Vec<Value>) -> Value {
    debug_assert!(!vs.is_empty());
    while vs.len() > 1 {
        let mut next = Vec::with_capacity(vs.len().div_ceil(2));
        let mut it = vs.into_iter();
        while let Some(a) = it.next() {
            if let Some(b) = it.next() {
                next.push(pos.ins().bor(a, b));
            } else {
                next.push(a);
            }
        }
        vs = next;
    }
    vs[0]
}

fn widen_or_to(pos: &mut FuncCursor, mut v: Value, mut cur_bits: u32, target_bits: u32) -> Value {
    while cur_bits < target_bits {
        let lo = pos.ins().uwiden_low(v);
        let hi = pos.ins().uwiden_high(v);
        v = pos.ins().bor(lo, hi);
        cur_bits *= 2;
    }
    v
}

/// Pack `unroll` mask vectors (each `m_elem x vf`, lanes 0/-1) into a single
/// `aty`-lane vector whose lane-OR holds the `vf * unroll` bits in `0..W`.
fn pack_masks_to_vec(
    pos: &mut FuncCursor,
    ms: &[Value],
    m_elem: Type,
    aty: Type,
    dir: i64,
    wconsts: &[Value],
) -> Value {
    let m_bits = m_elem.bits() as usize;
    let vf = 128 / m_bits;
    let unroll = ms.len();
    let w = vf * unroll;
    if w <= m_bits {
        let masked: Vec<Value> = ms
            .iter()
            .zip(wconsts)
            .map(|(&m, &wc)| pos.ins().band(m, wc))
            .collect();
        let v = or_tree(pos, masked);
        widen_or_to(pos, v, m_elem.bits(), aty.bits())
    } else if vf <= m_bits {
        let cg = m_bits / vf;
        let nc = unroll / cg;
        let mut chunks = Vec::with_capacity(nc);
        for c in 0..nc {
            let masked: Vec<Value> = (0..cg)
                .map(|g| pos.ins().band(ms[c * cg + g], wconsts[g]))
                .collect();
            let v = or_tree(pos, masked);
            let mut vw = widen_or_to(pos, v, m_elem.bits(), aty.bits());
            let c_shift = if dir > 0 { c * m_bits } else { (nc - 1 - c) * m_bits };
            if c_shift > 0 {
                let sh = pos.ins().iconst(types::I32, c_shift as i64);
                vw = pos.ins().ishl(vw, sh);
            }
            chunks.push(vw);
        }
        or_tree(pos, chunks)
    } else {
        // `i8x16`: each group holds 16 bits across its low and high 8 bytes.
        let mask8 = wconsts[0];
        let mut groups = Vec::with_capacity(unroll);
        for (g, &m) in ms.iter().enumerate() {
            let b = pos.ins().band(m, mask8);
            let lo16 = pos.ins().uwiden_low(b);
            let hi16 = pos.ins().uwiden_high(b);
            let sh8 = pos.ins().iconst(types::I32, 8);
            let g16 = if dir > 0 {
                let hi_sh = pos.ins().ishl(hi16, sh8);
                pos.ins().bor(lo16, hi_sh)
            } else {
                let lo_sh = pos.ins().ishl(lo16, sh8);
                pos.ins().bor(lo_sh, hi16)
            };
            let mut vw = widen_or_to(pos, g16, 16, aty.bits());
            let g_shift = if dir > 0 { g * 16 } else { (unroll - 1 - g) * 16 };
            if g_shift > 0 {
                let sh = pos.ins().iconst(types::I32, g_shift as i64);
                vw = pos.ins().ishl(vw, sh);
            }
            groups.push(vw);
        }
        or_tree(pos, groups)
    }
}
