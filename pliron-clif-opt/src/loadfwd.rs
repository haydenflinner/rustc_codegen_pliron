//! Cross-block load forwarding on Cranelift IR (LLVM GVN's load elimination,
//! minus PRE). A location is a root (SSA pointer or stack slot) plus a
//! constant offset and a type. Unlike Cranelift's alias analysis, a store
//! only kills locations it may overlap: same root and overlapping bytes, or
//! any location when the roots may alias. Calls keep only isolated roots
//! (see `isolated`); atomics, fences and trapping (volatile) stores kill
//! everything. Only `notrap` loads/stores (all non-volatile accesses at -O)
//! are forwarded.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::entity::packed_option::ReservedValue;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::FuncRef;
use cranelift_codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, StackSlot, Type, Value, ValueDef, types,
};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;

const MAX_ENTRIES: usize = 512;
const MAX_ITERS: usize = 32;

/// Source of one lane when synthesizing a 128-bit vector load from
/// contiguous scalar or sub-vector entries in `av`.
enum VecLaneSrc {
    Scalar(Value),
    SubLane(Value, u8),
}

/// Plan for synthesizing a 128-bit little-endian vector load from `av`.
enum VecBuildPlan {
    Lanes(Vec<VecLaneSrc>),
    Pair64 {
        lo: Value,
        hi: Value,
        half_ty: Type,
    },
}

/// A forwarded load's replacement: an available value, or a select of the
/// two arms' forwarded values for `load (select c, pa, pb)` — niche
/// dispatch materialises field addresses this way (RangeInclusive's
/// `select exhausted, &start, &end`). Splitting is only emitted when both
/// arm locations forward, so no speculative load is introduced.
enum Fwd {
    /// A store re-writing the value the location already holds
    /// (`PLIRON_RSE`): memory is unchanged, remove it.
    Remove,
    V(Value),
    Sel { c: Value, t: Value, e: Value },
    /// Bits `shift..shift + bits(mty)` of a wider stored integer `v`,
    /// extended to the load's result type when it differs (`uloadN`/
    /// `sloadN`, `signed` for the latter). Little-endian.
    Narrow { v: Value, shift: u32, mty: Type, signed: bool },
    /// Constant bytes sliced out of an available `vconst` vector store
    /// (e.g. `u16x16::splat(8)` spilled as `vconst` then read lane-by-lane).
    Const { bits: u64, mty: Type, signed: bool },
    /// Same-size vector value reinterpreted via a little-endian `bitcast`
    /// (e.g. SLP `store.i16x8` forwarded to a memcpy `load.i64x2`).
    Bitcast(Value),
    /// Wide little-endian integer synthesized from contiguous narrow values
    /// already in `av` (e.g. four `store.i8`s into a stack temp feeding a
    /// `load.i32`, eliminating x86 store-to-load forwarding stalls).
    Join(Vec<(Value, u8)>),
    /// Scalar lane extracted from an available 128-bit little-endian vector
    /// store (`PLIRON_VEC_LOADFWD=1`), extended to the load's result type if
    /// needed (`uloadN`/`sloadN`).
    VecExtract {
        v: Value,
        lane: u8,
        mty: Type,
        signed: bool,
    },
    /// 128-bit little-endian vector synthesized from contiguous scalar or
    /// sub-vector stores already in `av` (`PLIRON_VEC_LOADFWD=1`), avoiding
    /// stack-slot assembly round-trips.
    VecBuild(VecBuildPlan),
    /// Re-read `rty`-typed `op` bytes from `(addr, offset)` — the
    /// covering store's value is itself a `load` and the source bytes
    /// are still available, so the stack round-trip is bypassed (LLVM
    /// memcpyopt's memcpy→load forwarding: brotli's `sub_match!` reads
    /// u64s back out of `clone_from_slice` buffers).
    SrcLoad {
        op: Opcode,
        addr: Value,
        offset: i32,
        rty: Type,
        flags: cranelift_codegen::ir::MemFlagsData,
    },
}

/// An available integer covering `[off, off + bytes)` of root `r` from a
/// wider store: `(value, bit shift)`. regex's `cached_state` stored an
/// `ip: usize` to a stack slot and reloaded its low half (`u32::try_from`).
fn narrow_src(func: &Function, av: &Avail, r: Root, off: i64, bytes: u32) -> Option<(Value, u32)> {
    // Narrowest covering store first.
    min_match(av, |l| (l.2.bytes(), loc_key(l)), |&(r2, o2, t2), v| {
        (r2 == r
            && t2.is_int()
            && !t2.is_vector()
            && t2.bits() <= 64
            && t2.bytes() > bytes
            && func.dfg.value_type(v) == t2
            && o2 <= off
            && off
                .checked_add(i64::from(bytes))
                .zip(o2.checked_add(i64::from(t2.bytes())))
                .is_some_and(|(end, cov_end)| end <= cov_end))
        .then(|| (v, ((off - o2) * 8) as u32))
    })
}

/// Extract the little-endian bytes of a compile-time constant vector value
/// (`Vconst` or `Splat` of `Iconst`/`F32const`/`F64const`, peeling `Bitcast`).
fn const_vec_bytes(func: &Function, v: Value) -> Option<([u8; 16], usize)> {
    let mut cur = func.dfg.resolve_aliases(v);
    for _ in 0..4 {
        let d = func.dfg.value_def(cur).inst()?;
        match func.dfg.insts[d] {
            InstructionData::UnaryConst {
                opcode: Opcode::Vconst,
                constant_handle,
            } => {
                let data = func.dfg.constants.get(constant_handle).as_slice();
                if data.len() > 16 {
                    return None;
                }
                let mut out = [0u8; 16];
                out[..data.len()].copy_from_slice(data);
                return Some((out, data.len()));
            }
            InstructionData::Unary {
                opcode: Opcode::Splat,
                arg,
            } => {
                let vty = func.dfg.value_type(cur);
                let vbytes = vty.bytes() as usize;
                let lane = func.dfg.resolve_aliases(arg);
                let lty = func.dfg.value_type(lane);
                let esz = lty.bytes() as usize;
                if vbytes > 16 || !matches!(esz, 1 | 2 | 4 | 8) || vbytes % esz != 0 {
                    return None;
                }
                let ld = func.dfg.value_def(lane).inst()?;
                let bits: u64 = match func.dfg.insts[ld] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } if lty.is_int() => imm.bits() as u64,
                    InstructionData::UnaryIeee32 {
                        opcode: Opcode::F32const,
                        imm,
                    } if lty == cranelift_codegen::ir::types::F32 => u64::from(imm.bits()),
                    InstructionData::UnaryIeee64 {
                        opcode: Opcode::F64const,
                        imm,
                    } if lty == cranelift_codegen::ir::types::F64 => imm.bits(),
                    _ => return None,
                };
                let lb = bits.to_le_bytes();
                let mut out = [0u8; 16];
                for chunk in out[..vbytes].chunks_exact_mut(esz) {
                    chunk.copy_from_slice(&lb[..esz]);
                }
                return Some((out, vbytes));
            }
            InstructionData::Unary {
                opcode: Opcode::Bitcast,
                arg,
            } => {
                cur = func.dfg.resolve_aliases(arg);
            }
            _ => return None,
        }
    }
    None
}

/// Little-endian constant bytes covering `[off, off + bytes)` of root `r`
/// from an available `vconst` or `splat(const)` vector store.
fn vconst_src(func: &Function, av: &Avail, r: Root, off: i64, bytes: u32) -> Option<u64> {
    if !matches!(bytes, 1 | 2 | 4 | 8) {
        return None;
    }
    min_match(av, loc_key, |&(r2, o2, t2), v| {
        if r2 != r || !t2.is_vector() || func.dfg.value_type(v) != t2 || o2 > off {
            return None;
        }
        let end = off.checked_add(i64::from(bytes))?;
        let cov_end = o2.checked_add(i64::from(t2.bytes()))?;
        if end > cov_end {
            return None;
        }
        let (data, len) = const_vec_bytes(func, v)?;
        let start = usize::try_from(off - o2).ok()?;
        let slice = data.get(..len)?.get(start..start + bytes as usize)?;
        let mut buf = [0u8; 8];
        buf[..bytes as usize].copy_from_slice(slice);
        Some(u64::from_le_bytes(buf))
    })
}

/// Synthesize a wide little-endian scalar integer (`I16`, `I32`, or `I64`)
/// from contiguous narrow values in `av` (2×`I8`, 2×`I16`, 4×`I8`, or 2×`I32`),
/// eliminating narrow-store → wide-load store-forwarding stalls (e.g. 4-byte
/// pixel structs, `Span`, small tagged enums).
fn join_src(func: &Function, av: &Avail, i: Inst, r: Root, off: i64, ty: Type) -> Option<Vec<(Value, u8)>> {
    if let InstructionData::Load { flags, .. } = func.dfg.insts[i]
        && func.dfg.mem_flags[flags].explicit_endianness()
            == Some(cranelift_codegen::ir::Endianness::Big)
    {
        return None;
    }
    let plans: &[(Type, usize)] = match ty {
        types::I16 => &[(types::I8, 2)],
        types::I32 => &[(types::I16, 2), (types::I8, 4)],
        types::I64 => &[(types::I32, 2)],
        _ => return None,
    };
    for &(pty, count) in plans {
        let pbytes = i64::from(pty.bytes());
        let pbits = (pty.bytes() * 8) as u8;
        let mut parts = Vec::with_capacity(count);
        let mut ok = true;
        for k in 0..count {
            let Some(poff) = off.checked_add((k as i64) * pbytes) else {
                ok = false;
                break;
            };
            let Some(&v) = av.get(&(r, poff, pty)) else {
                ok = false;
                break;
            };
            if func.dfg.value_type(v) != pty {
                ok = false;
                break;
            }
            parts.push((v, (k as u8) * pbits));
        }
        if ok {
            return Some(parts);
        }
    }
    None
}

fn vec_canon_type(mty: Type) -> Option<Type> {
    match mty {
        types::I8 => Some(types::I8X16),
        types::I16 => Some(types::I16X8),
        types::I32 => Some(types::I32X4),
        types::I64 => Some(types::I64X2),
        types::F32 => Some(types::F32X4),
        types::F64 => Some(types::F64X2),
        _ => None,
    }
}

fn has_big_endian_store(func: &Function) -> bool {
    func.layout.blocks().any(|b| {
        func.layout.block_insts(b).any(|i| {
            matches!(
                func.dfg.insts[i],
                InstructionData::Store { flags, .. }
                    if func.dfg.mem_flags[flags].explicit_endianness()
                        == Some(cranelift_codegen::ir::Endianness::Big)
            )
        })
    })
}

/// Forward a little-endian scalar load (`load`/`uloadN`/`sloadN`) from an
/// aligned lane of an available 128-bit vector store.
fn vec_extract_src(
    func: &Function,
    av: &Avail,
    i: Inst,
    r: Root,
    off: i64,
    mty: Type,
    signed: bool,
) -> Option<Fwd> {
    if let InstructionData::Load { flags, .. } = func.dfg.insts[i]
        && func.dfg.mem_flags[flags].explicit_endianness()
            == Some(cranelift_codegen::ir::Endianness::Big)
    {
        return None;
    }
    vec_canon_type(mty)?;
    let bytes = i64::from(mty.bytes());
    let end = off.checked_add(bytes)?;
    min_match(av, loc_key, |&(r2, o2, vty), v| {
        if r2 != r
            || !vty.is_vector()
            || vty.bytes() != 16
            || func.dfg.value_type(v) != vty
            || o2 > off
        {
            return None;
        }
        let cov_end = o2.checked_add(16)?;
        let delta = off - o2;
        if end > cov_end || delta % bytes != 0 {
            return None;
        }
        let lane = u8::try_from(delta / bytes).ok()?;
        Some(Fwd::VecExtract { v, lane, mty, signed })
    })
}

/// Synthesize a 128-bit little-endian vector load from contiguous scalar or
/// sub-vector entries in `av` (e.g. `f32x4(a, b, c, d)` or `i64x2` lowered
/// through a 16-byte stack slot).
fn vec_build_src(
    func: &Function,
    av: &Avail,
    i: Inst,
    r: Root,
    off: i64,
    ty: Type,
) -> Option<Fwd> {
    if !ty.is_vector() || ty.bytes() != 16 {
        return None;
    }
    if let InstructionData::Load { flags, .. } = func.dfg.insts[i]
        && func.dfg.mem_flags[flags].explicit_endianness()
            == Some(cranelift_codegen::ir::Endianness::Big)
    {
        return None;
    }
    let lty = ty.lane_type();
    let eb = i64::from(lty.bytes());
    let n = usize::try_from(ty.lane_count()).ok()?;
    let mut lanes = Vec::with_capacity(n);
    let mut all_lanes = true;
    for k in 0..n {
        let Some(loff) = off.checked_add((k as i64) * eb) else {
            all_lanes = false;
            break;
        };
        if let Some(&v) = av.get(&(r, loff, lty))
            && func.dfg.value_type(v) == lty
        {
            lanes.push(VecLaneSrc::Scalar(v));
            continue;
        }
        let sub = min_match(av, loc_key, |&(r2, o2, svty), v| {
            if r2 != r
                || !svty.is_vector()
                || svty.bytes() >= 16
                || svty.lane_type() != lty
                || func.dfg.value_type(v) != svty
                || o2 > loff
            {
                return None;
            }
            let lend = loff.checked_add(eb)?;
            let send = o2.checked_add(i64::from(svty.bytes()))?;
            let delta = loff - o2;
            if lend > send || delta % eb != 0 {
                return None;
            }
            Some(VecLaneSrc::SubLane(v, u8::try_from(delta / eb).ok()?))
        });
        match sub {
            Some(src) => lanes.push(src),
            None => {
                all_lanes = false;
                break;
            }
        }
    }
    if all_lanes && lanes.len() == n {
        return Some(Fwd::VecBuild(VecBuildPlan::Lanes(lanes)));
    }
    let hi_off = off.checked_add(8)?;
    for half_ty in [types::I64, types::F64] {
        if let (Some(&lo), Some(&hi)) = (av.get(&(r, off, half_ty)), av.get(&(r, hi_off, half_ty)))
            && func.dfg.value_type(lo) == half_ty
            && func.dfg.value_type(hi) == half_ty
        {
            return Some(Fwd::VecBuild(VecBuildPlan::Pair64 { lo, hi, half_ty }));
        }
    }
    None
}

/// Bounded constant evaluation for addend-shaped expressions: `iconst`,
/// extends, and arithmetic on constants. `bunroll`'s clone constants
/// reach the loads wrapped in `ishl`/`imul`/`uextend` chains —
/// `(idx<<3)*1` — that the plain `iconst` peel can't see as an offset.
fn keval(func: &Function, ps: &VMap<Value>, na: &FxHashSet<Value>, v: Value, d: u32) -> Option<i64> {
    if d == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(psrc(ps, na, func, v));
    let i = func.dfg.value_def(v).inst()?;
    Some(match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => imm.bits(),
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => {
            let a = func.dfg.resolve_aliases(arg);
            let bits = func.dfg.value_type(a).bits();
            let k = keval(func, ps, na, arg, d - 1)?;
            if bits >= 64 { k } else { k & ((1i64 << bits) - 1i64) }
        }
        InstructionData::Unary {
            opcode: Opcode::Sextend,
            arg,
        } => {
            let a = func.dfg.resolve_aliases(arg);
            let bits = func.dfg.value_type(a).bits();
            let k = keval(func, ps, na, arg, d - 1)?;
            if bits >= 64 { k } else { (k << (64 - bits)) >> (64 - bits).min(63) }
        }
        InstructionData::Binary { opcode, args } => {
            let a = keval(func, ps, na, args[0], d - 1)?;
            let b = keval(func, ps, na, args[1], d - 1)?;
            let sh = (b as u64 % u64::from(func.dfg.ctrl_typevar(i).bits())) as u32;
            match opcode {
                Opcode::Iadd => a.wrapping_add(b),
                Opcode::Isub => a.wrapping_sub(b),
                Opcode::Imul => a.wrapping_mul(b),
                Opcode::Ishl => a.wrapping_shl(sh),
                Opcode::Ushr => ((a as u64) >> sh) as i64,
                Opcode::Band => a & b,
                Opcode::Bor => a | b,
                Opcode::Bxor => a ^ b,
                _ => return None,
            }
        }
        _ => return None,
    })
}

/// `nm.pair` plus an `iadd base, <const expr>` peel — the offset the
/// constant-evaluated addend contributes. Used only on the `SRCCOPY`
/// path so the rest of the machinery's loc naming is untouched.
fn kpair(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    nm: &NrMemo,
    v: Value,
) -> ((Root, i64), (Root, i64)) {
    let mut v = func.dfg.resolve_aliases(psrc(ps, na, func, v));
    let mut off = 0i64;
    for _ in 0..8 {
        let Some(i) = func.dfg.value_def(v).inst() else { break };
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = func.dfg.insts[i]
        else {
            break;
        };
        if let Some(k) = keval(func, ps, na, args[1], 6) {
            off = off.wrapping_add(k);
            v = func.dfg.resolve_aliases(psrc(ps, na, func, args[0]));
        } else if let Some(k) = keval(func, ps, na, args[0], 6) {
            off = off.wrapping_add(k);
            v = func.dfg.resolve_aliases(psrc(ps, na, func, args[1]));
        } else {
            break;
        }
    }
    let ((r0, o0), (r, o)) = nm.pair(func, ps, na, v);
    ((r0, o0.wrapping_add(off)), (r, o.wrapping_add(off)))
}

/// `r[off .. off+bytes)` sits inside a covering store `store v` whose `v`
/// is itself a plain `load (q, qoff)` and the source location still maps
/// to `v` (no may-alias store since — the availability kill rules carry
/// that): the load can re-read the original memory instead of the copy.
/// `q` dominates the source load, which dominates the copy store, which
/// is available at this point, so the emitted address is in scope.
fn copy_src(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    nm: &NrMemo,
    av: &Avail,
    r: Root,
    off: i64,
    mty: Type,
) -> Option<(Value, i32, cranelift_codegen::ir::MemFlagsData)> {
    let bytes = i64::from(mty.bytes());
    let (v, o2, t2) = av
        .iter()
        .filter(|(l, _)| {
            l.0 == r
                && l.1 <= off
                && off
                    .checked_add(bytes)
                    .zip(l.1.checked_add(i64::from(l.2.bytes())))
                    .is_some_and(|(end, cov_end)| end <= cov_end)
        })
        .max_by_key(|(l, _)| (i64::from(l.2.bytes()), l.1))
        .map(|(l, &v)| (v, l.1, l.2))?;
    let ValueDef::Result(si, _) = func.dfg.value_def(func.dfg.resolve_aliases(v)) else {
        return None;
    };
    let InstructionData::Load { arg: q, offset: qo, .. } = func.dfg.insts[si] else {
        return None;
    };
    if func.dfg.insts[si].opcode() != Opcode::Load || !notrap(func, si) {
        return None;
    }
    let (rq, oq) = nm.pair(func, ps, na, q).1;
    let base = oq.wrapping_add(i64::from(i32::from(qo)));
    if av.get(&(rq, base, t2)) != Some(&v) {
        return None;
    }
    let d = off - o2;
    // The re-read's normalized location is `(rq, base + d)`; when that
    // is the querying load's own `(r, off)` the "forwarding" clones the
    // load onto itself — no bytes are saved, and the rewrite starves the
    // narrow-extraction branch behind it (brotli's histogram compaction
    // reloaded idx1/idx2 out of the wide pair copy it sat in).
    if rq == r && base.wrapping_add(d) == off {
        return None;
    }
    // `q`'s own normalization already carries `oq` — the emitted
    // `load (q, off)` covers only the field offset plus the byte delta.
    let offset = i32::try_from(i64::from(i32::from(qo)).checked_add(d)?).ok()?;
    let sdata = func.dfg.insts[si].memflags_data(&func.dfg)?;
    let mut flags = cranelift_codegen::ir::MemFlagsData::new().with_notrap();
    if let Some(e) = sdata.explicit_endianness() {
        flags = flags.with_endianness(e);
    }
    if sdata.aligned() && d % bytes == 0 {
        flags = flags.with_aligned(true);
    }
    Some((q, offset, flags))
}

/// Wide-vector form of `copy_src` for a temporary copy materialized in
/// narrower vector pieces. Rust's `repr(simd)`/aggregate copies often become
/// `store (load.i64x2 s+k), d+k` runs; a later `load.i64x4 d` cannot use the
/// single-store rule because no one piece covers it. When the pieces tile the
/// wide load exactly and all read one contiguous source range, re-read that
/// source at full width. The availability lookup for each source piece is the
/// same no-intervening-write proof `copy_src` uses; requiring the destination
/// pieces to start exactly at the running cursor keeps overlaps and gaps out.
fn copy_src_join(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    nm: &NrMemo,
    av: &Avail,
    i: Inst,
    r: Root,
    off: i64,
    mty: Type,
) -> Option<(Value, i32, cranelift_codegen::ir::MemFlagsData)> {
    if !mty.is_vector() || mty.bytes() < 32 {
        return None;
    }
    if func
        .dfg
        .insts[i]
        .memflags_data(&func.dfg)?
        .explicit_endianness()
        == Some(cranelift_codegen::ir::Endianness::Big)
    {
        return None;
    }
    let bytes = i64::from(mty.bytes());
    let end = off.checked_add(bytes)?;
    let mut pos = off;
    let mut first: Option<(Value, i32, Root, i64)> = None;
    let mut flags = cranelift_codegen::ir::MemFlagsData::new().with_notrap();
    let mut endian = None;
    let mut pieces = 0usize;
    while pos < end {
        let mut best: Option<((std::cmp::Reverse<u32>, (u8, u32, i64, usize)), Value, Type)> = None;
        for (l, &v) in av.iter() {
            let (r2, o2, t2) = *l;
            let tb = i64::from(t2.bytes());
            if r2 != r
                || o2 != pos
                || !t2.is_vector()
                || tb <= 0
                || pos.checked_add(tb).is_none_or(|p| p > end)
                || func.dfg.value_type(v) != t2
            {
                continue;
            }
            // Widest piece first, then the smallest location: not the
            // table's order (see `min_match`).
            let k = (std::cmp::Reverse(t2.bytes()), loc_key(l));
            if best.is_none_or(|(bk, _, _)| k < bk) {
                best = Some((k, v, t2));
            }
        }
        let (_, v, t2) = best?;
        let ValueDef::Result(si, _) = func.dfg.value_def(func.dfg.resolve_aliases(v)) else {
            return None;
        };
        let InstructionData::Load { arg: q, offset: qo, .. } = func.dfg.insts[si] else {
            return None;
        };
        if func.dfg.insts[si].opcode() != Opcode::Load || !notrap(func, si) {
            return None;
        }
        let sdata = func.dfg.insts[si].memflags_data(&func.dfg)?;
        if sdata.explicit_endianness() == Some(cranelift_codegen::ir::Endianness::Big) {
            return None;
        }
        let (rq, oq) = nm.pair(func, ps, na, q).1;
        let base = oq.wrapping_add(i64::from(i32::from(qo)));
        if av.get(&(rq, base, t2)) != Some(&v) {
            return None;
        }
        match first {
            None => {
                first = Some((q, i32::from(qo), rq, base));
                endian = sdata.explicit_endianness();
            }
            Some((_, _, rq0, base0)) => {
                if rq != rq0 || base != base0.wrapping_add(pos - off) {
                    return None;
                }
                if sdata.explicit_endianness() != endian {
                    return None;
                }
            }
        }
        pos = pos.checked_add(i64::from(t2.bytes()))?;
        pieces += 1;
    }
    if pos != end || pieces < 2 {
        return None;
    }
    let (q, qo, rq, base) = first?;
    if rq == r && base == off {
        return None;
    }
    if let Some(e) = endian {
        flags = flags.with_endianness(e);
    }
    Some((q, qo, flags))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Root {
    V(Value),
    S(StackSlot),
}

pub type Loc = (Root, i64, Type);
type Avail = FxHashMap<Loc, Value>;

/// A root set (`iso`, `ncc`) with a dense membership table beside it:
/// the dataflow's kill and call rules probe these for every available
/// location at every store and call, and an index into a table is
/// cheaper than a hash probe. The table covers values and slots up to
/// the largest member; anything past it is not a member.
#[derive(Debug, Default)]
pub struct RootSet {
    set: FxHashSet<Root>,
    v: Vec<bool>,
    s: Vec<bool>,
    /// PLIRON (`PLIRON_LOADFWD_LOADADD`): maps each load-only dynamic-offset
    /// `iadd` result `Root::V(res)` to its single underlying `cand` root `r`,
    /// so stores through `r` still kill cached reads through `res`.
    dyn_owner: FxHashMap<Root, Root>,
}

impl RootSet {
    pub fn new(set: FxHashSet<Root>) -> Self {
        Self::with_dyn_owner(set, FxHashMap::default())
    }
    pub fn with_dyn_owner(set: FxHashSet<Root>, dyn_owner: FxHashMap<Root, Root>) -> Self {
        use cranelift_codegen::entity::EntityRef as _;
        let (mut v, mut s) = (Vec::new(), Vec::new());
        for r in &set {
            let (t, i) = match *r {
                Root::V(x) => (&mut v, x.index()),
                Root::S(x) => (&mut s, x.index()),
            };
            if i >= t.len() {
                t.resize(i + 1, false);
            }
            t[i] = true;
        }
        RootSet { set, v, s, dyn_owner }
    }
    #[inline]
    pub fn contains(&self, r: &Root) -> bool {
        use cranelift_codegen::entity::EntityRef as _;
        match *r {
            Root::V(x) => self.v.get(x.index()).copied().unwrap_or(false),
            Root::S(x) => self.s.get(x.index()).copied().unwrap_or(false),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }
    pub fn set(&self) -> &FxHashSet<Root> {
        &self.set
    }
}

/// Membership for [`may_write_iso`], which takes either kind of set.
pub trait RootMember {
    fn has(&self, r: &Root) -> bool;
    /// Whether `child` is a load-only dynamic-offset `iadd` derived from
    /// `owner` (`PLIRON_LOADFWD_LOADADD`).
    fn owns(&self, _child: &Root, _owner: &Root) -> bool {
        false
    }
}

impl RootMember for FxHashSet<Root> {
    fn has(&self, r: &Root) -> bool {
        self.contains(r)
    }
}

impl RootMember for RootSet {
    fn has(&self, r: &Root) -> bool {
        self.contains(r)
    }
    fn owns(&self, child: &Root, owner: &Root) -> bool {
        !self.dyn_owner.is_empty() && self.dyn_owner.get(child) == Some(owner)
    }
}

/// Per-block dataflow state, dense by block number: the `get`/`insert`
/// of the `FxHashMap<Block, _>` it replaces, without hashing a block or
/// moving the tables on a rehash. A block made after the map was sized
/// (`pre`'s edge splits) reads as absent, as a hash miss did.
struct BlockOut<T> {
    v: Vec<Option<T>>,
}

impl<T> Default for BlockOut<T> {
    fn default() -> Self {
        BlockOut { v: Vec::new() }
    }
}

impl<T> BlockOut<T> {
    #[inline]
    fn get(&self, b: &Block) -> Option<&T> {
        self.v.get(cranelift_codegen::entity::EntityRef::index(*b))?.as_ref()
    }
    fn insert(&mut self, b: Block, x: T) {
        let i = cranelift_codegen::entity::EntityRef::index(b);
        if i >= self.v.len() {
            self.v.resize_with(i + 1, || None);
        }
        self.v[i] = Some(x);
    }
}

/// A total order on locations that does not depend on the hash table:
/// value roots before slot roots, then entity number, offset, type.
fn loc_key(&(r, o, t): &Loc) -> (u8, u32, i64, usize) {
    match r {
        Root::V(v) => (0, v.as_u32(), o, t.index()),
        Root::S(s) => (1, s.as_u32(), o, t.index()),
    }
}

/// The match of `f` at the location `rank` puts first. A first-match scan
/// (`av.iter().find_map`) answers by the table's iteration order, which
/// follows its insert/remove history and the hashbrown version, not the
/// IR: when two available values both match (`narrow_src`: an `i64` and
/// an `i32` store covering the same byte), the pick must not move when
/// the table is rebuilt or filtered in another order. `rank` must be
/// injective (end it with [`loc_key`]).
fn min_match<K: Ord, T>(
    av: &Avail,
    rank: impl Fn(&Loc) -> K,
    mut f: impl FnMut(&Loc, Value) -> Option<T>,
) -> Option<T> {
    let mut best: Option<(K, T)> = None;
    for (l, &v) in av {
        let k = rank(l);
        if best.as_ref().is_some_and(|(bk, _)| *bk <= k) {
            continue;
        }
        if let Some(x) = f(l, v) {
            best = Some((k, x));
        }
    }
    best.map(|(_, x)| x)
}

type Region = pliron::context::Ptr<pliron::basic_block::BasicBlock>;

/// `cur` is inside region `target` (or is it): regions nest through
/// `region_parent` — same walk licm does for scoped loads.
pub fn in_region(cur: Region, target: Region, rpar: &pliron::cols::ColMap<Region, Region>) -> bool {
    let mut r = Some(cur);
    while let Some(x) = r {
        if x == target {
            return true;
        }
        r = rpar.get(x).copied().filter(|&n| n != x);
    }
    false
}

/// Block params that always carry one value: every predecessor passes the
/// same argument (or the param itself — a loop-carried passthrough, like
/// `partition`'s `pivot` threaded through the scan loop). Such a param is
/// that value for analysis purposes. Maps param → that value.
/// `proots::alias_map` computes the relation (reachable edges only —
/// args on unreachable edges are indistinguishable from absent ones).
pub fn param_src(func: &Function) -> VMap<Value> {
    crate::proots::alias_map(func)
}

/// Chase `param_src` links (plus value aliases) to the value `v` provably
/// always equals. Bounded: param chains are short, and cycles can't occur
/// in valid SSA — a param can only feed blocks it dominates.
pub fn psrc(
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    func: &Function,
    mut v: Value,
) -> Value {
    for _ in 0..16 {
        if na.contains(&v) {
            return v;
        }
        v = func.dfg.resolve_aliases(v);
        if na.contains(&v) {
            return v;
        }
        match ps.get(&v) {
            Some(&s) if s != v => v = s,
            _ => return v,
        }
    }
    v
}

/// The (dst block, param index) the `j`th branch-arg use of `i` feeds —
/// `j` counts only `BlockArg::Value`s, matching `inst_values`' ordering.
/// `None` for exception-context uses, which can't be traced.
fn fwd_arg(func: &Function, i: Inst, mut j: usize) -> Option<(Block, usize)> {
    for bc in
        func.dfg.insts[i].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
    {
        for (pos, a) in bc.args(&func.dfg.value_lists).enumerate() {
            if a.as_value().is_some() {
                if j == 0 {
                    return Some((bc.block(&func.dfg.value_lists), pos));
                }
                j -= 1;
            }
        }
    }
    None
}

/// Bounds below this are "small": `base + x` can't wrap a real
/// pointer, so `x`'s contribution to the byte offset is provably `≥ 0`.
const BND_CAP: u64 = 1 << 32;

pub fn root(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    v: Value,
) -> (Root, i64) {
    root_min(func, ps, na, None, v)
}

/// `root` with a lower-bound result: when `bnd` is given, an `iadd`
/// also peels through an operand `bnd` proves `< BND_CAP` (provably
/// nonneg and wrap-safe — `bnd` bounds unsigned values). The returned
/// offset is then only a *minimum*: the value may sit further into
/// `(Root, ...)`'s object. Callers may rely on "addr ≥ root + off",
/// never on exact byte equality.
fn root_min(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    bnd: Option<&VMap<u64>>,
    v: Value,
) -> (Root, i64) {
    // Check the un-resolved value too: a scope root may itself be an
    // alias (`region_frozen_op`'s clone operand often is), and stopping
    // before the peel keeps the scope name as the root.
    if !na.is_empty() && na.contains(&v) {
        return (Root::V(v), 0);
    }
    let mut v = func.dfg.resolve_aliases(v);
    let mut off = 0i64;
    for _ in 0..16 {
        // A `noalias` value is its own scope root: the name carries the
        // alias class (`&v[1..]` computes `pivot + 8` but is a different
        // object), so resolve no further.
        if !na.is_empty() && na.contains(&v) {
            break;
        }
        // A single-source param is its source (`param_src`); keep peeling.
        if let Some(&s) = ps.get(&v) {
            v = func.dfg.resolve_aliases(s);
            continue;
        }
        let Some(i) = func.dfg.value_def(v).inst() else {
            break;
        };
        match func.dfg.insts[i] {
            InstructionData::StackAddr {
                stack_slot, offset, ..
            } => {
                return (
                    Root::S(stack_slot),
                    off.wrapping_add(i64::from(i32::from(offset))),
                );
            }
            // `black_box` hides the value, not the object: its result
            // names the input's exact pointee. The op still clobbers
            // memory where it sits (`can_store`), so no ordering is
            // lost — the peel only sharpens identity.
            InstructionData::Unary {
                opcode: Opcode::BlackBox,
                arg,
            } => v = arg,
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                let c = |x: Value| match &func.dfg.insts[func.dfg.value_def(x).inst()?] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => Some(imm.bits()),
                    _ => None,
                };
                let (a, b) = (psrc(ps, na, func, args[0]), psrc(ps, na, func, args[1]));
                if let Some(k) = c(b) {
                    off = off.wrapping_add(k);
                    v = a;
                } else if let Some(k) = c(a) {
                    off = off.wrapping_add(k);
                    v = b;
                } else if let Some(bd) = bnd {
                    // `x + small`: the bounded operand is provably
                    // nonneg, so the result's offset only grows. Check
                    // the raw arg too — a bounded param's bound lives
                    // under the param, not the resolved source.
                    let small = |raw: Value, res: Value| {
                        [func.dfg.resolve_aliases(raw), res]
                            .into_iter()
                            .any(|x| bd.get(&x).is_some_and(|&u| u < BND_CAP))
                    };
                    if small(args[1], b) {
                        v = a;
                    } else if small(args[0], a) {
                        v = b;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (Root::V(v), off)
}

/// Every value `root_min`'s bounded `iadd` peel can look up in `bnd`:
/// both operands of each layout `iadd`, resolved, and each resolved
/// value along their `ps` chains (`psrc` may stop anywhere on one,
/// depending on the scope stops it is given).
fn bnd_roots(func: &Function, ps: &VMap<Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[i]
            else {
                continue;
            };
            for a in args {
                let mut v = a;
                for _ in 0..64 {
                    v = func.dfg.resolve_aliases(v);
                    out.push(v);
                    match ps.get(&v) {
                        Some(&s) if s != v => v = s,
                        _ => break,
                    }
                }
            }
        }
    }
    out
}

/// Param-level `root_min`: `p`'s bound in `(root, min offset)` when
/// every reachable in-edge source lower-bounds into the same root.
/// `p + k` self-feeds with `k ≥ 0` are skipped — they can only push the
/// cursor further in (a `k < 0` self-feed fails the param: it would
/// slide the bound back under the entry edge's base). Unlike the
/// `param`-class checks in `isolated`, the result is used *only* to
/// prove a store's disjointness in `kill` — never as a loc key — so a
/// `base + k` cursor posing as its base is harmless here.
fn pmroots(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    bnd: &VMap<u64>,
    pf: &crate::proots::Facts,
) -> VMap<(Root, i64)> {
    let blocked: FxHashSet<Value> = pf.blocked.iter().copied().collect();
    let mut byp: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
    for &(p, a) in &pf.edge {
        byp.entry(p).or_default().push(a);
    }
    let mut pm: VMap<(Root, i64)> = VMap::default();
    loop {
        let mut changed = false;
        for (&p, srcs) in &byp {
            if pm.contains_key(&p) || blocked.contains(&p) {
                continue;
            }
            let mut acc: Option<(Root, i64)> = None;
            let mut ok = true;
            for &a in srcs {
                let (mut r, mut k) = root_min(func, ps, na, Some(bnd), a);
                // A `V(q)` root for an unsolved param `q` is a fine
                // terminal root — `p ≥ q + k` is still a true bound; it
                // just won't match locs keyed under q's deeper root.
                if let Root::V(q) = r
                    && q != p
                    && let Some(&(qr, qo)) = pm.get(&q)
                {
                    r = qr;
                    k = k.wrapping_add(qo);
                }
                if r == Root::V(p) {
                    // `p` fed by `p + k`: preserves `p ≥ base` iff `k ≥ 0`.
                    if k < 0 {
                        ok = false;
                        break;
                    }
                    continue;
                }
                match &mut acc {
                    None => acc = Some((r, k)),
                    Some((ar, am)) if *ar == r => *am = (*am).min(k),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && let Some((r, m)) = acc {
                pm.insert(p, (r, m));
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    pm
}

pub fn notrap(func: &Function, i: Inst) -> bool {
    func.dfg.insts[i].memflags().is_some()
        && func.dfg.insts[i].memflags_trap_code(&func.dfg).is_none()
}

/// `root` with no `noalias` scope stops: peel scope names to the concrete
/// object underneath. Two scope roots are provably distinct objects only
/// when both peels bottom out somewhere disjoint — today, separate
/// `stack_addr`s. Returning `(V(v), off)` means "unresolved", not
/// "different object": callers must keep treating it as may-alias.
pub fn concrete(func: &Function, ps: &VMap<Value>, v: Value) -> (Root, i64) {
    root(func, ps, &FxHashSet::default(), v)
}

/// Arm decomposition of an address: the set of `(root, lo, hi)`
/// alternatives it can take — `root + o` for some arm, with `o ∈ [lo,
/// hi]` (inclusive bounds). A `select` and a param fed by several edge
/// args union their arms (the `SmallVec` spilled/inline merge: `z.data`
/// is either `z + 8` or the loaded heap pointer); `iadd` accumulates
/// constant offsets and `bnd`-bounded dynamic addends (`bnd` gives a
/// value's unsigned range at the query point — a range that reaches
/// the type's top is no bound). An operand that resolves no further
/// leafs at its own `(V, lo, hi)`, so the arm set always covers the
/// real address — callers must keep treating `V` roots as may-alias.
///
/// `concrete` alone can't answer `clobbers` for such addresses: it
/// bails to `(V(addr), 0)` on the merge, which neither byte-compares
/// against a sibling-field loc nor proves the heap arm's provenance.
/// Capped at `MAX_ARMS`: past it a wild `(V, MIN, MAX)` arm keeps the
/// set sound.
pub fn addr_arms(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    bnd: &mut dyn FnMut(&Function, Value) -> Option<(u64, u64)>,
    v: Value,
) -> Vec<(Root, i64, i64)> {
    const MAX_ARMS: usize = 16;
    let mut out: Vec<(Root, i64, i64)> = Vec::new();
    let mut full = false;
    arms_rec(func, ps, pf, bnd, v, 0, 0, 0, &mut out, MAX_ARMS, &mut full);
    if full || out.is_empty() {
        return vec![(Root::V(func.dfg.resolve_aliases(v)), i64::MIN, i64::MAX)];
    }
    // Same-root arms merge to their union reach; `V` arms whose values
    // resolve to the same root merge likewise (already resolved on
    // push — `Root` is the dedup key).
    out.sort_by_key(|&(r, lo, hi)| (root_key(&r), lo, hi));
    let mut merged: Vec<(Root, i64, i64)> = Vec::with_capacity(out.len());
    for (r, lo, hi) in out {
        match merged.last_mut() {
            Some((r2, lo2, hi2)) if *r2 == r => {
                *lo2 = (*lo2).min(lo);
                *hi2 = (*hi2).max(hi);
            }
            _ => merged.push((r, lo, hi)),
        }
    }
    merged
}

fn root_key(r: &Root) -> u64 {
    match r {
        Root::V(v) => (v.as_u32() as u64) << 1,
        Root::S(ss) => ((ss.as_u32() as u64) << 1) | 1,
    }
}

/// Whether `a`'s value derives from `needle` through its operand tree
/// (bounded — the answer matters only for near-loop-carried chains).
fn contains(func: &Function, a: Value, needle: Value, depth: u32) -> bool {
    let a = func.dfg.resolve_aliases(a);
    if a == needle {
        return true;
    }
    if depth >= 8 {
        return false;
    }
    match func.dfg.value_def(a) {
        ValueDef::Result(i, _) => func
            .dfg
            .inst_args(i)
            .iter()
            .any(|&x| contains(func, x, needle, depth + 1)),
        _ => false,
    }
}

fn push_arm(out: &mut Vec<(Root, i64, i64)>, max: usize, r: Root, lo: i64, hi: i64) {
    if out.len() < max {
        out.push((r, lo, hi));
    }
}

fn arms_rec(
    func: &Function,
    ps: &VMap<Value>,
    pf: &crate::proots::Facts,
    bnd: &mut dyn FnMut(&Function, Value) -> Option<(u64, u64)>,
    v: Value,
    lo: i64,
    hi: i64,
    depth: u32,
    out: &mut Vec<(Root, i64, i64)>,
    max: usize,
    full: &mut bool,
) {
    const MAX_DEPTH: u32 = 16;
    // Once `out` is full the set is already a truncated superset —
    // stop the traversal (the alternatives — keep decomposing into a
    // dropped tail or fold to a wild arm — either burn exponential
    // time or lose the roots the checks need).
    if out.len() >= max {
        *full = true;
        return;
    }
    let v = func.dfg.resolve_aliases(v);
    if depth >= MAX_DEPTH {
        push_arm(out, max, Root::V(v), lo, hi);
        return;
    }
    // A single-source param is its source (`param_src`); a multi-source
    // param unions every incoming edge's arm.
    if let Some(&s) = ps.get(&v) {
        arms_rec(func, ps, pf, bnd, s, lo, hi, depth + 1, out, max, full);
        return;
    }
    match func.dfg.value_def(v) {
        ValueDef::Param(..) => {
            match pf.detail.get(&v) {
                _ if pf.blocked.contains(&v) => push_arm(out, max, Root::V(v), lo, hi),
                Some(det) if !det.is_empty() => {
                    let det = det.clone();
                    let before = out.len();
                    let mut self_derived = false;
                    for &(_, _, _, a) in det.iter() {
                        let a2 = func.dfg.resolve_aliases(a);
                        // A self-edge just propagates the param's own
                        // value — it introduces no root the other
                        // edges don't already cover.
                        if a2 == v {
                            continue;
                        }
                        // An arg derived from the param itself (a
                        // loop IV's `v4 + 1` back-edge) contributes
                        // the same roots with a per-iteration shift;
                        // wild high offsets cover any count.
                        if contains(func, a2, v, 0) {
                            self_derived = true;
                            continue;
                        }
                        // A `bnd`-bounded arg is an integer, not a
                        // pointer — its contribution is an offset, not
                        // a base arm (the sibling `iadd` interpretation
                        // already accounts for it).
                        if bnd(func, a).is_some() {
                            continue;
                        }
                        arms_rec(func, ps, pf, bnd, a, lo, hi, depth + 1, out, max, full);
                        if *full {
                            return;
                        }
                    }
                    if self_derived {
                        for (_, _, hi2) in out[before..].iter_mut() {
                            *hi2 = i64::MAX;
                        }
                    }
                    // Every arg was an integer or self-derived: `v` is
                    // provably not a pointer — it contributes no arms
                    // of its own (its value feeds the offset). Unknown
                    // provenance falls through to the wild param arm.
                    if out.len() == before && !self_derived && bnd(func, v).is_none() {
                        push_arm(out, max, Root::V(v), lo, hi);
                    }
                }
                _ => push_arm(out, max, Root::V(v), lo, hi),
            }
        }
        ValueDef::Union(..) => push_arm(out, max, Root::V(v), lo, hi),
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::StackAddr {
                stack_slot, offset, ..
            } => push_arm(
                out,
                max,
                Root::S(stack_slot),
                lo.saturating_add(i64::from(i32::from(offset))),
                hi.saturating_add(i64::from(i32::from(offset))),
            ),
            InstructionData::Unary {
                opcode: Opcode::BlackBox,
                arg,
            } => arms_rec(func, ps, pf, bnd, arg, lo, hi, depth + 1, out, max, full),
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [x, y],
            } => {
                let c = |x: Value| match &func.dfg.insts[func.dfg.value_def(x).inst()?] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => Some(imm.bits()),
                    _ => None,
                };
                let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                if let Some(k) = c(y) {
                    arms_rec(func, ps, pf, bnd, x, lo.saturating_add(k), hi.saturating_add(k), depth + 1, out, max, full);
                } else if let Some(k) = c(x) {
                    arms_rec(func, ps, pf, bnd, y, lo.saturating_add(k), hi.saturating_add(k), depth + 1, out, max, full);
                } else {
                    // Both interpretations stay: either operand can be
                    // the pointer — a `bnd` bound is a value-range fact,
                    // not proof the operand isn't a pointer (a masked or
                    // shifted pointer stays bounded, and wasm pointers
                    // fit any small bound). Each side's base arms take
                    // the other's range as their addend, a `[0, ∞)`
                    // addend when unbounded (a pointer plus a u64
                    // addend can't wrap back under its base — the same
                    // model `root_min`'s `bnd` peel uses).
                    let ax = bnd(func, x).map(|(l, h)| (l as i64, h.min(i64::MAX as u64) as i64));
                    let ay = bnd(func, y).map(|(l, h)| (l as i64, h.min(i64::MAX as u64) as i64));
                    let (axl, axh) = ax.unwrap_or((0, i64::MAX));
                    let (ayl, ayh) = ay.unwrap_or((0, i64::MAX));
                    arms_rec(func, ps, pf, bnd, y, lo.saturating_add(axl), hi.saturating_add(axh), depth + 1, out, max, full);
                    if *full {
                        return;
                    }
                    arms_rec(func, ps, pf, bnd, x, lo.saturating_add(ayl), hi.saturating_add(ayh), depth + 1, out, max, full);
                }
            }
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args: [_, t, e],
            } => {
                arms_rec(func, ps, pf, bnd, t, lo, hi, depth + 1, out, max, full);
                if *full {
                    return;
                }
                arms_rec(func, ps, pf, bnd, e, lo, hi, depth + 1, out, max, full);
            }
            _ => push_arm(out, max, Root::V(v), lo, hi),
        },
    }
}

/// `root` normalized for disjointness/dereferenceability checks: when a
/// `V` scope name (`noalias` param, operand-frozen operand) peels to a
/// `stack_addr`, report the slot itself so two scoped pointers into
/// different locals compare disjoint like any other slot pair.
pub fn norm_root(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    v: Value,
) -> (Root, i64) {
    root_pair(func, ps, na, v).1
}

/// `root` plus its `norm_root` normalization in one peel: `((raw, off),
/// (norm, off))`. The raw root keeps the scope name (`ofz` bounds are
/// measured from the operand); the normalized root names the concrete
/// object — locs keyed by it unify scoped and direct accesses of one
/// slot, and stores to other slots are disjoint without `iso`.
pub fn root_pair(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    v: Value,
) -> ((Root, i64), (Root, i64)) {
    let (r, o) = root(func, ps, na, v);
    let n = match r {
        Root::V(rv) => match concrete(func, ps, rv) {
            (Root::S(ss), so) => (Root::S(ss), o.wrapping_add(so)),
            _ => (r, o),
        },
        _ => (r, o),
    };
    ((r, o), n)
}

/// Per-phase memo of root/normalization walks — `ps`/`na`/`na0`/
/// `bnd`/`pm` are fixed while a phase analyzes (`func` mutates only
/// through the collected edits and add-only `pre` inserts), so a base
/// pointer repeats its ≤16-hop chain walk once per phase, not once
/// per load/store/fixpoint round. `pair` also serves `norm_root`
/// (it's `root_pair`'s `.1`); `n0` covers the `na0` name; `rm` is
/// `ms_of`'s bounded `root_min`. Dense (`VMap`): `transfer` probes
/// them for every address it meets, fixpoint round after round.
#[derive(Default)]
struct NrMemo {
    /// [`lin_form`] per address value.
    lin: std::cell::RefCell<VMap<Option<Lin>>>,
    pair: std::cell::RefCell<VMap<((Root, i64), (Root, i64))>>,
    n0: std::cell::RefCell<VMap<(Root, i64)>>,
    rm: std::cell::RefCell<VMap<(Root, i64)>>,
}

impl NrMemo {
    fn lin(&self, func: &Function, v: Value) -> Option<Lin> {
        *self.lin.borrow_mut().or_insert_with(v, || lin_form(func, v))
    }

    fn pair(
        &self,
        func: &Function,
        ps: &VMap<Value>,
        na: &FxHashSet<Value>,
        v: Value,
    ) -> ((Root, i64), (Root, i64)) {
        *self.pair.borrow_mut().or_insert_with(v, || root_pair(func, ps, na, v))
    }

    fn n0(
        &self,
        func: &Function,
        ps: &VMap<Value>,
        na0: &FxHashSet<Value>,
        v: Value,
    ) -> (Root, i64) {
        *self.n0.borrow_mut().or_insert_with(v, || norm_root(func, ps, na0, v))
    }

    fn rm(
        &self,
        func: &Function,
        ps: &VMap<Value>,
        na: &FxHashSet<Value>,
        bnd: &VMap<u64>,
        v: Value,
    ) -> (Root, i64) {
        *self.rm.borrow_mut().or_insert_with(v, || root_min(func, ps, na, Some(bnd), v))
    }
}

/// `PLIRON_LINDIS`: an address as `base + scale * idx + k`, exactly
/// (modulo 2^64). Two addresses with the same `base`, `idx` and `scale`
/// differ by exactly the difference of their `k`s, so their accesses are
/// disjoint when those byte ranges are. Unrolled copies of `a[i]`,
/// `a[i + 1]`: `base + ((i + 1) << 2)` against `base + (i << 2)`, which
/// `root` sees as two unrelated pointers (brotli's literal-cost prefix sum
/// reloaded `a[i]` after every store to `a[i + 1]`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Lin {
    pub base: Value,
    pub idx: Value,
    pub scale: i64,
    pub k: i64,
}

static LINDIS: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LINDIS", "1"));

/// [`Lin`] of address `v`: `iadd(base, s)` where `s` is `ishl(t, c)`,
/// `imul(t, c)` (constant `c`) or, with scale 1, `t` itself, and `t`
/// peels `iadd(x, const)` chains down to `idx`. Pointer-width integers
/// only: a narrower index would wrap before it is scaled.
pub fn lin_form(func: &Function, v: Value) -> Option<Lin> {
    let ty = func.dfg.value_type(v);
    let iconst = |x: Value| match func.dfg.insts[func.dfg.value_def(x).inst()?] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    };
    let def = |x: Value| -> Option<(Opcode, [Value; 2])> {
        match func.dfg.insts[func.dfg.value_def(x).inst()?] {
            InstructionData::Binary { opcode, args } => Some((
                opcode,
                [func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1])],
            )),
            _ => None,
        }
    };
    // `t` as `idx + k` (constant `k`), through at most 8 adds.
    let peel = |mut t: Value| -> (Value, i64) {
        let mut k = 0i64;
        for _ in 0..8 {
            match def(t) {
                Some((Opcode::Iadd, [a, b])) if func.dfg.value_type(t) == ty => {
                    if let Some(c) = iconst(b) {
                        k = k.wrapping_add(c);
                        t = a;
                    } else if let Some(c) = iconst(a) {
                        k = k.wrapping_add(c);
                        t = b;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        (t, k)
    };
    // A scaled index: `(idx, scale, k)`.
    let scaled = |s: Value| -> Option<(Value, i64, i64)> {
        if func.dfg.value_type(s) != ty {
            return None;
        }
        let (op, [a, b]) = def(s)?;
        let scale = match op {
            Opcode::Ishl => {
                let c = iconst(b)?;
                if !(0..=6).contains(&c) {
                    return None;
                }
                1i64 << c
            }
            Opcode::Imul => {
                let c = iconst(b)?;
                if !(1..=4096).contains(&c) {
                    return None;
                }
                c
            }
            _ => return None,
        };
        let (idx, k) = peel(a);
        Some((idx, scale, k.wrapping_mul(scale)))
    };
    let (op, [a, b]) = def(v)?;
    if op != Opcode::Iadd || func.dfg.value_type(a) != ty || func.dfg.value_type(b) != ty {
        return None;
    }
    if let Some((idx, scale, k)) = scaled(b) {
        return Some(Lin { base: a, idx, scale, k });
    }
    if let Some((idx, scale, k)) = scaled(a) {
        return Some(Lin { base: b, idx, scale, k });
    }
    // Scale 1: `x + (y + k)`; the pair is unordered, so name it by value
    // number.
    let (pa, ka) = peel(a);
    let (pb, kb) = peel(b);
    if ka == 0 && kb == 0 {
        return None;
    }
    let (base, idx) = if pa.as_u32() <= pb.as_u32() { (pa, pb) } else { (pb, pa) };
    Some(Lin { base, idx, scale: 1, k: ka.wrapping_add(kb) })
}

/// `[x + kx, + nx)` and `[y + ky, + ny)` with `lin(x)`, `lin(y)` of one
/// `base`/`idx`/`scale` do not overlap (modulo 2^64; sizes are small).
fn lin_disjoint(lx: Lin, kx: i64, nx: i64, ly: Lin, ky: i64, ny: i64) -> bool {
    if (lx.base, lx.idx, lx.scale) != (ly.base, ly.idx, ly.scale) {
        return false;
    }
    let a = i128::from(lx.k) + i128::from(kx);
    let b = i128::from(ly.k) + i128::from(ky);
    // Exact difference modulo 2^64, taken as the nearer of the two ways.
    let d = (b - a).rem_euclid(1i128 << 64);
    let (nx, ny) = (i128::from(nx), i128::from(ny));
    // `b` is `a + d` and also `a + d - 2^64`.
    d >= nx && (1i128 << 64) - d >= ny
}

/// Base roots that a dynamic-offset store address `v` may derive from
/// (through `iadd`, `isub`, `select`, `black_box`, aliases, `param_src`).
/// Used by `kill`'s `own` check so an indexed store into a slot or root
/// (`stack_addr ss + i * 8`) is recognized as a write through that root
/// rather than a store through an unrelated pointer — otherwise stale
/// region-frozen (`invreg`) or `!invariant.load` (`invs`) immunities
/// shelter the slot's bytes against its own indexed writes.
fn store_own_roots(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    v: Value,
) -> Vec<Root> {
    fn rec(
        func: &Function,
        ps: &VMap<Value>,
        na: &FxHashSet<Value>,
        v: Value,
        depth: u32,
        out: &mut Vec<Root>,
    ) {
        if depth == 0 {
            return;
        }
        let mut push = |r: Root| {
            if !out.contains(&r) {
                out.push(r);
            }
        };
        if na.contains(&v) {
            push(Root::V(v));
            if let (Root::S(ss), _) = concrete(func, ps, v) {
                push(Root::S(ss));
            }
        }
        let v = psrc(ps, na, func, v);
        if na.contains(&v) {
            push(Root::V(v));
            if let (Root::S(ss), _) = concrete(func, ps, v) {
                push(Root::S(ss));
            }
        }
        let Some(i) = func.dfg.value_def(v).inst() else {
            push(Root::V(v));
            return;
        };
        match func.dfg.insts[i] {
            InstructionData::StackAddr { stack_slot, .. } => push(Root::S(stack_slot)),
            InstructionData::Unary {
                opcode: Opcode::BlackBox,
                arg,
            } => rec(func, ps, na, arg, depth - 1, out),
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                let is_const = |x: Value| {
                    let x = func.dfg.resolve_aliases(x);
                    func.dfg
                        .value_def(x)
                        .inst()
                        .is_some_and(|d| func.dfg.insts[d].opcode() == Opcode::Iconst)
                };
                if is_const(b) {
                    rec(func, ps, na, a, depth - 1, out);
                } else if is_const(a) {
                    rec(func, ps, na, b, depth - 1, out);
                } else {
                    rec(func, ps, na, a, depth - 1, out);
                    rec(func, ps, na, b, depth - 1, out);
                }
            }
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [a, _],
            } => rec(func, ps, na, a, depth - 1, out),
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args: [_, t, e],
            } => {
                rec(func, ps, na, t, depth - 1, out);
                rec(func, ps, na, e, depth - 1, out);
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    rec(func, ps, na, v, 8, &mut out);
    out
}

/// Kill the locations a store of `ty` at `(r, o)` may overwrite. `ms`,
/// when set, is a proven `(root, minimum offset)` for the store's
/// address (from `root_min` through bounded addends): the store then
/// also can't reach any loc in that root ending at or below `ms`'s
/// offset — `base + 8 + 8*i` can't hit `base + 0` when `i ≥ 0`.
/// `own_roots` lists base roots that a dynamic-offset store address
/// derives from, so `invs`/`invreg` cannot shelter a root from its own
/// indexed writes.
pub fn kill(
    av: &mut Avail,
    r: Root,
    o: i64,
    ty: Type,
    ms: Option<(Root, i64)>,
    own_roots: &[Root],
    iso: &RootSet,
    ncc: &RootSet,
    invs: &FxHashSet<Loc>,
    cur: Option<Region>,
    invreg: &FxHashMap<Loc, Vec<Region>>,
    rpar: &pliron::cols::ColMap<Region, Region>,
) {
    kill_inner(av, r, o, ty, ms, own_roots, iso, ncc, invs, cur, invreg, rpar, None);
}

/// `PLIRON_LOADFWD_STOPALT` (default on since 2026-12-26; `=0` off): in
/// `kill_inner` / `kill_st`, compare an `ofrozen`/`sstops` stop pointer and a
/// plain (or sibling stop) location through their `na0` plain base+offset
/// (`n0`) when both resolve to the same base root, instead of wiping the whole
/// availability map as cross-root may-alias (rustc's `small_sort_network`
/// stores through `ofrozen` derived element pointers `v17+32`, wiping sibling
/// slots `v17+0..28`).
static STOPALT: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::pass_enabled("PLIRON_LOADFWD_STOPALT"));

#[inline]
fn disjoint_bytes(o1: i64, w1: i64, o2: i64, w2: i64) -> bool {
    (o2 as i128) >= (o1 as i128) + (w1 as i128)
        || (o1 as i128) >= (o2 as i128) + (w2 as i128)
}

#[allow(clippy::too_many_arguments)]
fn kill_inner(
    av: &mut Avail,
    r: Root,
    o: i64,
    ty: Type,
    ms: Option<(Root, i64)>,
    own_roots: &[Root],
    iso: &RootSet,
    ncc: &RootSet,
    invs: &FxHashSet<Loc>,
    cur: Option<Region>,
    invreg: &FxHashMap<Loc, Vec<Region>>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    sp: Option<(&Function, &crate::slotprov::SlotProv)>,
) {
    kill_inner_alt(av, r, o, ty, ms, None, None, own_roots, iso, ncc, invs, cur, invreg, rpar, sp);
}

#[allow(clippy::too_many_arguments)]
fn kill_inner_alt(
    av: &mut Avail,
    r: Root,
    o: i64,
    ty: Type,
    ms: Option<(Root, i64)>,
    alt: Option<(Root, i64)>,
    stop0: Option<&dyn Fn(Value) -> Option<(Root, i64)>>,
    own_roots: &[Root],
    iso: &RootSet,
    ncc: &RootSet,
    invs: &FxHashSet<Loc>,
    cur: Option<Region>,
    invreg: &FxHashMap<Loc, Vec<Region>>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    sp: Option<(&Function, &crate::slotprov::SlotProv)>,
) {
    if av.is_empty() {
        return;
    }
    let n = i64::from(ty.bytes());
    let hi = o.saturating_add(n);
    let plain_pair = (alt.is_some() || stop0.is_some()).then(|| alt.unwrap_or((r, o)));
    let same_plain_disjoint = |r2: Root, o2: i64, t2: Type| -> Option<bool> {
        let (sr0, so0) = plain_pair?;
        let (er0, eo0) = match (r2, stop0) {
            (Root::V(x), Some(f)) => match f(x) {
                Some((rx, ox)) => (rx, ox.checked_add(o2)?),
                None => (r2, o2),
            },
            _ => (r2, o2),
        };
        (sr0 == er0).then(|| disjoint_bytes(so0, n, eo0, i64::from(t2.bytes())))
    };
    // `iso` roots can't be reached by untracked pointers at all; `ncc`
    // roots only escape through `nocapture` call operands, so no
    // *lasting* untracked alias exists — for a store's kill set the two
    // are equivalent (calls that receive the root still clobber it —
    // that's the call arm's job, not the store rule's).
    let r_is_shel = iso.contains(&r) || ncc.contains(&r);
    if r_is_shel {
        // Every entry with `r2 != r` is unconditionally sheltered by `r`
        // itself unless `r2` is a load-only dynamic-offset `iadd` derived
        // from `r` (`PLIRON_LOADFWD_LOADADD`); same-root entries survive
        // iff disjoint.
        let has_dyn = !iso.dyn_owner.is_empty();
        av.retain(|&(r2, o2, t2), _| {
            if r2 == r {
                o2 >= hi || o >= o2.saturating_add(i64::from(t2.bytes()))
            } else if let Some(d) = same_plain_disjoint(r2, o2, t2) {
                d
            } else {
                !has_dyn || iso.dyn_owner.get(&r2) != Some(&r)
            }
        });
        return;
    }
    let r_is_slot = matches!(r, Root::S(_));
    let invs_nonempty = !invs.is_empty();
    let cur = cur.filter(|_| !invreg.is_empty());
    // `sp.apart(func, r, r2)` with the store's side looked up once.
    let r_slot = sp.map(|(func, sp)| sp.slot_of(func, r));
    av.retain(|&(r2, o2, t2), _| {
        if r == r2 {
            // Same-root overlap is always killed; disjoint always survives.
            return o2 >= hi || o >= o2.saturating_add(i64::from(t2.bytes()));
        }
        if let Some(d) = same_plain_disjoint(r2, o2, t2) {
            return d;
        }
        if r_is_slot && matches!(r2, Root::S(_)) {
            return true;
        }
        // The rest is one disjunction of pure tests: take the cheap ones
        // first (an offset compare, two set probes) so a sheltered entry
        // skips the `own_roots` scan and `slotprov`'s walk.
        if ms.is_some_and(|(mr, mo)| mr == r2 && mo >= o2.saturating_add(i64::from(t2.bytes())))
            || iso.contains(&r2)
            || ncc.contains(&r2)
        {
            return true;
        }
        // Both immunities below are about stores through *other*
        // pointers; a dynamic-offset store derived from the loc's own
        // base root is a real write (see `own_roots`).
        let own = own_roots.contains(&r2);
        // Contained stack slots (`slotprov`): a dynamic-offset access
        // derived from a slot stays inside that slot, and no external
        // pointer can reach it.
        if !own
            && let (Some((func, sp)), Some(rs)) = (sp, r_slot)
            && match (rs, sp.slot_of(func, r2)) {
                (Some(x), Some(y)) => x != y,
                (None, None) => false,
                _ => true,
            }
        {
            return true;
        }
        // An `!invariant.load` location holds the same value for the
        // load's whole scope: a write to it through another pointer would
        // be UB, so such a store can't clobber it.
        if !own && invs_nonempty && invs.contains(&(r2, o2, t2)) {
            return true;
        }
        // A region-frozen operand's pointee can't be written while the
        // clone runs — a store inside the region can't clobber it. This
        // is LLVM's scoped `!noalias`: `*pivot` survives `partition`'s
        // element swaps for the clone's whole span.
        if !own
            && let Some(cur) = cur
            && invreg
                .get(&(r2, o2, t2))
                .is_some_and(|rs| rs.iter().any(|&t| in_region(cur, t, rpar)))
        {
            return true;
        }
        false
    });
}

/// The other half of the dual-name rule: a loc keyed under an `ofrozen`
/// stop name `V(x)` (`x` in `na` but not in `na0`) is memory that also
/// has a plain name, `n0(x)` — the store arms' extra `na0` kill covers a
/// store made through the stop name, not a loc kept under it. `kill`
/// compares the loc's stop root with the store's plain root, finds them
/// different and keeps the loc whenever the plain root is `iso`/`ncc`.
/// But `iso` only rules out *untracked* pointers, and `x` is derived from
/// that same root: `store 7 -> v32; store 3 -> v6+24; load v32`, with
/// `v32 = v6 + 24` an operand-frozen operand, forwarded 7 (fuzz seed
/// 16782, an infinite loop). Translate each such loc into its plain name
/// and test it against the store's plain footprint `w`. The same object
/// through two names is the store's own write: no immunity applies, as
/// for `kill`'s `own`. Otherwise the loc keeps the immunities `imm`
/// grants (`!invariant.load`, region-frozen) and `kill`'s root rules.
/// `stop0(x)` is `Some(n0(x))` exactly for stop-only names.
fn kill_stops<T>(
    av: &mut FxHashMap<Loc, T>,
    w: Loc,
    stop0: &dyn Fn(Value) -> Option<(Root, i64)>,
    iso: &RootSet,
    ncc: &RootSet,
    imm: &dyn Fn(&Loc) -> bool,
    sp: Option<(&Function, &crate::slotprov::SlotProv)>,
) {
    let (r, o, ty) = w;
    let n = i64::from(ty.bytes());
    let shel = |x: &Root| iso.contains(x) || ncc.contains(x);
    av.retain(|&(r2, o2, t2), _| {
        let Root::V(x) = r2 else {
            return true;
        };
        let Some((rx, ox)) = stop0(x) else {
            return true;
        };
        let ot = ox.wrapping_add(o2);
        if rx == r {
            return ot >= o.saturating_add(n) || o >= ot.saturating_add(i64::from(t2.bytes()));
        }
        if imm(&(r2, o2, t2)) {
            return true;
        }
        if sp.is_some_and(|(func, sp)| sp.apart(func, r, rx)) {
            return true;
        }
        match (r, rx) {
            (Root::S(_), Root::S(_)) => true,
            _ => shel(&r) || shel(&rx),
        }
    });
}

/// A direct call to a function that writes no memory before returning
/// normally; across `try_call` it must not write at all unless `eh`, where
/// [`unwind_edge`] clears the exception edges instead (nowrite.rs).
pub fn write_free(func: &Function, i: Inst, nw: &FxHashMap<FuncRef, bool>, eh: bool) -> bool {
    match func.dfg.insts[i] {
        InstructionData::Call { func_ref, .. } => nw.contains_key(&func_ref),
        InstructionData::TryCall { func_ref, .. } => {
            nw.get(&func_ref).is_some_and(|&strict| strict || eh)
        }
        _ => false,
    }
}

/// An exception edge `inst -> b` of a `try_call` whose callee may have written
/// before unwinding: loads available after the call don't survive into `b`.
fn unwind_edge(func: &Function, inst: Inst, b: Block, nw: &FxHashMap<FuncRef, bool>) -> bool {
    match func.dfg.insts[inst] {
        InstructionData::TryCall {
            func_ref,
            exception,
            ..
        } => {
            nw.get(&func_ref) == Some(&false)
                && func.dfg.exception_tables[exception]
                    .normal_return()
                    .block(&func.dfg.value_lists)
                    != b
        }
        _ => false,
    }
}

/// Roots whose memory is reachable only through addresses with that root:
/// stack slots (`PLIRON_FWD_SLOTS`) and rustc-`noalias` entry params
/// (`PLIRON_NOALIAS_FWD`) that never escape. Every use of a value with such
/// a root must keep the address tracked: a load/store address, a const
/// `iadd` that `root` still resolves, an `icmp` (a bool can't carry the
/// pointer), or a branch arg feeding a param that `param_src` resolves
/// back to the same root. Call args are never benign: the callee reads
/// the pointee and may stash the pointer. Anything else lets the address
/// reach memory analysis can't see.
pub fn isolated(
    func: &Function,
    noalias: &FxHashSet<Value>,
    ps: &VMap<Value>,
    cfrozen: &FxHashMap<FuncRef, u64>,
    scoped: &FxHashSet<Value>,
) -> FxHashSet<Root> {
    isolated_escapes(func, noalias, ps, cfrozen, &FxHashMap::default(), scoped).0
}

/// `isolated` plus, for every rejected root, the blocks holding its
/// non-benign uses, plus the set of roots whose *only* escapes are
/// `nocapture` call operands (`nocap`: `(inst, arg index)` — arg indices
/// count real args, so the `*Indirect` callee at operand 0 is skipped).
/// A nocap-arg escape is bounded: the callee may read/write the pointee
/// but can't retain the pointer, so no untracked alias outlives the call.
/// Such roots stay reachable memory — calls that receive them must still
/// kill their locs — but stores rooted elsewhere can't reach them.
/// Escapes are recorded for them exactly as for any other escape, so
/// consumers reading only `(iso, escapes)` see no change.
/// `scoped` is the subset of `noalias` whose claim is region-scoped
/// (clone args seeded from `region_frozen`/`region_noalias`): inside
/// the clone nothing else touches the pointee, but a caller-side access
/// through the underlying object can still reach it, so the root is not
/// isolated function-wide. They stay in `noalias` (scope-keyed locs and
/// the region checks need the `root` stop) but are excluded here.
pub fn isolated_escapes(
    func: &Function,
    noalias: &FxHashSet<Value>,
    ps: &VMap<Value>,
    _cfrozen: &FxHashMap<FuncRef, u64>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    scoped: &FxHashSet<Value>,
) -> (
    FxHashSet<Root>,
    FxHashMap<Root, Vec<Block>>,
    FxHashSet<Root>,
) {
    isolated_escapes_x(func, noalias, ps, _cfrozen, nocap, scoped, false)
}

/// `isolated_escapes`, optionally (`trap_benign`) ignoring uses in blocks
/// that end in `trap` and load nothing. Such a block's escapes (a panic's
/// `fmt::Arguments` holding `&x`) are followed by no code of this frame —
/// a plain `call` unwinds past it — so they can't make a load anywhere
/// else stale. Only for the reading side (forwarding): a store whose sole
/// reader is that escaping call is still live, so DSE/promotion must keep
/// the strict answer.
thread_local! {
    /// `Pipe::dump` for the function loadfwd is running on: `PLIRON_LF_DEBUG=dump`
    /// prints the root verdicts and every escape site of that function only.
    pub static LF_DUMP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The function's symbol, for `PLIRON_OPT_BISECT_DEBUG` lines.
    pub static LF_SYM: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// Whether `PLIRON_VEC_LOADFWD` applies to the target loadfwd runs
    /// for (`vec_loadfwd_target` in the pipeline sets it per call; callers
    /// outside the pipeline keep the knob as is).
    pub static LF_VEC: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// Whether the target is x86-64 (set per call by the pipeline for
    /// `PLIRON_LOADPRE_X64_NORMW`).
    pub static LF_X64: std::cell::Cell<bool> = const { std::cell::Cell::new(cfg!(target_arch = "x86_64")) };
}

/// `PLIRON_RSE` (opt-in): `transfer` removes a store of the value its
/// location already holds.
static RSE: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_RSE", "1"));

fn lf_dump() -> bool {
    LF_DUMP.with(|c| c.get())
}

/// PLIRON (`PLIRON_LOADFWD_LOADADD=1`, opt-in): compute load-only dynamic-offset
/// `iadd` results and their unique owning `cand` root. A value `res` is kept
/// iff every use of `res` is a `Load` address operand, `Icmp`, or another kept
/// `Iadd`, `res` is not itself a `noalias` stop name, and at most one `cand`
/// root flows into `res`. Linear in instruction count.
fn load_only_dyn_owners(
    func: &Function,
    noalias: &FxHashSet<Value>,
    ps: &VMap<Value>,
    cand: &FxHashSet<Root>,
) -> FxHashMap<Root, Root> {
    let mut iadd_uses: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
    let mut bad: FxHashSet<Value> = FxHashSet::default();
    let mut iadd_insts: Vec<(Inst, Value, [Value; 2])> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let data = &func.dfg.insts[i];
            let nargs = func.dfg.inst_args(i).len();
            if let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = *data
            {
                let res = func.dfg.resolve_aliases(func.dfg.first_result(i));
                if noalias.contains(&res) {
                    bad.insert(res);
                } else {
                    iadd_insts.push((i, res, args));
                }
            }
            for (k, v) in func.dfg.inst_values(i).enumerate() {
                let vr = func.dfg.resolve_aliases(v);
                let ok_use = match *data {
                    InstructionData::Load { .. } => k == 0,
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        ..
                    } if k < nargs => true,
                    InstructionData::IntCompare { .. } => true,
                    _ => false,
                };
                if !ok_use {
                    bad.insert(vr);
                } else if let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    ..
                } = *data
                    && k < nargs
                {
                    let res = func.dfg.resolve_aliases(func.dfg.first_result(i));
                    iadd_uses.entry(vr).or_default().push(res);
                }
            }
        }
    }
    // Propagate `bad` backwards from non-load uses through `Iadd` operands.
    let mut work: Vec<Value> = bad.iter().copied().collect();
    let mut rev_iadd: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
    for &(_, res, args) in &iadd_insts {
        if !bad.contains(&res) {
            let d = rev_iadd.entry(res).or_default();
            for a in args {
                d.push(func.dfg.resolve_aliases(a));
            }
        }
    }
    // Wait: backwards propagation means if `res` is bad, its `iadd` inputs
    // become bad too. Build `child -> parent` map cleanly above via `iadd_uses`.
    while let Some(v) = work.pop() {
        if let Some(parents) = rev_iadd.remove(&v) {
            for p in parents {
                if bad.insert(p) {
                    work.push(p);
                }
            }
        }
    }
    // Forward owner propagation from `cand` roots into surviving `Iadd` results.
    let mut owner: FxHashMap<Value, Option<Root>> = FxHashMap::default();
    let mut q: Vec<(Value, Root)> = Vec::new();
    let mut seed = |v: Value, r: Root, owner: &mut FxHashMap<Value, Option<Root>>, q: &mut Vec<(Value, Root)>| {
        if bad.contains(&v) {
            return;
        }
        match owner.get(&v) {
            None => {
                owner.insert(v, Some(r));
                q.push((v, r));
            }
            Some(Some(old)) if *old == r => {}
            Some(_) => {
                owner.insert(v, None);
            }
        }
    };
    for &(_, res, args) in &iadd_insts {
        if bad.contains(&res) {
            continue;
        }
        for a in args {
            let (r, _) = norm_root(func, ps, noalias, a);
            if cand.contains(&r) {
                seed(res, r, &mut owner, &mut q);
            }
        }
    }
    while let Some((v, r)) = q.pop() {
        if owner.get(&v) != Some(&Some(r)) {
            continue;
        }
        if let Some(users) = iadd_uses.get(&v) {
            for &u in users {
                seed(u, r, &mut owner, &mut q);
            }
        }
    }
    owner
        .into_iter()
        .filter_map(|(v, o)| o.map(|r| (Root::V(v), r)))
        .collect()
}

/// True if `op` can read/write memory, synchronize, or invoke another function.
#[inline]
fn is_mem_or_call(op: Opcode) -> bool {
    op.can_load()
        || op.can_store()
        || op.is_call()
        || matches!(
            op,
            Opcode::Fence
                | Opcode::AtomicRmw
                | Opcode::AtomicCas
                | Opcode::AtomicLoad
                | Opcode::AtomicStore
        )
}

/// Walk at most 16 instructions in `b` (starting strictly after `start_after`,
/// or from the top if `None`). Returns:
/// - `Some(None)` if `b` terminates in `Return`/`Trap` with zero mem/call ops;
/// - `Some(Some(dst))` if `b` terminates in unconditional `Jump(dst)` (`dst != b`)
///   with zero mem/call ops;
/// - `None` otherwise.
fn block_pure_to_exit(
    func: &Function,
    b: Block,
    start_after: Option<Inst>,
) -> Option<Option<Block>> {
    let mut seen = start_after.is_none();
    let mut steps = 0usize;
    for inst in func.layout.block_insts(b) {
        if !seen {
            if Some(inst) == start_after {
                seen = true;
            }
            continue;
        }
        steps += 1;
        if steps > 16 {
            return None;
        }
        let op = func.dfg.insts[inst].opcode();
        if is_mem_or_call(op) {
            return None;
        }
        if op.is_terminator() {
            return match func.dfg.insts[inst] {
                InstructionData::MultiAry {
                    opcode: Opcode::Return,
                    ..
                }
                | InstructionData::Trap {
                    opcode: Opcode::Trap,
                    ..
                } => Some(None),
                InstructionData::Jump { destination, .. } => {
                    let dst = destination.block(&func.dfg.value_lists);
                    (dst != b).then_some(Some(dst))
                }
                _ => None,
            };
        }
    }
    None
}

/// `PLIRON_LOADFWD_TERMCALL`: a non-exception call whose post-call path
/// reaches `Return`/`Trap` (directly or via one pure `Jump` block) with zero
/// intervening memory or call ops cannot leave a lasting alias visible to any
/// subsequent instruction in this function (a stronger property than
/// `nocapture`). `TryCall`/`TryCallIndirect` are excluded because their unwind
/// edge re-enters this function.
fn is_terminal_call(func: &Function, b: Block, i: Inst) -> bool {
    match func.dfg.insts[i].opcode() {
        Opcode::ReturnCall | Opcode::ReturnCallIndirect => true,
        Opcode::Call | Opcode::CallIndirect => match block_pure_to_exit(func, b, Some(i)) {
            Some(None) => true,
            Some(Some(dst)) => matches!(block_pure_to_exit(func, dst, None), Some(None)),
            None => false,
        },
        _ => false,
    }
}

pub fn isolated_escapes_x(
    func: &Function,
    noalias: &FxHashSet<Value>,
    ps: &VMap<Value>,
    _cfrozen: &FxHashMap<FuncRef, u64>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    scoped: &FxHashSet<Value>,
    trap_benign: bool,
) -> (
    FxHashSet<Root>,
    FxHashMap<Root, Vec<Block>>,
    FxHashSet<Root>,
) {
    let mut cand: FxHashSet<Root> = noalias
        .iter()
        .filter(|&v| !scoped.contains(v))
        .map(|&v| Root::V(v))
        .collect();
    if crate::pass_enabled("PLIRON_FWD_SLOTS") {
        cand.extend(func.sized_stack_slots.keys().map(Root::S));
    }
    isolated_escapes_dyn(func, noalias, ps, nocap, cand, trap_benign, false).0
}

fn isolated_escapes_with_dyn(
    func: &Function,
    noalias: &FxHashSet<Value>,
    ps: &VMap<Value>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    scoped: &FxHashSet<Value>,
    trap_benign: bool,
    loadadd: bool,
) -> (
    (
        FxHashSet<Root>,
        FxHashMap<Root, Vec<Block>>,
        FxHashSet<Root>,
    ),
    FxHashMap<Root, Root>,
) {
    let mut cand: FxHashSet<Root> = noalias
        .iter()
        .filter(|&v| !scoped.contains(v))
        .map(|&v| Root::V(v))
        .collect();
    if crate::pass_enabled("PLIRON_FWD_SLOTS") {
        cand.extend(func.sized_stack_slots.keys().map(Root::S));
    }
    isolated_escapes_dyn(func, noalias, ps, nocap, cand, trap_benign, loadadd)
}

fn isolated_escapes_dyn(
    func: &Function,
    noalias: &FxHashSet<Value>,
    ps: &VMap<Value>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    cand: FxHashSet<Root>,
    trap_benign: bool,
    loadadd: bool,
) -> (
    (
        FxHashSet<Root>,
        FxHashMap<Root, Vec<Block>>,
        FxHashSet<Root>,
    ),
    FxHashMap<Root, Root>,
) {
    let mut escapes: FxHashMap<Root, Vec<Block>> = FxHashMap::default();
    // Escaped roots with at least one *unbounded* escape — every use we
    // can't prove leaves no lasting alias.
    let mut ncc_bad: FxHashSet<Root> = FxHashSet::default();
    if cand.is_empty() {
        return ((cand, escapes, ncc_bad), FxHashMap::default());
    }
    let termcall = pliron_cfg::env_is("PLIRON_LOADFWD_TERMCALL", "1");
    let dyn_owner = if loadadd {
        load_only_dyn_owners(func, noalias, ps, &cand)
    } else {
        FxHashMap::default()
    };
    // `root` is deterministic for the whole scan; the same address value
    // shows up at many use sites (visitor bodies re-read one pointer at
    // every field), so memoize it rather than re-peeling each time.
    // Normalize like the loc keys do (`norm_root`): a `noalias` value
    // that concretes to a stack slot names the slot's memory, and locs
    // rooted through it key under `S(slot)` — an escape recorded under
    // the scope name `V(v)` would leave `S(slot)` isolated while its
    // memory is reachable through the stashed pointer.
    // Dense (`VMap`): every operand of every instruction probes it.
    let mut rmemo: VMap<(Root, i64)> = VMap::default();
    // The third field is true when the root is known not to be a
    // candidate without asking `cand` (the fast path below).
    let mut rt = |func: &Function, v: Value| {
        if let Some(&(r, o)) = rmemo.get(&v) {
            return (r, o, false);
        }
        // A value `root_min` cannot peel (not a stop, no param source,
        // not `stack_addr`/`black_box`/`iadd`) is its own root under both
        // of `norm_root`'s walks: `(V(v), 0)`, as `norm_root` returns,
        // without the walks or a memo slot. Most operands are such values
        // (arithmetic, loads, call results), and none is a candidate:
        // `cand`'s `V` members are `noalias` members, and `r` is not one.
        if !noalias.contains(&v) {
            let r = func.dfg.resolve_aliases(v);
            if (r == v || !noalias.contains(&r))
                && ps.get(&r).is_none()
                && func.dfg.value_def(r).inst().is_none_or(|i| {
                    !matches!(func.dfg.insts[i].opcode(), Opcode::StackAddr | Opcode::BlackBox | Opcode::Iadd)
                })
            {
                return (Root::V(r), 0, true);
            }
        }
        let x = norm_root(func, ps, noalias, v);
        rmemo.insert(v, x);
        (x.0, x.1, false)
    };
    // Blocks no path from the entry reaches can't escape anything: a pass
    // that folds a branch (looprot, licm2) leaves the dead arm in the layout
    // until the next unreachable sweep, and its call kept regex's `qcur`
    // escaped through licm3 (`PLIRON_ESC_REACH=0` scans every block).
    static REACH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let reach: Option<cranelift_codegen::entity::SecondaryMap<Block, bool>> = REACH
        .get_or_init(|| crate::pass_enabled("PLIRON_ESC_REACH"))
        .then(|| {
            let mut seen: cranelift_codegen::entity::SecondaryMap<Block, bool> =
                cranelift_codegen::entity::SecondaryMap::new();
            let mut stack: Vec<Block> = func.layout.entry_block().into_iter().collect();
            while let Some(b) = stack.pop() {
                if seen[b] {
                    continue;
                }
                seen[b] = true;
                if let Some(t) = func.layout.last_inst(b) {
                    for c in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                        stack.push(c.block(&func.dfg.value_lists));
                    }
                }
            }
            seen
        });
    let dead_end = |b: Block| {
        func.layout.last_inst(b).is_some_and(|t| func.dfg.insts[t].opcode() == Opcode::Trap)
            && func.layout.block_insts(b).all(|i| !func.dfg.insts[i].opcode().can_load())
    };
    for b in func.layout.blocks() {
        if reach.as_ref().is_some_and(|r| !r[b]) {
            continue;
        }
        if trap_benign && dead_end(b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let data = &func.dfg.insts[i];
            // A comparison can't carry the pointer anywhere.
            if data.opcode() == Opcode::Icmp {
                continue;
            }
            let nargs = func.dfg.inst_args(i).len();
            // A use that is a branch arg (index ≥ the inst's own args):
            // benign iff the param it feeds is the same root — i.e., the
            // pointer stays inside this equivalence class.
            let is_mem_nob = matches!(data, InstructionData::Load { .. } | InstructionData::Store { .. });
            let check_val = |k: usize,
                             v: Value,
                             rt: &mut dyn FnMut(&Function, Value) -> (Root, i64, bool),
                             escapes: &mut FxHashMap<Root, Vec<Block>>,
                             ncc_bad: &mut FxHashSet<Root>| {
                let ty = func.dfg.value_type(v);
                if !ty.is_int() || ty.bits() < 32 {
                    return;
                }
                let (r, _, noncand) = rt(func, v);
                if noncand || !cand.contains(&r) {
                    return;
                }
                // `norm_root` of the fed param's source, through the memo.
                let mut fwd = |j: usize| {
                    fwd_arg(func, i, j).is_some_and(|(dst, pos)| {
                        rt(func, psrc(ps, noalias, func, func.dfg.block_params(dst)[pos])).0 == r
                    })
                };
                let ok = match data {
                    InstructionData::Load { .. } => k == 0,
                    InstructionData::Store { .. } => k == 1,
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        ..
                    } => {
                        let res = func.dfg.resolve_aliases(func.dfg.first_result(i));
                        rt(func, res).0 == r
                            || (loadadd && dyn_owner.get(&Root::V(res)) == Some(&r))
                    }
                    _ if data.opcode().is_call() => false,
                    _ => k >= nargs && fwd(k - nargs),
                };
                if !ok {
                    if lf_dump() && pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::loadfwd", "lf-escape {:?} at {}", r, func.dfg.display_inst(i));
                    }
                    escapes.entry(r).or_default().push(b);
                    let bounded = data.opcode().is_call()
                        && (match data {
                            InstructionData::CallIndirect { .. }
                            | InstructionData::TryCallIndirect { .. } => k.checked_sub(1),
                            _ => Some(k),
                        }
                        .is_some_and(|ai| nocap.contains_key(&(i, ai as u32)))
                            || (termcall && is_terminal_call(func, b, i)));
                    if !bounded {
                        ncc_bad.insert(r);
                    }
                }
            };
            if is_mem_nob {
                for (k, &v) in func.dfg.inst_args(i).iter().enumerate() {
                    check_val(k, v, &mut rt, &mut escapes, &mut ncc_bad);
                }
            } else {
                for (k, v) in func.dfg.inst_values(i).enumerate() {
                    check_val(k, v, &mut rt, &mut escapes, &mut ncc_bad);
                }
            }
        }
    }
    let ncc: FxHashSet<Root> = escapes
        .keys()
        .filter(|r| !ncc_bad.contains(r))
        .copied()
        .collect();
    let iso: FxHashSet<Root> = cand
        .into_iter()
        .filter(|r| !escapes.contains_key(r))
        .collect();
    ((iso, escapes, ncc), dyn_owner)
}

/// Function-local `captures(none)` for licm's `noalias` shelter — the
/// same judgement LLVM's FunctionAttrs makes on `ptr noalias` params,
/// which rustc's `deduced_param_attrs` never computes for references
/// (`type_could_benefit_from_deduction` only covers by-value params).
/// `isolated_escapes` answers a stricter question: its "escape" is any
/// use it can't key under the root (`iadd v1, i` — a variable-index
/// field address — escapes even though the result still provably
/// carries `v1`'s provenance inside the function). Shelter needs the
/// weaker claim: no `v1`-based value reaches *memory* or an opaque
/// consumer, so nothing loaded in a loop can secretly be `v1`-based.
///
/// `taint[v] & bit(c)` — `v` may carry candidate `c`'s provenance:
/// `c` itself plus pointer-width results of ops fed by tainted operands
/// (loads and calls launder — their results hold whatever memory or the
/// callee had, so for a candidate that never escapes they stay clean —
/// and sub-pointer-width results can't hold a pointer anyway) plus
/// block params a tainted edge arg feeds.
///
/// `esc[b] & bit(c)` — a `c`-based value left SSA tracking in `b`:
/// stored into memory, passed to a call operand the callee may keep
/// (not `nocap`), returned, handed to an indirect/tail call, or eaten
/// by an op with no provenance model. A loop shelters `c` when none of
/// `c`'s escape blocks can reach its header (`licm`'s `reachers`).
#[derive(Default)]
pub struct ProvEsc {
    /// Candidate value → its mask bit.
    pub bit: FxHashMap<Value, u64>,
    /// Value → mask of candidates it may be based on.
    pub taint: FxHashMap<Value, u64>,
    /// Block → mask of candidates whose provenance externalizes there.
    pub esc: FxHashMap<Block, u64>,
}

/// Worklist over `uses`: each candidate owns one bit, so a single pass
/// propagates every candidate's provenance at once. `None` on >63
/// candidates or an over-budget walk — the caller treats it as "nothing
/// is sheltered", which is conservative.
pub fn provescapes(
    func: &Function,
    cands: &FxHashSet<Value>,
    pf: &crate::proots::Facts,
    nocap: &FxHashMap<(Inst, u32), u64>,
    // The caller's `Uses` of `func` as it is, when it has one.
    uses: Option<&crate::uses::Uses>,
) -> Option<ProvEsc> {
    if cands.is_empty() {
        return Some(ProvEsc::default());
    }
    if cands.len() > 63 {
        return None;
    }
    // `bit` keys the raw candidate — that is the `Root::V` name
    // `norm_root` returns for a `noalias` member (its raw value is the
    // scope name; `root_min` deliberately stops before resolving), while
    // `taint`/`esc` work on resolved values where the uses live.
    let bit: FxHashMap<Value, u64> = cands
        .iter()
        .enumerate()
        .map(|(k, &v)| (v, 1u64 << k))
        .collect();
    // A pointer's provenance rides on pointer-width values only: `icmp`'s
    // i8 and narrow ints stay clean, so `select(cnd, p, q)` doesn't
    // inherit a tainted condition's mask.
    let pbits = cands
        .iter()
        .map(|&m| func.dfg.value_type(m).bits())
        .min()
        .unwrap_or(64);
    // Edge arg → params it feeds (`pf.edge` is (param, arg)).
    let mut feeds: FxHashMap<Value, Vec<Value>> = FxHashMap::default();
    for &(p, a) in &pf.edge {
        feeds.entry(a).or_default().push(p);
    }
    let own;
    let uses = match uses {
        Some(u) => u,
        None => {
            own = crate::uses::Uses::new(func);
            &own
        }
    };
    let mut taint: FxHashMap<Value, u64> = FxHashMap::default();
    for (&v, &m) in &bit {
        // Two `noalias` names can alias-resolve to one value.
        *taint.entry(func.dfg.resolve_aliases(v)).or_insert(0) |= m;
    }
    // `seen[v]` = the candidate mask `v`'s sites were already processed
    // with — starts empty so a seed's first pop propagates its bit.
    let mut seen: FxHashMap<Value, u64> = FxHashMap::default();
    let mut esc: FxHashMap<Block, u64> = FxHashMap::default();
    let mut work: Vec<Value> = cands.iter().map(|&v| func.dfg.resolve_aliases(v)).collect();
    let mut steps = 0usize;
    while let Some(v) = work.pop() {
        let m = taint[&v] & !seen.get(&v).copied().unwrap_or(0);
        seen.insert(v, seen.get(&v).copied().unwrap_or(0) | m);
        if m == 0 {
            continue;
        }
        for &(b, i) in uses.sites(v) {
            steps += 1;
            if steps > 8 * func.dfg.num_values() {
                return None;
            }
            let data = &func.dfg.insts[i];
            let op = data.opcode();
            let nargs = func.dfg.inst_args(i).len();
            let mut used = false;
            for (k, a) in func.dfg.inst_values(i).enumerate() {
                if func.dfg.resolve_aliases(a) != v {
                    continue;
                }
                if k >= nargs {
                    // Edge arg: provenance flows on to the fed params.
                    if let Some(ps) = feeds.get(&v) {
                        for &p in ps {
                            let e = taint.entry(p).or_insert(0);
                            if *e & m != m {
                                *e |= m;
                                work.push(p);
                            }
                        }
                    }
                    continue;
                }
                used = true;
                // Does this operand use let the provenance out of SSA
                // tracking? A `v`-based *address* (store/atomic arg) is
                // still inside the pointee — it can write `*c` but can't
                // plant `c` anywhere else.
                let leak = if op.is_branch() {
                    false
                } else if op.is_return() {
                    true
                } else if op.is_call() {
                    match data {
                        InstructionData::Call { .. } => {
                            !nocap.contains_key(&(i, k as u32))
                        }
                        InstructionData::CallIndirect { .. }
                        | InstructionData::TryCallIndirect { .. } => {
                            k == 0 || !nocap.contains_key(&(i, (k - 1) as u32))
                        }
                        // Tail calls hand the callee the frame; try_call
                        // splits its operand list across call and edge
                        // args — either way the operand can be kept.
                        _ => true,
                    }
                } else if op.can_store() {
                    match op {
                        // `x` (the value written) is operand 0; `p` the
                        // address is operand 1.
                        Opcode::Store
                        | Opcode::Istore8
                        | Opcode::Istore16
                        | Opcode::Istore32
                        | Opcode::AtomicStore
                        | Opcode::Vscatter => k == 0,
                        // `atomic_rmw`/`atomic_cas` put `p` first.
                        Opcode::AtomicRmw | Opcode::AtomicCas => k > 0,
                        _ => true,
                    }
                } else if op.can_load() {
                    false
                } else if func.dfg.inst_results(i).is_empty()
                    || op.is_terminator()
                    || op.other_side_effects()
                {
                    true
                } else {
                    false
                };
                if leak {
                    *esc.entry(b).or_default() |= m;
                    tracing::debug!(target: "pliron::loadfwd", "pe-esc {} {b} m={m:#x} k={k}: {}", func.name, func.dfg.display_inst(i));
                }
            }
            if !used || op.is_call() || op.can_load() || op.is_branch() {
                continue;
            }
            // Producer: results wide enough to hold a pointer inherit
            // the operand's provenance. Call and load results are
            // excluded — they carry whatever the callee or memory held,
            // which is `c`-based only after an escape (and an escaped
            // candidate is never live).
            for &r in func.dfg.inst_results(i) {
                if func.dfg.value_type(r).bits() < pbits {
                    continue;
                }
                let e = taint.entry(r).or_insert(0);
                if *e & m != m {
                    *e |= m;
                    work.push(r);
                }
            }
        }
    }
    Some(ProvEsc { bit, taint, esc })
}

// ---- Scoped noalias (`PLIRON_SCOPED_NOALIAS=1`, opt-in) ----------------
//
// rustc's `noalias` on a callee parameter (`&mut T`, frozen `&T`) says:
// while the callee runs, memory accessed through pointers based on the
// parameter is not also modified/accessed through pointers that are not.
// LLVM drops the fact when the callee is inlined; here it stays attached
// to the clone's entry parameter `a` (lowering seeds a `&mut`-style param
// into `scoped_na` only, from `State::region_noalias`; its block's
// lowering-time region is the clone, `scoped_seed`).
//
// `a` is not a `noalias` root: the memory it points at is the caller's,
// under a second name. Only this pass gives it a name of its own, as a
// root *stop* (`run_deref`'s `stop`, like an operand-frozen operand): locs
// accessed through `a` key under `V(a)`, a store kills under both names,
// `kill_stops` translates locs kept under the stop, a load through `a`
// also finds what is known under the caller's name and a store through
// it is recorded under both. Every other pass sees a single-source block
// param. The pass runs once for this before any block merge
// (`pipeline::s_scopedfwd`); after the first merge `a` is its source.
//
// Rule (`ScopedNa`): a location rooted at `a` survives a store or a call
// when ALL of these hold, otherwise the ordinary kill rules apply:
// 1. `a` is still the clone-entry block parameter it was at lowering and
//    has a single source (`param_src`) that does not concrete to a stack
//    slot (those locs key under the slot, not `a`).
// 2. Every use of an `a`-rooted value in the function keeps the pointer
//    tracked (`isolated_escapes`: load/store address, constant `iadd`,
//    `icmp`, same-root branch arg) — never stored, no variable offset,
//    and a call operand only where the callee is `nocapture` in it. So
//    "based on the parameter" is exactly "roots at `a`".
// 3. The store/call sits in a block whose live region is the clone's
//    region or nested in it (`in_region`): the fact ends when the inlined
//    body does. Unwind edges and non-plain stores keep killing.
// 4. The store's address (every operand of the call) is provably not
//    based on `a` (`foreign`): its bounded backward cone ends only in
//    load results, call results, function entry parameters and
//    constants/slot addresses, and never touches `a` or the value `a`'s
//    source roots at. Loop-carried pointers and anything over budget are
//    "maybe based on `a`".
// 5. For a store: its concrete root differs from `a`'s source's (the
//    same object under its caller-side name uses the offset rules).
// Only the loc side is immune: a store *through* `a` still kills
// foreign locs (the caller may read them after the region ends).
thread_local! {
    /// Clone-entry `noalias` params of the function the pipeline is
    /// running on → their region; set by `pipeline::run_pipeline`.
    static SCOPED_REG: std::cell::RefCell<FxHashMap<Value, Region>> =
        std::cell::RefCell::new(FxHashMap::default());
}

/// Restores the previous `SCOPED_REG` on drop (panics, nested pipelines).
pub struct ScopedRegGuard(FxHashMap<Value, Region>);

impl Drop for ScopedRegGuard {
    fn drop(&mut self) {
        SCOPED_REG.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
    }
}

pub fn scoped_enabled() -> bool {
    pliron_cfg::env_is("PLIRON_SCOPED_NOALIAS", "1")
}

/// Install `m` (from `scoped_seed`) for the loadfwd runs on this thread
/// until the guard drops.
pub fn scoped_enter(m: FxHashMap<Value, Region>) -> ScopedRegGuard {
    SCOPED_REG.with(|c| ScopedRegGuard(c.replace(m)))
}

/// `PLIRON_SCOPED_NOALIAS`: whether the running pipeline seeded any scoped
/// candidate. The pipeline's first step (`scopedfwd`) then runs this pass
/// once on the function as lowered: the first block merge folds a
/// clone-entry param into its source, after which accesses through the
/// callee's `noalias` param are indistinguishable from the caller's own
/// (on five held-out programs not one candidate was still a param when
/// the regular `loadfwd` step ran). Nothing is kept from folding
/// afterwards: holding the params back for the regular step instead cost
/// more than the fact gave (unmerged blocks in every loop pass before it).
pub fn scoped_any() -> bool {
    SCOPED_REG.with(|c| !c.borrow().is_empty())
}

thread_local! {
    /// Set for a `scopedfwd` run under `PLIRON_SCOPEDFWD_PRE=0`.
    static NO_PRE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// `Some(hits)` while a `scoped_probe` run is in progress.
    static PROBE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Run `f` (the `scopedfwd` step's `run_deref`) as a probe: no load PRE,
/// the availability fixpoint only, nothing rewritten. Returns how many
/// locs a store or call evicted and the scoped fact put back, i.e.
/// whether the fact changes anything in this function. The step proper
/// runs only then: `loadfwd` on the function as lowered, before the first
/// jump threading, is otherwise all cost (pulldown-cmark's
/// `Rev<Iter<u8>>::try_fold` scanners went from 38 to 48 instructions in
/// it and ended at 31 instead of 22; 145 functions had a candidate and 16
/// stores or calls were sheltered).
pub fn scoped_probe(f: impl FnOnce() -> usize) -> u32 {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PROBE.with(|c| c.set(None));
        }
    }
    PROBE.with(|c| c.set(Some(0)));
    let _r = Reset;
    f();
    PROBE.with(|c| c.get()).unwrap_or(0)
}

/// Run `f` (the `scopedfwd` step's `run_deref`) without the load-PRE
/// phase when `PLIRON_SCOPEDFWD_PRE=0`. Default: with it. Exact counts
/// with / without (2026-11-13): rust-protobuf -0.95% / +0.55%,
/// rust-json -0.70% / -0.69%, rust-html-rewriter -0.43% / -0.50%,
/// pulldown-cmark +0.64% / +0.43%.
pub fn scoped_prerun<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            NO_PRE.with(|c| c.set(false));
        }
    }
    NO_PRE.with(|c| c.set(pliron_cfg::env_is("PLIRON_SCOPEDFWD_PRE", "0")));
    let _r = Reset;
    f()
}

/// Run `f` (`loadfwd::run_deref`) with the load-PRE hoisting phase disabled,
/// performing only availability-based forwarding (`PLIRON_LOADFWD3_NOPRE=1`).
pub fn without_pre<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            NO_PRE.with(|c| c.set(self.0));
        }
    }
    let prev = NO_PRE.with(|c| c.replace(true));
    let _r = Reset(prev);
    f()
}

/// The scoped-noalias candidates of a freshly lowered function: each
/// `scoped_na` value that is a non-entry block param, with its block's
/// lowering-time region. Taken before any pass runs — later `scoped_na`
/// members (facts carried onto merge survivors) are not the callee's
/// parameter and never qualify.
pub fn scoped_seed(
    func: &Function,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    block_region: &FxHashMap<Block, Region>,
) -> FxHashMap<Value, Region> {
    let entry = func.layout.entry_block();
    let mut out = FxHashMap::default();
    for &v in scoped_na {
        // Scoped names that are also `noalias` roots are the `readonly`
        // half (lowering): not candidates here, and not pinned.
        if noalias.contains(&v) {
            continue;
        }
        if let Some(ValueDef::Param(b, _)) = func.dfg.try_value_def(v)
            && Some(b) != entry
            && let Some(&r) = block_region.get(&b)
        {
            out.insert(v, r);
        }
    }
    if out.is_empty() {
        return out;
    }
    // A candidate becomes a second name for the caller's memory (a root
    // stop in `run_deref`). That is only worth it where the fact can add
    // something: not when the callee's param points into a stack slot
    // (rule 1 refuses those) and not when it is the caller's own
    // function-wide `noalias` param at a constant offset — those roots
    // are already sheltered from foreign stores for the whole function,
    // and a second name only hides that (regex's `follow_epsilons` and
    // `next_state` ran 15% and 17% more instructions with every candidate
    // kept).
    let mut src: FxHashMap<Value, Option<Value>> = FxHashMap::default();
    for b in func.layout.blocks() {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
            let d = bc.block(&func.dfg.value_lists);
            let params = func.dfg.block_params(d);
            let args: Vec<Option<Value>> = bc
                .args(&func.dfg.value_lists)
                .map(|a| match a {
                    cranelift_codegen::ir::BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                    _ => None,
                })
                .collect();
            for (k, &p) in params.iter().enumerate() {
                let a = args.get(k).copied().flatten();
                src.entry(p).and_modify(|s| {
                    if *s != a {
                        *s = None;
                    }
                }).or_insert(a);
            }
        }
    }
    out.retain(|&a, _| {
        let mut v = a;
        for _ in 0..32 {
            v = func.dfg.resolve_aliases(v);
            match func.dfg.value_def(v) {
                ValueDef::Param(b, _) if Some(b) == entry => {
                    return !(noalias.contains(&v) && !scoped_na.contains(&v));
                }
                ValueDef::Param(..) => match src.get(&v) {
                    Some(&Some(s)) if s != v => v = s,
                    _ => return true,
                },
                ValueDef::Result(i, _) => match func.dfg.insts[i] {
                    InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                        let c = |x: Value| {
                            matches!(
                                func.dfg.value_def(func.dfg.resolve_aliases(x)),
                                ValueDef::Result(ci, _) if func.dfg.insts[ci].opcode() == Opcode::Iconst
                            )
                        };
                        if c(args[1]) {
                            v = args[0];
                        } else if c(args[0]) {
                            v = args[1];
                        } else {
                            return true;
                        }
                    }
                    _ if func.dfg.insts[i].opcode() == Opcode::StackAddr => return false,
                    _ => return true,
                },
                _ => return true,
            }
        }
        true
    });
    out
}

/// Values walked per `foreign` query.
const FOREIGN_BUDGET: usize = 32;

/// The qualifying scoped-noalias roots of one loadfwd run (see above).
struct ScopedNa {
    /// `a` → (its region, the concrete root of its source).
    reg: FxHashMap<Value, (Region, Root)>,
    /// Every `a` and every value an `a`'s source roots at.
    bad: FxHashSet<Value>,
    /// Every scoped param that is a root stop of this run (`run_deref`'s
    /// `stop`), qualifying or not: a second name for the caller's memory.
    stops: FxHashSet<Value>,
    entry: Block,
    memo: std::cell::RefCell<FxHashMap<Value, bool>>,
    /// Locs a store or call evicted and rule 4 put back: what the fact
    /// added to this run (`scoped_probe`).
    hits: std::cell::Cell<u32>,
}

impl ScopedNa {
    fn build(
        func: &Function,
        ps: &VMap<Value>,
        noalias: &FxHashSet<Value>,
        scoped_na: &FxHashSet<Value>,
        cfrozen: &FxHashMap<FuncRef, u64>,
        nocap: &FxHashMap<(Inst, u32), u64>,
        entry: Block,
        stops: FxHashSet<Value>,
    ) -> Option<ScopedNa> {
        if !scoped_enabled() || stops.is_empty() {
            return None;
        }
        let none = |stops: FxHashSet<Value>| {
            Some(ScopedNa { reg: Default::default(), bad: Default::default(), stops, entry, memo: Default::default(), hits: Default::default() })
        };
        let seed = SCOPED_REG.with(|c| c.borrow().clone());
        // `PLIRON_TRACE=pliron::scopedna`: why candidates drop out
        // ([seeded, fact gone, no longer a clone-entry param, a stack
        // slot, no single source, escapes]).
        let tron = pliron_cfg::tracing_on()
            && !seed.is_empty()
            && tracing::enabled!(target: "pliron::scopedna", tracing::Level::INFO);
        let mut why = [seed.len(), 0, 0, 0, 0, 0];
        let mut reg: FxHashMap<Value, (Region, Root)> = FxHashMap::default();
        for (&a, &r) in &seed {
            if !scoped_na.contains(&a) || noalias.contains(&a) || !stops.contains(&a) {
                why[if stops.contains(&a) { 1 } else { 2 }] += 1;
                continue;
            }
            let Some(ValueDef::Param(b, _)) = func.dfg.try_value_def(a) else {
                why[2] += 1;
                continue;
            };
            if b == entry || !func.layout.is_block_inserted(b) || !func.dfg.block_params(b).contains(&a) {
                why[2] += 1;
                continue;
            }
            // The caller-side name of `a`'s memory. No single source: no
            // way to recognise that name; a slot: locs key under it.
            let (cr, _) = concrete(func, ps, a);
            if matches!(cr, Root::S(_)) {
                why[3] += 1;
                continue;
            }
            if cr == Root::V(a) {
                why[4] += 1;
                continue;
            }
            reg.insert(a, (r, cr));
        }
        let log = |why: [usize; 6], kept: usize| {
            if tron {
                tracing::info!(
                    target: "pliron::scopedna",
                    "scopedna {}: seed={} nofact={} notparam={} slot={} nosrc={} escapes={} ok={kept}",
                    func.name, why[0], why[1], why[2], why[3], why[4], why[5]
                );
            }
        };
        if reg.is_empty() {
            log(why, 0);
            return none(stops);
        }
        // Rule 2, by the function-wide scan `iso` uses: the candidates
        // join its candidate set (the other scoped names stay excluded).
        // The candidates are not `noalias` roots (lowering): they are for
        // this scan only.
        let rest: FxHashSet<Value> = scoped_na.iter().filter(|v| !reg.contains_key(v)).copied().collect();
        let na2: FxHashSet<Value> = noalias.iter().chain(reg.keys()).copied().collect();
        // A param whose only escapes are `nocapture` call operands
        // (`ncc`) qualifies too (`PLIRON_SCOPED_NCC=0`: isolated only):
        // such a callee cannot keep or return the pointer, so after it
        // returns no pointer based on the param exists outside SSA, and
        // the call itself has an operand based on the param — it is not
        // `foreign` and kills as before. It adds little on the held-out
        // programs (regex: 421 -> 483 of 3362 candidates qualify); most
        // candidates are handed to a callee with no `nocapture` fact.
        let (iso, _, ncc) = isolated_escapes_x(func, &na2, ps, cfrozen, nocap, &rest, false);
        let with_ncc = !pliron_cfg::env_is("PLIRON_SCOPED_NCC", "0");
        let before = reg.len();
        reg.retain(|a, _| iso.contains(&Root::V(*a)) || (with_ncc && ncc.contains(&Root::V(*a))));
        why[5] = before - reg.len();
        log(why, reg.len());
        if reg.is_empty() {
            return none(stops);
        }
        let mut bad: FxHashSet<Value> = reg.keys().copied().collect();
        for &(_, cr) in reg.values() {
            if let Root::V(x) = cr {
                bad.insert(x);
            }
        }
        Some(ScopedNa { reg, bad, stops, entry, memo: Default::default(), hits: Default::default() })
    }

    /// Rule 4: `v` is provably not based on any scoped root.
    fn foreign(&self, func: &Function, ps: &VMap<Value>, v: Value) -> bool {
        let v = func.dfg.resolve_aliases(v);
        if let Some(&m) = self.memo.borrow().get(&v) {
            return m;
        }
        let mut stack = vec![v];
        let mut seen: Vec<Value> = Vec::new();
        let mut ok = true;
        while let Some(x) = stack.pop() {
            let x = func.dfg.resolve_aliases(x);
            if self.bad.contains(&x) {
                ok = false;
                break;
            }
            match self.memo.borrow().get(&x) {
                Some(true) => continue,
                Some(false) => {
                    ok = false;
                    break;
                }
                None => {}
            }
            if seen.contains(&x) {
                continue;
            }
            if seen.len() >= FOREIGN_BUDGET {
                ok = false;
                break;
            }
            seen.push(x);
            match func.dfg.value_def(x) {
                ValueDef::Param(b, _) if b == self.entry => {}
                // A single-source param is its source; a real merge may
                // carry anything.
                ValueDef::Param(..) => match ps.get(&x) {
                    Some(&s) if s != x => stack.push(s),
                    _ => {
                        ok = false;
                        break;
                    }
                },
                ValueDef::Result(i, _) => {
                    let op = func.dfg.insts[i].opcode();
                    // Loads and calls launder: an `a`-based pointer never
                    // reaches memory or a callee (rule 2).
                    if !(op.is_call() || op.can_load()) {
                        stack.extend(func.dfg.inst_args(i).iter().copied());
                    }
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        let mut memo = self.memo.borrow_mut();
        if ok {
            for x in seen {
                memo.insert(x, true);
            }
        } else {
            memo.insert(v, false);
        }
        ok
    }

    /// Locs rooted at a scoped root whose region contains `cur` (rule 3),
    /// minus those whose caller-side root is `wr` (rule 5).
    fn sheltered(
        &self,
        av: &Avail,
        cur: Region,
        rpar: &pliron::cols::ColMap<Region, Region>,
        wr: Option<Root>,
    ) -> Vec<(Loc, Value)> {
        av.iter()
            .filter(|((r, _, _), _)| match r {
                Root::V(a) => self
                    .reg
                    .get(a)
                    .is_some_and(|&(t, cr)| Some(cr) != wr && in_region(cur, t, rpar)),
                _ => false,
            })
            .map(|(&l, &v)| (l, v))
            .collect()
    }
}

/// Run `b`'s transfer function; with `rw`, record forwarded loads.
/// `load (select c, pa, pb)` with both arms forwarding: the result is
/// `select c, aval(pa), aval(pb)`. Keeps the select to scalar types the
/// targets legalize (aarch64 can't pick an i128 or a vector lane-wise).
fn sel_split(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    av: &Avail,
    arg: Value,
    off: i64,
    ty: Type,
) -> Option<Fwd> {
    if !(ty.is_int() && ty.bits() <= 64
        || matches!(
            ty,
            cranelift_codegen::ir::types::F32 | cranelift_codegen::ir::types::F64
        ))
    {
        return None;
    }
    let (r, _) = root(func, ps, na, arg);
    let Root::V(rv) = r else {
        return None;
    };
    let ValueDef::Result(si, _) = func.dfg.value_def(rv) else {
        return None;
    };
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args,
    } = func.dfg.insts[si]
    else {
        return None;
    };
    let (ra, oa) = norm_root(func, ps, na, args[1]);
    let (rb, ob) = norm_root(func, ps, na, args[2]);
    let t = *av.get(&(ra, oa.wrapping_add(off), ty))?;
    let e = *av.get(&(rb, ob.wrapping_add(off), ty))?;
    if func.dfg.value_type(t) != ty || func.dfg.value_type(e) != ty {
        return None;
    }
    Some(Fwd::Sel {
        c: func.dfg.resolve_aliases(args[0]),
        t,
        e,
    })
}

#[allow(clippy::too_many_arguments)]
fn transfer(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    na0: &FxHashSet<Value>,
    b: Block,
    av: &mut Avail,
    rw: Option<&mut Vec<(Inst, Fwd)>>,
    iso: &RootSet,
    ncc: &RootSet,
    inv_insts: &FxHashSet<Inst>,
    invs: &mut FxHashSet<Loc>,
    cur: Option<Region>,
    ofz: &FxHashMap<Value, Vec<(u64, Region)>>,
    invreg: &mut FxHashMap<Loc, Vec<Region>>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    nw: &FxHashMap<FuncRef, bool>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    wclean: &FxHashSet<(Inst, u32)>,
    bnd: &VMap<u64>,
    pm: &VMap<(Root, i64)>,
    eh: bool,
    nm: &NrMemo,
    sc: Option<&ScopedNa>,
    sp: Option<&crate::slotprov::SlotProv>,
    vec_fwd: bool,
) {
    let sp_ctx = sp.map(|sp| (func, sp));
    let mut rw = rw;
    // `na` is `na0` plus the `ofrozen` stop names (`run`'s `stop`): any
    // extra member means a loc can be keyed under a stop name.
    let has_stops = na.len() > na0.len();
    // A proven `(root, min offset)` for an address `root` left opaque —
    // `root_min` through bounded addends, then a `pm` hop through a
    // solved param (a `base + 8` cursor posing as `base`). Lets `kill`
    // keep locs the store provably writes above. `off` is the caller's
    // exact offset from the opaque root value.
    let ms_of = |rv: Value, off: i64| {
        let (mr, mo) = nm.rm(func, ps, na, bnd, rv);
        let (mr, mo) = match mr {
            Root::V(q) => match pm.get(&q) {
                Some(&(qr, qo)) => (qr, mo.wrapping_add(qo)),
                None => (mr, mo),
            },
            _ => (mr, mo),
        };
        match mo.wrapping_add(off) {
            mo if mo != 0 => Some((mr, mo)),
            _ => None,
        }
    };
    for i in func.layout.block_insts(b) {
        let op = func.dfg.insts[i].opcode();
        match func.dfg.insts[i] {
            InstructionData::Load {
                opcode: Opcode::Load,
                arg,
                offset,
                flags,
            } if notrap(func, i) => {
                let res = func.dfg.first_result(i);
                let ty = func.dfg.value_type(res);
                // Loc keys use the normalized root — `ofz` bookkeeping
                // keeps the scope-named one, since its byte bound is
                // measured from the operand, not the slot.
                let ((r0, o0), (r, o)) = nm.pair(func, ps, na, arg);
                let off = o.wrapping_add(i64::from(i32::from(offset)));
                let off0 = o0.wrapping_add(i64::from(i32::from(offset)));
                let loc = (r, off, ty);
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::loadfwd", tracing::Level::DEBUG)
                {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::loadfwd", "load {res} arg {arg} root {r:?} off {off} av={:?}",
                            av.get(&loc)
                        )
                    };
                }
                // `!invariant.load`: the location holds one value for the
                // whole program point range the load is legal at — mark it
                // unkillable so later stores can't evict the forwarding.
                if !inv_insts.is_empty() && inv_insts.contains(&i) {
                    invs.insert(loc);
                }
                // `*v` is frozen while the clone that binds `v` runs —
                // inside the region, stores can't clobber locs rooted at
                // the operand (`region_frozen_op`). The bytes bound keeps
                // `pivot + 8` from claiming `pivot`'s frozen slot.
                if !ofz.is_empty()
                    && let Root::V(rv) = r0
                    && let Some(rs) = ofz.get(&rv)
                {
                    for &(bytes, reg) in rs {
                        if off0 >= 0
                            && off0.saturating_add(i64::from(ty.bytes())) <= bytes as i64
                            && cur.is_some_and(|cur| in_region(cur, reg, rpar))
                        {
                            if pliron_cfg::tracing_on() {
                                tracing::debug!(target: "pliron::loadfwd",
                                    "frozen: {res} loc {loc:?} region {reg:?} (cur {cur:?}, operand {rv})")
                            };
                            invreg.entry(loc).or_default().push(reg);
                        }
                    }
                }
                // `PLIRON_SCOPED_NOALIAS`: an address based on a scoped
                // stop names the caller's memory a second time, so what
                // is known under the caller's name holds for this load
                // (a field the caller stored before the call). One way
                // only: a load through the stop does not publish its
                // result under the caller's name. With that,
                // rust-compression ended in a `change_to_alias` of a
                // value onto itself and a verifier error (two loads
                // forwarded to each other; not traced further).
                if let (Some(sc), Root::V(x)) = (sc, r)
                    && sc.stops.contains(&x)
                    && !av.contains_key(&loc)
                {
                    let (p0, q0) = nm.n0(func, ps, na0, arg);
                    let pl = (p0, q0.wrapping_add(i64::from(i32::from(offset))), ty);
                    if let Some(&v) = av.get(&pl) {
                        av.insert(loc, v);
                    }
                }
                if let Some(&v) = av.get(&loc) {
                    if let Some(rw) = rw.as_deref_mut() {
                        if func.dfg.value_type(v) == ty {
                            rw.push((i, Fwd::V(v)));
                        } else if *EXTSRC
                            && ty.is_int()
                            && !ty.is_vector()
                            && func.dfg.value_type(v).bits() > ty.bits()
                            && (ty == types::I8
                                || func.dfg.mem_flags[flags].explicit_endianness()
                                    != Some(cranelift_codegen::ir::Endianness::Big))
                        {
                            // `v` came from a `uloadN`/`sloadN` of exact width
                            // `ty` (`PLIRON_LOADFWD_EXTSRC`): recover the
                            // narrow value with `ireduce`.
                            rw.push((i, Fwd::Narrow { v, shift: 0, mty: ty, signed: false }));
                        }
                    }
                } else if ty.is_vector()
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some(v) = min_match(av, loc_key, |&(r2, o2, t2), v| {
                        (r2 == r
                            && o2 == off
                            && t2.is_vector()
                            && t2.bytes() == ty.bytes()
                            && func.dfg.value_type(v) == t2)
                            .then_some(v)
                    })
                {
                    rw.push((i, Fwd::Bitcast(v)));
                    av.insert(loc, res);
                } else if pun_on()
                    && let Some(ot) = pun_twin(ty)
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some(&v) = av.get(&(r, off, ot))
                    && func.dfg.value_type(v) == ot
                {
                    // `PLIRON_LDFWD_PUN`: an `i32` store read back as `f32`
                    // (`array::IntoIter` copies `[f32; 3]` as words).
                    rw.push((i, Fwd::Bitcast(v)));
                    av.insert(loc, res);
                } else if *NARROW
                    && !ty.is_vector()
                    && (ty.is_int() || ty == types::F32 || ty == types::F64)
                    && ty.bits() <= 64
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some(bits) = vconst_src(func, av, r, off, ty.bytes())
                {
                    rw.push((i, Fwd::Const { bits, mty: ty, signed: false }));
                    av.insert(loc, res);
                } else if *NARROW
                    && *NARROWFIRST
                    && ty.is_int()
                    && !ty.is_vector()
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some((v, shift)) = narrow_src(func, av, r, off, ty.bytes())
                {
                    // Extraction before re-reading: when both apply (a
                    // `store (load s)` covers the location) the register
                    // halving is strictly better than the copy-source
                    // load srccopy would emit — brotli's compaction loop
                    // kept reloading `pairs[i].idx1/idx2` out of memory
                    // although the wide pair copy holding them was in a
                    // register already. (Opt-in, see `NARROWFIRST`.)
                    rw.push((i, Fwd::Narrow { v, shift, mty: ty, signed: false }));
                    av.insert(loc, res);
                } else if *SRCCOPY
                    && rw.is_some()
                    && let Some((addr, offset, flags)) = {
                        let (_, (r2, o2)) = kpair(func, ps, na, nm, arg);
                        let o2 = o2.wrapping_add(i64::from(i32::from(offset)));
                        copy_src(func, ps, na, nm, av, r2, o2, ty)
                            .or_else(|| copy_src_join(func, ps, na, nm, av, i, r2, o2, ty))
                    }
                {
                    let (sr, so) = nm.pair(func, ps, na, addr).1;
                    let soff = so.wrapping_add(i64::from(offset));
                    if *NARROW
                        && !ty.is_vector()
                        && (ty.is_int() || ty == types::F32 || ty == types::F64)
                        && ty.bits() <= 64
                        && let Some(bits) = vconst_src(func, av, sr, soff, ty.bytes())
                    {
                        rw.as_deref_mut().unwrap().push((
                            i,
                            Fwd::Const { bits, mty: ty, signed: false },
                        ));
                    } else {
                        rw.as_deref_mut().unwrap().push((
                            i,
                            Fwd::SrcLoad { op: Opcode::Load, addr, offset, rty: ty, flags },
                        ));
                    }
                    av.insert(loc, res);
                } else if *NARROW
                    && !*NARROWFIRST
                    && ty.is_int()
                    && !ty.is_vector()
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some((v, shift)) = narrow_src(func, av, r, off, ty.bytes())
                {
                    // Default order: extraction only where the copy-source
                    // re-read cannot answer.
                    rw.push((i, Fwd::Narrow { v, shift, mty: ty, signed: false }));
                    av.insert(loc, res);
                } else if vec_fwd
                    && ty.is_vector()
                    && ty.bytes() == 16
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some(f) = vec_build_src(func, av, i, r, off, ty)
                {
                    rw.push((i, f));
                    av.insert(loc, res);
                } else if vec_fwd
                    && !ty.is_vector()
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some(f) = vec_extract_src(func, av, i, r, off, ty, false)
                {
                    rw.push((i, f));
                    av.insert(loc, res);
                } else if *NARROW
                    && ty.is_int()
                    && !ty.is_vector()
                    && let Some(rw) = rw.as_deref_mut()
                    && let Some(parts) = join_src(func, av, i, r, off, ty)
                {
                    rw.push((i, Fwd::Join(parts)));
                    av.insert(loc, res);
                } else if let Some(s) = rw
                    .is_some()
                    .then(|| sel_split(func, ps, na, av, arg, off, ty))
                    .flatten()
                {
                    rw.as_deref_mut().unwrap().push((i, s));
                } else if av.len() < MAX_ENTRIES {
                    av.insert(loc, res);
                }
            }
            // `uloadN`/`sloadN` of an available value (exact width, or the
            // low/high part of a wider store): extract and extend.
            // With `PLIRON_LOADFWD_EXTSRC=1`, also record an unforwarded
            // extending load's result under its memory width `mty` so later
            // `load.<mty>` / `uloadN` / `sloadN` at the same location can
            // reuse it (`csv` `scan_and_copy` and DFA read `input[nin]` as
            // `uload8.i64` then `load.i8` with no store between).
            InstructionData::Load { opcode: lop, arg, offset, flags }
                if *NARROW
                    && (rw.is_some() || *EXTSRC)
                    && notrap(func, i)
                    && matches!(
                        lop,
                        Opcode::Uload8 | Opcode::Uload16 | Opcode::Uload32 | Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32
                    ) =>
            {
                let res = func.dfg.first_result(i);
                let rty = func.dfg.value_type(res);
                let mty = match lop {
                    Opcode::Uload8 | Opcode::Sload8 => types::I8,
                    Opcode::Uload16 | Opcode::Sload16 => types::I16,
                    _ => types::I32,
                };
                let signed = matches!(lop, Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32);
                let (r, o) = nm.pair(func, ps, na, arg).1;
                let off = o.wrapping_add(i64::from(i32::from(offset)));
                let loc = (r, off, mty);
                let le_ok = mty == types::I8
                    || func.dfg.mem_flags[flags].explicit_endianness()
                        != Some(cranelift_codegen::ir::Endianness::Big);
                if rw.is_some() {
                    let hit = av.get(&loc).map(|&v| (v, 0)).or_else(|| narrow_src(func, av, r, off, mty.bytes()));
                    if let Some(bits) = vconst_src(func, av, r, off, mty.bytes()) {
                        rw.as_deref_mut().unwrap().push((i, Fwd::Const { bits, mty, signed }));
                    } else if let Some((v, shift)) = hit {
                        let exact_ext = shift == 0
                            && func.dfg.value_type(v) == rty
                            && func
                                .dfg
                                .value_def(v)
                                .inst()
                                .is_some_and(|di| func.dfg.insts[di].opcode() == lop);
                        if exact_ext {
                            rw.as_deref_mut().unwrap().push((i, Fwd::V(v)));
                        } else {
                            rw.as_deref_mut().unwrap().push((i, Fwd::Narrow { v, shift, mty, signed }));
                        }
                    } else if vec_fwd
                        && let Some(f) = vec_extract_src(func, av, i, r, off, mty, signed)
                    {
                        rw.as_deref_mut().unwrap().push((i, f));
                    } else if *SRCCOPY
                        && let Some((addr, offset, flags)) = {
                            let (_, (r2, o2)) = kpair(func, ps, na, nm, arg);
                            let o2 = o2.wrapping_add(i64::from(i32::from(offset)));
                            copy_src(func, ps, na, nm, av, r2, o2, mty)
                        }
                    {
                        rw.as_deref_mut().unwrap().push((
                            i,
                            Fwd::SrcLoad {
                                op: lop,
                                addr,
                                offset,
                                rty,
                                flags,
                            },
                        ));
                    } else if *EXTSRC && le_ok && !av.contains_key(&loc) && av.len() < MAX_ENTRIES {
                        av.insert(loc, res);
                    }
                } else if *EXTSRC && le_ok && !av.contains_key(&loc) && av.len() < MAX_ENTRIES {
                    av.insert(loc, res);
                }
            }
            InstructionData::Store {
                opcode: Opcode::Store,
                args,
                offset,
                ..
            } if notrap(func, i) => {
                let val = func.dfg.resolve_aliases(args[0]);
                let ty = func.dfg.value_type(val);
                let (r, o) = nm.pair(func, ps, na, args[1]).1;
                let o = o.wrapping_add(i64::from(i32::from(offset)));
                // `PLIRON_RSE` (opt-in): the location already holds exactly
                // this value — memory is unchanged, so nothing is killed
                // and the store itself is dead. Exactness is the whole
                // test: same root, offset, type and SSA value. (`writefx`
                // keeping a drop temp's `av` entries across a glue call is
                // what makes the drain loop's re-build stores redundant.)
                // The map probe first: it is cheaper than the knob read
                // (thread-local read-window bookkeeping, 1.6G on
                // polars_core), and a step that never meets an exact match
                // does not depend on the knob, so not recording it there
                // is what the step cache wants anyway.
                let redundant = av.get(&(r, o, ty)) == Some(&val) && *RSE;
                if redundant {
                    if let Some(rw) = rw.as_deref_mut() {
                        rw.push((i, Fwd::Remove));
                    }
                    continue;
                }
                let ms = match r {
                    Root::V(rv) => ms_of(rv, o),
                    _ => None,
                };
                // `PLIRON_SCOPED_NOALIAS`: locs of an inlined callee's
                // `noalias` param outlive a store through a pointer not
                // based on it, inside the clone (`ScopedNa`). Put back
                // after the kills below.
                let kept: Vec<(Loc, Value)> = match (sc, cur) {
                    (Some(sc), Some(cur)) => {
                        let k = sc.sheltered(av, cur, rpar, Some(concrete(func, ps, args[1]).0));
                        let f = !k.is_empty() && sc.foreign(func, ps, args[1]);
                        if !k.is_empty() && rw.is_some() && pliron_cfg::tracing_on() {
                            tracing::info!(target: "pliron::scopedna", "scopedna-store {}: locs={} foreign={f}", func.name, k.len());
                        }
                        if f { k } else { Vec::new() }
                    }
                    _ => Vec::new(),
                };
                let (r0_base, o0_base) = nm.n0(func, ps, na0, args[1]);
                let o0_checked = o0_base.checked_add(i64::from(i32::from(offset)));
                let (r0, o0) = (r0_base, o0_base.wrapping_add(i64::from(i32::from(offset))));
                // `PLIRON_SCOPED_NOALIAS`: with a scoped stop one object
                // has two names, and the kills below compare roots by
                // name: a store to `a+0` would evict the caller-named
                // `p+8` (and the reverse) as a store through an unrelated
                // pointer. A loc whose plain name has the store's plain
                // root and does not overlap it is not written. Put back
                // after the kills, with `kept`.
                let same_obj: Vec<(Loc, Value)> = match sc {
                    Some(sc) => {
                        let n = i64::from(ty.bytes());
                        av.iter()
                            .filter(|&(&(r2, o2, t2), _)| {
                                let (pr, po) = match r2 {
                                    Root::V(x) if sc.stops.contains(&x) => {
                                        let (rx, ox) = nm.n0(func, ps, na0, x);
                                        (rx, ox.wrapping_add(o2))
                                    }
                                    _ => (r2, o2),
                                };
                                pr == r0
                                    && (po >= o0.saturating_add(n) || o0 >= po.saturating_add(i64::from(t2.bytes())))
                            })
                            .map(|(&l, &v)| (l, v))
                            .collect()
                    }
                    None => Vec::new(),
                };
                // `PLIRON_LINDIS`: locs whose address is the store's
                // `base + scale * idx` at a disjoint constant offset.
                let lin_keep: Vec<(Loc, Value)> = match r {
                    Root::V(rv) if *LINDIS => match nm.lin(func, rv) {
                        Some(sl) => {
                            let n = i64::from(ty.bytes());
                            av.iter()
                                .filter(|&(&(r2, o2, t2), _)| match r2 {
                                    Root::V(y) if y != rv => nm.lin(func, y).is_some_and(|l| {
                                        lin_disjoint(sl, o, n, l, o2, i64::from(t2.bytes()))
                                    }),
                                    _ => false,
                                })
                                .map(|(&l, &v)| (l, v))
                                .collect()
                        }
                        None => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                let own_roots: Vec<Root> = if matches!(r, Root::V(_))
                    && (!invs.is_empty() || !invreg.is_empty())
                {
                    store_own_roots(func, ps, na, args[1])
                } else {
                    Vec::new()
                };
                let stop_alt = has_stops && *STOPALT;
                // Locs kept under an `ofrozen` stop name (`kill_stops`).
                let stop0 = |x: Value| {
                    (has_stops && na.contains(&x) && !na0.contains(&x))
                        .then(|| nm.n0(func, ps, na0, x))
                };
                let alt = (stop_alt && (r0 != r || o0 != o))
                    .then_some(o0_checked.map(|oc| (r0, oc)))
                    .flatten();
                let stop0_opt: Option<&dyn Fn(Value) -> Option<(Root, i64)>> =
                    stop_alt.then_some(&stop0);
                kill_inner_alt(
                    av, r, o, ty, ms, alt, stop0_opt, &own_roots, iso, ncc, invs, cur, invreg, rpar, sp_ctx,
                );
                // `na` includes `ofrozen` stops but `iso`/`ncc` classify
                // under `na0` — the same memory can carry two root names.
                // Kill under the `na0` name too or the store dodges the
                // classification it was made under.
                if r0 != r || o0 != o {
                    kill_inner_alt(
                        av, r0, o0, ty, None, None, stop0_opt, &own_roots, iso, ncc, invs, cur, invreg, rpar, sp_ctx,
                    );
                }
                let imm = |l: &Loc| {
                    invs.contains(l)
                        || cur.is_some_and(|cur| {
                            invreg
                                .get(l)
                                .is_some_and(|rs| rs.iter().any(|&t| in_region(cur, t, rpar)))
                        })
                };
                if has_stops {
                    kill_stops(av, (r0, o0, ty), &stop0, iso, ncc, &imm, sp_ctx);
                }
                // A store through `select c, pa, pb` may write either
                // arm's location — kill both so kept locs don't forward
                // stale values (the select's own root is opaque `V`).
                if let Root::V(rv) = r
                    && let ValueDef::Result(si, _) = func.dfg.value_def(rv)
                    && let InstructionData::Ternary {
                        opcode: Opcode::Select,
                        args: sargs,
                    } = func.dfg.insts[si]
                {
                    for &a in &sargs[1..] {
                        let (ra, oa) = nm.pair(func, ps, na, a).1;
                        let oa = oa.wrapping_add(o);
                        let ms = match ra {
                            Root::V(arv) => ms_of(arv, oa),
                            _ => None,
                        };
                        let aown: Vec<Root> = if matches!(ra, Root::V(_))
                            && (!invs.is_empty() || !invreg.is_empty())
                        {
                            store_own_roots(func, ps, na, a)
                        } else {
                            Vec::new()
                        };
                        let (ra0, oa0_base) = nm.n0(func, ps, na0, a);
                        let oa0_checked = oa0_base.checked_add(o);
                        let oa0 = oa0_base.wrapping_add(o);
                        let aalt = (stop_alt && (ra0 != ra || oa0 != oa))
                            .then_some(oa0_checked.map(|oc| (ra0, oc)))
                            .flatten();
                        kill_inner_alt(
                            av, ra, oa, ty, ms, aalt, stop0_opt, &aown, iso, ncc, invs, cur, invreg, rpar, sp_ctx,
                        );
                        if ra0 != ra || oa0 != oa {
                            kill_inner_alt(
                                av, ra0, oa0, ty, None, None, stop0_opt, &aown, iso, ncc, invs, cur, invreg, rpar, sp_ctx,
                            );
                        }
                        if has_stops {
                            kill_stops(av, (ra0, oa0, ty), &stop0, iso, ncc, &imm, sp_ctx);
                        }
                    }
                }
                for (l, v) in kept {
                    if av.insert(l, v).is_none()
                        && let Some(sc) = sc
                    {
                        sc.hits.set(sc.hits.get() + 1);
                    }
                }
                for (l, v) in same_obj {
                    av.insert(l, v);
                }
                for (l, v) in lin_keep {
                    av.insert(l, v);
                }
                let is_vconst_store = ty.is_vector() && const_vec_bytes(func, val).is_some();
                if av.len() < MAX_ENTRIES || is_vconst_store {
                    av.insert((r, o, ty), val);
                    // A store through a scoped stop is also a store to the
                    // caller's name of that memory.
                    if let (Some(sc), Root::V(x)) = (sc, r)
                        && sc.stops.contains(&x)
                        && (r0 != r || o0 != o)
                    {
                        av.insert((r0, o0, ty), val);
                    }
                }
            }
            _ if op.is_call() => {
                if !write_free(func, i, nw, eh) {
                    // `PLIRON_SCOPED_NOALIAS`: the same for a call inside
                    // the clone none of whose operands is based on the
                    // param — it was never stored or passed anywhere, so
                    // the callee holds no pointer based on it.
                    let kept: Vec<(Loc, Value)> = match (sc, cur) {
                        (Some(sc), Some(cur)) => {
                            let k = sc.sheltered(av, cur, rpar, None);
                            let f = !k.is_empty() && func.dfg.inst_values(i).all(|v| sc.foreign(func, ps, v));
                            if !k.is_empty() && rw.is_some() && pliron_cfg::tracing_on() {
                                tracing::info!(target: "pliron::scopedna", "scopedna-call {}: locs={} foreign={f}", func.name, k.len());
                            }
                            if f { k } else { Vec::new() }
                        }
                        _ => Vec::new(),
                    };
                    // Roots this call can reach through its args: a
                    // `nocapture` callee can't stash the pointer, but it
                    // may still write the pointee — drop `ncc` locs the
                    // call is actually handed (other `ncc` locs survive:
                    // no lasting alias exists for it to write through).
                    // For `*Indirect` insts the callee value rides arg 0 —
                    // a fn pointer, harmless to include.
                    let mut reach: FxHashSet<Root> = FxHashSet::default();
                    // `PLIRON_WRITEFX` (opt-in, `Pipe::wclean`): an arg
                    // position the callee never writes through at depth 0
                    // hands the call no write access to the root the arg
                    // is based on — given the position's `nocapture`
                    // certification (which `ncc` classification already
                    // required) no memory anywhere holds a pointer into
                    // the root, so a depth-1+ callee write cannot reach it
                    // either, and the loc survives. Positions without the
                    // fact contribute their roots exactly as before.
                    let nargs = func.dfg.inst_args(i).len();
                    for (k, v) in func.dfg.inst_values(i).enumerate() {
                        if k < nargs {
                            let clean = match func.dfg.insts[i] {
                                InstructionData::Call { .. } | InstructionData::TryCall { .. } => {
                                    nocap.contains_key(&(i, k as u32))
                                        && wclean.contains(&(i, k as u32))
                                }
                                InstructionData::CallIndirect { .. }
                                | InstructionData::TryCallIndirect { .. } => {
                                    k > 0 && nocap.contains_key(&(i, (k - 1) as u32))
                                        && wclean.contains(&(i, (k - 1) as u32))
                                }
                                _ => false,
                            };
                            if clean {
                                continue;
                            }
                        }
                        reach.insert(nm.pair(func, ps, na, v).1.0);
                        // `iso`/`ncc` were classified under `na0`
                        // (`noalias` alone); a `ofrozen` stop on an arg
                        // (`na` includes them) renames its root, so the
                        // plain-`noalias` root must be in `reach` too or
                        // an ncc loc survives a call that mutates it.
                        reach.insert(nm.n0(func, ps, na0, v).0);
                    }
                    av.retain(|&(r, o, t), _| {
                        let keep = iso.contains(&r)
                            || sp_ctx.is_some_and(|(f, sp)| sp.slot_of(f, r).is_some())
                            || (ncc.contains(&r) && !reach.contains(&r))
                            || invs.contains(&(r, o, t));
                        // The freeze is a derived fact (inline leaf
                        // resolution, region tags across block merges);
                        // the handoff is the physical one. A call holding
                        // a pointer based on the frozen root in a
                        // write-capable position may write the pointee
                        // through it — cmp3 `Sets::build`'s join fold,
                        // where the accumulator slot's own address is the
                        // callee's sret out-pointer — and when the two
                        // facts conflict the handoff wins, exactly the
                        // rule `ncc` already follows and the call-arm
                        // analogue of `kill`'s `own`.
                        let kreg = !keep
                            && !reach.contains(&r)
                            && cur.is_some_and(|cur| {
                                invreg
                                    .get(&(r, o, t))
                                    .is_some_and(|rs| rs.iter().any(|&t2| in_region(cur, t2, rpar)))
                            });
                        if kreg && pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::loadfwd",
                                "call {i}: region keeps {:?} (cur {cur:?}, regions {:?})",
                                (r, o, t), invreg.get(&(r, o, t)))
                        };
                        keep || kreg
                    });
                    for (l, v) in kept {
                        if av.insert(l, v).is_none()
                            && let Some(sc) = sc
                        {
                            sc.hits.set(sc.hits.get() + 1);
                        }
                    }
                }
            }
            _ if op.can_store()
                || op.other_side_effects()
                || matches!(op, Opcode::AtomicLoad | Opcode::Fence) =>
            {
                av.retain(|&(r, o, t), _| {
                    invs.contains(&(r, o, t))
                        || cur.is_some_and(|cur| {
                            invreg
                                .get(&(r, o, t))
                                .is_some_and(|rs| rs.iter().any(|&t2| in_region(cur, t2, rpar)))
                        })
                });
            }
            _ => {}
        }
    }
}

fn meet(acc: &mut Option<Avail>, x: &Avail) {
    match acc {
        None => *acc = Some(x.clone()),
        Some(a) => a.retain(|k, v| x.get(k) == Some(v)),
    }
}

fn meet_iso(acc: &mut Option<Avail>, x: &Avail, iso: &RootSet) {
    match acc {
        None => {
            let mut m = Avail::default();
            for (&k, &v) in x {
                if iso.contains(&k.0) {
                    m.insert(k, v);
                }
            }
            *acc = Some(m);
        }
        Some(a) => a.retain(|k, v| iso.contains(&k.0) && x.get(k) == Some(v)),
    }
}

/// Forward loads in `func`; returns the number removed.
/// `inv_insts`: loads rustc marked `!invariant.load` — their locations
/// forward across any store (the pointee can't legally change).
/// `ofrozen`: caller-side operands bound to `noalias readonly` clone
/// params — `*v` is immutable for the clone's region (`breg`/`rpar`
/// scope the immunity, like LLVM's `!alias.scope`/`!noalias`).
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub fn run(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    pf: &crate::proots::Facts,
    ps: &VMap<Value>,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    inv_insts: &FxHashSet<Inst>,
    ofrozen: &FxHashMap<Value, Vec<(u64, Region)>>,
    breg: &FxHashMap<Block, Region>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    nw: &FxHashMap<FuncRef, bool>,
    cfrozen: &FxHashMap<FuncRef, u64>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    wclean: &FxHashSet<(Inst, u32)>,
) -> usize {
    run_deref(func, cfg, pf, ps, noalias, scoped_na, inv_insts, ofrozen, breg, rpar, nw, cfrozen, nocap, wclean, &FxHashMap::default(), None)
}

/// `run` with the dereferenceable-parameter facts (`Pipe::deref`), which
/// make critical-edge PRE loads from those parameters speculatable.
#[allow(clippy::too_many_arguments)]
pub fn run_deref(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    pf: &crate::proots::Facts,
    ps: &VMap<Value>,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    inv_insts: &FxHashSet<Inst>,
    ofrozen: &FxHashMap<Value, Vec<(u64, Region)>>,
    breg: &FxHashMap<Block, Region>,
    rpar: &pliron::cols::ColMap<Region, Region>,
    nw: &FxHashMap<FuncRef, bool>,
    cfrozen: &FxHashMap<FuncRef, u64>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    wclean: &FxHashSet<(Inst, u32)>,
    deref: &FxHashMap<Value, (u64, bool)>,
    // The pipeline's `Uses` index for this IR version, when one is
    // already built (`Analysis::uses_cached`). `canon_nonneg_iv_compares`
    // below changes condition codes only, so it still holds after it.
    uses: Option<std::rc::Rc<crate::uses::Uses>>,
) -> usize {
    // Expose small checked range-loop counters to `bunroll` before the
    // early loop rotates their shape. This rewrite only changes a compare
    // condition, so the memory dataflow below is unaffected.
    let _ = crate::clifpeep::canon_nonneg_iv_compares(func);
    let _g_setup = pliron_cfg::asite_guard!("lf::setup");
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let probing = PROBE.with(|c| c.get()).is_some();
    let collect_sstops = |func: &Function,
                          noalias: &FxHashSet<Value>,
                          scoped_na: &FxHashSet<Value>,
                          entry: Block|
     -> FxHashSet<Value> {
        SCOPED_REG.with(|c| {
            c.borrow()
                .keys()
                .copied()
                .filter(|&a| {
                    scoped_na.contains(&a)
                        && !noalias.contains(&a)
                        && matches!(func.dfg.try_value_def(a), Some(ValueDef::Param(b, _))
                            if b != entry && func.layout.is_block_inserted(b) && func.dfg.block_params(b).contains(&a))
                })
                .collect()
        })
    };
    // During a `scopedfwd` probe, `hits` can only increment when
    // `ScopedNa::build` finds a live non-empty `sstops` set. Checking
    // before `rpo_of`/`ldst_of`/`isolated_escapes_with_dyn` skips all of
    // them on functions with no surviving scoped-noalias param.
    let mut precomputed_sstops: Option<FxHashSet<Value>> = if probing {
        let ss = collect_sstops(func, noalias, scoped_na, entry);
        if ss.is_empty() {
            return 0;
        }
        Some(ss)
    } else {
        None
    };
    let rpo_of = |cfg: &ControlFlowGraph| {
        // Reverse postorder.
        let mut post = Vec::new();
        let mut seen: cranelift_codegen::entity::SecondaryMap<Block, bool> =
            cranelift_codegen::entity::SecondaryMap::new();
        let mut stack = vec![(entry, false)];
        while let Some((b, done)) = stack.pop() {
            if done {
                post.push(b);
                continue;
            }
            if seen[b] {
                continue;
            }
            seen[b] = true;
            stack.push((b, true));
            for s in cfg.succ_iter(b) {
                if !seen[s] {
                    stack.push((s, false));
                }
            }
        }
        post.reverse();
        post
    };
    let prof2 = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::loadfwd", tracing::Level::INFO);
    let t0 = prof2.then(std::time::Instant::now);
    // `cfg`/`pf`/`ps` are step-entry snapshots from `Analysis::lf_inputs`
    // (shared with dse's alias map); a rebuilt CFG after `pre` mutates
    // goes in `cfg2` below. `pf`/`ps` intentionally stay stale across
    // that mutation, exactly as the one-shot build did.
    let mut cfg2: Option<ControlFlowGraph> = None;
    let mut rpo = rpo_of(cfg);
    // One reachable-block scan builds BOTH the `has_load` early-exit check
    // (replacing the old full-layout scan) and `has_ldst[b]` so `pre` and
    // the forward fixpoint skip `transfer` on pure/branch blocks when
    // incoming `av` is empty (`transfer(empty, no-ldst-block) == empty`).
    // When `probing` (`scopedfwd`), also track `has_clobber` so functions
    // with no store/call skip `pmroots`, `iso`, `ScopedNa::build`, and
    // the entire availability fixpoint.
    let ldst_of = |func: &Function, rpo: &[Block], need_clobber: bool| {
        let mut m: cranelift_codegen::entity::SecondaryMap<Block, bool> =
            cranelift_codegen::entity::SecondaryMap::new();
        let mut load_count = 0u32;
        let mut any_store = false;
        let mut any_clobber = false;
        for &b in rpo {
            let mut has_st = false;
            let mut has_ld = false;
            for i in func.layout.block_insts(b) {
                let d = &func.dfg.insts[i];
                match *d {
                    InstructionData::Load { .. } => {
                        has_ld = true;
                        load_count = load_count.saturating_add(1);
                        if load_count >= 2 && (!need_clobber || any_clobber) {
                            break;
                        }
                    }
                    InstructionData::Store { .. } => {
                        has_st = true;
                        any_store = true;
                        any_clobber = true;
                    }
                    _ if need_clobber && !any_clobber => {
                        let op = d.opcode();
                        if op.is_call() || op.can_store() {
                            any_clobber = true;
                        }
                    }
                    _ => {}
                }
            }
            if has_ld || has_st {
                m[b] = true;
            }
        }
        (m, load_count, any_store, any_clobber)
    };
    let (mut has_ldst, load_count, has_store, has_clobber) = ldst_of(func, &rpo, probing);
    let has_load = load_count > 0;
    if probing && (!has_load || !has_clobber) {
        return 0;
    }
    if !probing && !has_load && !*RSE {
        return 0;
    }
    // A single load with no store and no loop can never forward from a
    // dominating load/store or hoist out of a loop in `pre`.
    if !probing && !*RSE && load_count == 1 && !has_store {
        let mut rpo_pos: cranelift_codegen::entity::SecondaryMap<Block, u32> =
            cranelift_codegen::entity::SecondaryMap::new();
        for (idx, &b) in rpo.iter().enumerate() {
            rpo_pos[b] = idx as u32 + 1;
        }
        let has_backedge = rpo.iter().any(|&b| {
            let bp = rpo_pos[b];
            cfg.pred_iter(b).any(|p| {
                let pp = rpo_pos[p.block];
                pp != 0 && pp >= bp
            })
        });
        if !has_backedge {
            return 0;
        }
    }
    let mut n = 0;
    // `ms` disjointness pays off in `pre` (more locs survive → more
    // redundancy hoisting — fewer loads execute) but not in the plain
    // forwarding pass: there it only swaps a load for a value defined
    // earlier, lengthening live ranges into regalloc pressure (measured
    // ~10% on hashmap's probe loop vs ~0 on sortw's pivot reloads). The
    // fwd half stays behind a flag for now.
    let pre_ms = crate::pass_enabled("PLIRON_MINROOT_PRE");
    let fwd_ms = crate::env_set("PLIRON_MINROOT_FWD");
    // `pre` runs below exactly when this holds; without it (a scopedfwd
    // probe, `PLIRON_SCOPEDFWD_PRE=0`) `pre_ms` has no reader, and the
    // bounds and param roots are only `pre`'s.
    let will_pre = crate::pass_enabled("PLIRON_LOADPRE") && !NO_PRE.with(|c| c.get()) && !probing;
    let pre_ms = pre_ms && will_pre;
    let bnd = if pre_ms || fwd_ms {
        pliron_cfg::asite!("lf::bounds", || crate::proots::bounds_on(func, pf, &bnd_roots(func, ps)))
    } else {
        VMap::default()
    };
    // Root-resolution stop set: real `noalias` plus frozen operands —
    // either way the value names its own memory scope. `isolated` keeps
    // the real set so operand values don't get function-wide immunity.
    let mut stop: FxHashSet<Value> = noalias.iter().chain(ofrozen.keys()).copied().collect();
    // `PLIRON_SCOPED_NOALIAS`: an inlined callee's `&mut` param that is
    // still its clone's entry param is a second name for the caller's
    // memory, like an operand-frozen operand: a stop here and not in
    // `noalias`, so the store arms kill under both names and
    // `kill_stops` translates locs kept under it.
    let sstops: FxHashSet<Value> = precomputed_sstops
        .take()
        .unwrap_or_else(|| collect_sstops(func, noalias, scoped_na, entry));
    stop.extend(sstops.iter().copied());
    // During a `scopedfwd` probe, `will_pre` is false and `iso`/`ncc` are
    // unused if `ScopedNa::build` rejects every candidate. Build `sc`
    // first so rejected functions skip `isolated_escapes_with_dyn`.
    let mut precomputed_sc: Option<Option<ScopedNa>> = if probing {
        let sc = pliron_cfg::asite!("lf::scna", || {
            ScopedNa::build(func, ps, noalias, scoped_na, cfrozen, nocap, entry, sstops.clone())
        });
        if sc.as_ref().is_none_or(|s| s.reg.is_empty()) {
            return 0;
        }
        Some(sc)
    } else {
        None
    };
    let pm = if pre_ms || fwd_ms {
        pliron_cfg::asite!("lf::pmroots", || pmroots(func, ps, &stop, &bnd, pf))
    } else {
        VMap::default()
    };
    let (pbnd, ppm): (&VMap<u64>, &VMap<(Root, i64)>) = if pre_ms {
        (&bnd, &pm)
    } else {
        (&VMap::default(), &VMap::default())
    };
    let (fbnd, fpm) = if fwd_ms {
        (&bnd, &pm)
    } else {
        (&VMap::default(), &VMap::default())
    };
    // `PLIRON_ESC_TRAP=1`: escapes in dead-end trap blocks don't stop
    // forwarding. num-bigint-dig's `montgomery` formats `&x, &y, &m` in an
    // `assert!` message, so rustc keeps each in a slot and every use
    // reloads it; the slots escape only into the panic's arguments.
    let trap_benign = pliron_cfg::env_is("PLIRON_ESC_TRAP", "1");
    let loadadd = pliron_cfg::env_is("PLIRON_LOADFWD_LOADADD", "1");
    let ((iso, _escapes, ncc), dyn_owner) = pliron_cfg::asite!("lf::iso", || {
        isolated_escapes_with_dyn(func, noalias, ps, nocap, scoped_na, trap_benign, loadadd)
    });
    let (iso, ncc) = (RootSet::with_dyn_owner(iso, dyn_owner), RootSet::new(ncc));
    // `PLIRON_LOADFWD_SLOTPROV=1`: consult `slotprov` for stack slots
    // whose only non-benign uses are dynamic-offset `load`/`store`s
    // (e.g. a vector scratch slot shared with a dynamic-index tail loop).
    let slotprov: Option<crate::slotprov::SlotProv> =
        if crate::env_is("PLIRON_LOADFWD_SLOTPROV", "1")
            && _escapes.keys().any(|r| matches!(r, Root::S(_)))
        {
            match &uses {
                Some(u) => crate::slotprov::compute(func, u),
                None => crate::slotprov::compute_lite(func)
                    .unwrap_or_else(|| crate::slotprov::compute(func, &crate::uses::Uses::new(func))),
            }
        } else {
            None
        };
    if let Some(f) = crate::env_get("PLIRON_LF_DEBUG") {
        if (f == "dump" && lf_dump()) || func.name.to_string().contains(&f) {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::loadfwd", "lf-debug {}: iso={:?} ncc={:?} escapes={:?} noalias={:?} scoped={:?} deref={:?}", func.name, iso, ncc, _escapes, noalias, scoped_na, deref)
            };
        }
    }
    if prof2 {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::loadfwd", "    lf-setup {:.3}ms", t0.map_or(std::time::Duration::ZERO, |t| t.elapsed()).as_secs_f64() * 1e3)
        };
    }
    let tt = |name: &str, t0: Option<std::time::Instant>| {
        if let (true, Some(t0)) = (prof2, t0) {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::loadfwd", "    lf-{name} {:.3}ms", t0.elapsed().as_secs_f64() * 1e3)
            };
        }
    };
    drop(_g_setup);
    if will_pre {
        let _g_pre = pliron_cfg::asite_guard!("lf::pre");
        let t0 = prof2.then(std::time::Instant::now);
        // `pre` needs the real `iso`: its loc-set dataflow runs `kill`,
        // which retains a loc across a store to a different root only when
        // one side is isolated — an empty set would drop every loc at the
        // first unrelated store.
        if *LOADPRE_DEBUG {
            eprintln!("loadpre {}: iso {:?} ncc {:?} escapes {:?}", func.name, iso, ncc, _escapes.keys().collect::<Vec<_>>());
        }
        // Later rounds see the loads earlier ones inserted: PRE around an
        // inner loop leaves them in its preheader, below the outer header,
        // and only another round carries them around the outer loop
        // (regex's `follow_epsilons` reloaded its `&mut SparseSet`'s
        // fields every outer iteration). `PLIRON_LOADPRE_ROUNDS`, default 1.
        let rounds: usize = crate::env_get("PLIRON_LOADPRE_ROUNDS").and_then(|r| r.parse().ok()).unwrap_or(1);
        for _ in 0..rounds.max(1) {
            let k = pre(
                func,
                ps,
                &stop,
                noalias,
                cfg2.as_ref().unwrap_or(cfg),
                &rpo,
                entry,
                &iso,
                &ncc,
                pbnd,
                ppm,
                deref,
                &has_ldst,
            );
            n += k;
            if k == 0 {
                break;
            }
            let c = cfg2.get_or_insert_with(ControlFlowGraph::new);
            c.compute(func);
            rpo = rpo_of(c);
            has_ldst = ldst_of(func, &rpo, false).0;
        }
        tt("pre", t0);
    }
    let cfg: &ControlFlowGraph = cfg2.as_ref().unwrap_or(cfg);
    let eh = crate::pass_enabled("PLIRON_NOWRITE_EH");
    let mut invs: FxHashSet<Loc> = FxHashSet::default();
    let mut invreg: FxHashMap<Loc, Vec<Region>> = FxHashMap::default();
    let mut out: BlockOut<Avail> = BlockOut::default();
    let input = |out: &BlockOut<Avail>, b: Block| -> Option<Avail> {
        if b == entry {
            return Some(Avail::default());
        }
        let mut acc = None;
        for p in cfg.pred_iter(b) {
            if let Some(o) = out.get(&p.block) {
                if eh && unwind_edge(func, p.inst, b, nw) {
                    meet_iso(&mut acc, o, &iso);
                } else {
                    meet(&mut acc, o);
                }
            }
        }
        acc
    };
    let t0 = prof2.then(std::time::Instant::now);
    let mut iters = 0;
    let _g_fxpt = pliron_cfg::asite_guard!("lf::fxpt");
    // Worklist over RPO order: `meet` only shrinks loc sets (a must
    // analysis), so the unique fixpoint is order-independent and a
    // block needs re-transferring only after one of its inputs
    // actually changed — a per-round full rescan just re-verifies
    // stable blocks. The bail mirrors `MAX_ITERS` rounds: a block
    // whose out changes more than that would have needed one more
    // RPO round than the old loop allowed.
    let mut work: VecDeque<Block> = rpo.iter().copied().collect();
    let mut inq: cranelift_codegen::entity::SecondaryMap<Block, bool> =
        cranelift_codegen::entity::SecondaryMap::new();
    for &b in &rpo {
        inq[b] = true;
    }
    let mut nch: FxHashMap<Block, u32> = FxHashMap::default();
    let mut stable = true;
    // One root-walk memo for the whole fixpoint + scan pair — `ps`/
    // `stop`/`fbnd`/`fpm` are fixed for this phase.
    let nm = NrMemo::default();
    // `PLIRON_SCOPED_NOALIAS`: after `pre`, so the escape scan sees the
    // function the fixpoint runs on.
    let sc = precomputed_sc.take().unwrap_or_else(|| {
        pliron_cfg::asite!("lf::scna", || {
            ScopedNa::build(func, ps, noalias, scoped_na, cfrozen, nocap, entry, sstops)
        })
    });
    if probing && sc.as_ref().is_none_or(|s| s.reg.is_empty()) {
        return 0;
    }
    let vec_fwd = pliron_cfg::env_is("PLIRON_VEC_LOADFWD", "1")
        && LF_VEC.with(|c| c.get())
        && !has_big_endian_store(func);
    while let Some(b) = work.pop_front() {
        inq[b] = false;
        let Some(mut av) = input(&out, b) else {
            continue;
        };
        iters += 1;
        if !(av.is_empty() && !has_ldst[b]) {
            transfer(
                func,
                ps,
                &stop,
                noalias,
                b,
                &mut av,
                None,
                &iso,
                &ncc,
                inv_insts,
                &mut invs,
                breg.get(&b).copied(),
                ofrozen,
                &mut invreg,
                rpar,
                nw,
                nocap,
                wclean,
                fbnd,
                fpm,
                eh,
                &nm,
                sc.as_ref(),
                slotprov.as_ref(),
                vec_fwd,
            );
        }
        if out.get(&b) != Some(&av) {
            out.insert(b, av);
            let c = nch.entry(b).or_default();
            *c += 1;
            if *c > MAX_ITERS as u32 {
                stable = false;
                break;
            }
            for s in cfg.succ_iter(b) {
                if !inq[s] {
                    inq[s] = true;
                    work.push_back(s);
                }
            }
        }
    }
    let stable = stable && work.is_empty();
    drop(_g_fxpt);
    if prof2 {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::loadfwd", "    lf-fxpt {:.3}ms (iters={iters})",
                t0.map_or(std::time::Duration::ZERO, |t| t.elapsed()).as_secs_f64() * 1e3
            )
        };
    }
    if !stable {
        return 0;
    }
    if probing {
        PROBE.with(|c| c.set(Some(sc.as_ref().map_or(0, |s| s.hits.get()))));
        return 0;
    }
    let t0 = prof2.then(std::time::Instant::now);
    let _g_apply = pliron_cfg::asite_guard!("lf::apply");
    let mut fwd: Vec<(Inst, Fwd)> = Vec::new();
    for &b in &rpo {
        // This sweep keeps only the rewrites, and `transfer` makes those,
        // and grows `invs`/`invreg`, only at `Load`/`Store`-format insts:
        // a block with none of them has nothing to give.
        if !func.layout.block_insts(b).any(|i| {
            matches!(func.dfg.insts[i], InstructionData::Load { .. } | InstructionData::Store { .. })
        }) {
            continue;
        }
        if let Some(mut av) = input(&out, b) {
            transfer(
                func,
                ps,
                &stop,
                noalias,
                b,
                &mut av,
                Some(&mut fwd),
                &iso,
                &ncc,
                inv_insts,
                &mut invs,
                breg.get(&b).copied(),
                ofrozen,
                &mut invreg,
                rpar,
                nw,
                nocap,
                wclean,
                fbnd,
                fpm,
                eh,
                &nm,
                sc.as_ref(),
                slotprov.as_ref(),
                vec_fwd,
            );
        }
    }
    tt("apply", t0);
    let fwd_cnt = fwd.len();
    for (i, f) in fwd {
        if matches!(f, Fwd::Remove) {
            // A redundant store: no results, no replacement — just gone.
            func.layout.remove_inst(i);
            continue;
        }
        let r = func.dfg.first_result(i);
        let v = match f {
            Fwd::Remove => unreachable!(),
            Fwd::V(v) => v,
            Fwd::Sel { c, t, e } => {
                let ty = func.dfg.value_type(r);
                let sel = func.dfg.make_inst(InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [c, t, e],
                });
                func.dfg.make_inst_results(sel, ty);
                func.layout.insert_inst(sel, i);
                func.dfg.first_result(sel)
            }
            Fwd::Narrow { v, shift, mty, signed } => {
                let rty = func.dfg.value_type(r);
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                let mut x = v;
                if shift > 0 {
                    x = pos.ins().ushr_imm_s(x, i64::from(shift));
                }
                if pos.func.dfg.value_type(x) != mty {
                    x = pos.ins().ireduce(mty, x);
                }
                if rty != mty {
                    x = if signed { pos.ins().sextend(rty, x) } else { pos.ins().uextend(rty, x) };
                }
                x
            }
            Fwd::Bitcast(v) => {
                let rty = func.dfg.value_type(r);
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                let mf = cranelift_codegen::ir::MemFlagsData::new()
                    .with_endianness(cranelift_codegen::ir::Endianness::Little);
                pos.ins().bitcast(rty, mf, v)
            }
            Fwd::Join(parts) => {
                let rty = func.dfg.value_type(r);
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                let mut acc = pos.ins().uextend(rty, parts[0].0);
                for &(v, sh) in &parts[1..] {
                    let ext = pos.ins().uextend(rty, v);
                    let shifted = pos.ins().ishl_imm_u(ext, i64::from(sh));
                    acc = pos.ins().bor(acc, shifted);
                }
                acc
            }
            Fwd::VecExtract { v, lane, mty, signed } => {
                let rty = func.dfg.value_type(r);
                let vty = func.dfg.value_type(v);
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                let vec = if vty.lane_type() == mty {
                    v
                } else {
                    let canon = vec_canon_type(mty).unwrap();
                    let mf = cranelift_codegen::ir::MemFlagsData::new()
                        .with_endianness(cranelift_codegen::ir::Endianness::Little);
                    pos.ins().bitcast(canon, mf, v)
                };
                let mut x = pos.ins().extractlane(vec, lane);
                if rty != mty {
                    x = if signed {
                        pos.ins().sextend(rty, x)
                    } else {
                        pos.ins().uextend(rty, x)
                    };
                }
                x
            }
            Fwd::VecBuild(plan) => {
                let rty = func.dfg.value_type(r);
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                match plan {
                    VecBuildPlan::Lanes(lanes) => {
                        let vals: Vec<Value> = lanes
                            .into_iter()
                            .map(|src| match src {
                                VecLaneSrc::Scalar(v) => v,
                                VecLaneSrc::SubLane(sv, l) => pos.ins().extractlane(sv, l),
                            })
                            .collect();
                        let l0 = vals[0];
                        let mut acc = pos.ins().splat(rty, l0);
                        for (k, &lv) in vals.iter().enumerate().skip(1) {
                            if lv != l0 {
                                acc = pos.ins().insertlane(acc, lv, k as u8);
                            }
                        }
                        acc
                    }
                    VecBuildPlan::Pair64 { lo, hi, half_ty } => {
                        let pvty = if half_ty == types::F64 {
                            types::F64X2
                        } else {
                            types::I64X2
                        };
                        let mut acc = pos.ins().splat(pvty, lo);
                        if hi != lo {
                            acc = pos.ins().insertlane(acc, hi, 1);
                        }
                        if rty != pvty {
                            let mf = cranelift_codegen::ir::MemFlagsData::new()
                                .with_endianness(cranelift_codegen::ir::Endianness::Little);
                            acc = pos.ins().bitcast(rty, mf, acc);
                        }
                        acc
                    }
                }
            }
            Fwd::Const { bits, mty, signed } => {
                let rty = func.dfg.value_type(r);
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                if mty == types::F32 {
                    pos.ins().f32const(f32::from_bits(bits as u32))
                } else if mty == types::F64 {
                    pos.ins().f64const(f64::from_bits(bits))
                } else if rty == mty {
                    pos.ins().iconst(mty, bits as i64)
                } else if signed {
                    let sh = 64 - mty.bits();
                    let sext = ((bits as i64) << sh) >> sh;
                    pos.ins().iconst(rty, sext)
                } else {
                    pos.ins().iconst(rty, bits as i64)
                }
            }
            Fwd::SrcLoad { op, addr, offset, rty, flags } => {
                let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
                use cranelift_codegen::cursor::Cursor;
                match op {
                    Opcode::Load => pos.ins().load(rty, flags, addr, offset),
                    Opcode::Uload8 => pos.ins().uload8(rty, flags, addr, offset),
                    Opcode::Uload16 => pos.ins().uload16(rty, flags, addr, offset),
                    Opcode::Uload32 => pos.ins().uload32(flags, addr, offset),
                    Opcode::Sload8 => pos.ins().sload8(rty, flags, addr, offset),
                    Opcode::Sload16 => pos.ins().sload16(rty, flags, addr, offset),
                    Opcode::Sload32 => pos.ins().sload32(flags, addr, offset),
                    _ => unreachable!(),
                }
            }
        };
        func.layout.remove_inst(i);
        func.dfg.clear_results(i);
        func.dfg.change_to_alias(r, v);
    }
    n + fwd_cnt
}

/// A location's state inside a block: a known value, or whatever it held on
/// entry (available from every predecessor, possibly as different values).
#[derive(Clone, Copy)]
enum St {
    Local(Value),
    In,
}

struct Pre<'a> {
    cfg: &'a ControlFlowGraph,
    end: BlockOut<FxHashMap<Loc, St>>,
    start: FxHashMap<(Block, Loc), Value>,
    pending: Vec<(Block, Loc)>,
    /// Compensating loads inserted at the end of a predecessor that lacked
    /// the location (partial-availability PRE): `(block, loc, pred)` → the
    /// inserted load's result, used as the edge arg instead of `end_val`.
    inserted: FxHashMap<(Block, Loc, Block), Value>,
    /// `PLIRON_LOADPRE_CARRY`: block-transfer evaluations left for the
    /// region walks (`region_value`/`region_preserves`) this function;
    /// 0 disables them (rustlantis seed 74680 compiled past the fuzz
    /// timeout with unbounded climbs), and a memo keyed by (block, loc,
    /// seed) makes repeated walks over the same region free.
    budget: std::cell::Cell<usize>,
    memo: std::cell::RefCell<FxHashMap<(Block, Loc, Value), Option<Value>>>,
    /// Merges where PRE of a loc already failed: `out` is fixed for the
    /// pass and the other inputs only tighten, so a retry from the next
    /// load of the same loc would redo the same climb for the same answer.
    failed: FxHashSet<(Block, Loc, bool)>,
    /// `PLIRON_LOADPRE_LOOPGUARD=1`: no compensating load on a back edge
    /// for a load outside that back edge's loop (see `edge_pre_inner`).
    loopguard: bool,
    /// `PLIRON_LOADPRE_BACKEDGE_DOM=1`: when inserting a compensating load
    /// on a back edge `p -> b` (`b` dominates `p`), require the original
    /// load's block `lb` to dominate `p` so PRE never adds a load to a
    /// bypass back edge that never executed `lb`.
    backedge_dom: bool,
    /// `PLIRON_LOADPRE_DEPTH=1`: refuse `edge_pre` when any missing
    /// predecessor (or the merge block itself) sits at a deeper natural
    /// loop nesting depth than the load's block (e.g. a post-loop exit
    /// load whose merge has an inner-loop latch as a predecessor).
    depth_guard: bool,
    /// Lazy `LoopAnalysis` for `depth_guard`.
    la: Option<LoopAnalysis>,
    /// The loop of each header the guard asked about (every block on a
    /// cycle through it); `None` past `LOOPGUARD_BLOCKS`.
    loops: FxHashMap<Block, Option<FxHashSet<Block>>>,
}

fn block_loop_depth(la: &LoopAnalysis, b: Block) -> u32 {
    let mut d = 0;
    let mut cur = la.innermost_loop(b);
    while let Some(lp) = cur {
        d += 1;
        cur = la.loop_parent(lp);
    }
    d
}

/// True when `load_i` (`res = load.i{8,16,32,64} [arg + offset]`) feeds a
/// same-block RMW `load + ALU + store` back to the exact same `(arg, offset)`
/// with no intervening memory side effects — which x86-64 lowers to a single
/// memory-operand ALU instruction (`inc`/`add`/`sub`/`and`/`or`/`xor [mem]`).
fn is_x64_rmw_load(
    func: &Function,
    b: Block,
    load_i: Inst,
    arg: Value,
    offset: cranelift_codegen::ir::immediates::Offset32,
) -> bool {
    let res = func.dfg.first_result(load_i);
    let ty = func.dfg.value_type(res);
    if !ty.is_int() || ty.is_vector() || ty.bytes() > 8 {
        return false;
    }
    let arg_r = func.dfg.resolve_aliases(arg);
    let mut alu_inst: Option<(Inst, Value)> = None;
    let mut cur = func.layout.next_inst(load_i);
    let mut steps = 0;
    while let Some(j) = cur {
        if func.layout.inst_block(j) != Some(b) || steps >= 16 {
            break;
        }
        steps += 1;
        let data = &func.dfg.insts[j];
        match *data {
            InstructionData::Store {
                opcode: Opcode::Store,
                args,
                offset: soff,
                ..
            } => {
                if let Some((_, alu_res)) = alu_inst
                    && func.dfg.resolve_aliases(args[0]) == alu_res
                    && func.dfg.resolve_aliases(args[1]) == arg_r
                    && soff == offset
                {
                    return true;
                }
                return false;
            }
            _ => {
                let op = data.opcode();
                if op.can_store() || op.is_call() || op.is_terminator() {
                    return false;
                }
                if alu_inst.is_none()
                    && matches!(
                        op,
                        Opcode::Iadd
                            | Opcode::Isub
                            | Opcode::Band
                            | Opcode::Bor
                            | Opcode::Bxor
                    )
                    && func
                        .dfg
                        .inst_args(j)
                        .iter()
                        .any(|&a| func.dfg.resolve_aliases(a) == res)
                {
                    alu_inst = Some((j, func.dfg.first_result(j)));
                }
            }
        }
        cur = func.layout.next_inst(j);
    }
    false
}

/// Blocks a natural-loop walk for `PLIRON_LOADPRE_LOOPGUARD` may visit; a
/// larger loop counts as not containing the load (no PRE).
const LOOPGUARD_BLOCKS: usize = 1024;

/// The loop of header `h`: `h` plus every block that reaches one of its
/// back edges (`latches`, the preds `h` dominates) without passing `h`.
/// `None` past `LOOPGUARD_BLOCKS`.
fn natural_loop(cfg: &ControlFlowGraph, h: Block, latches: Vec<Block>) -> Option<FxHashSet<Block>> {
    let mut set: FxHashSet<Block> = FxHashSet::default();
    set.insert(h);
    let mut stack = latches;
    while let Some(x) = stack.pop() {
        if !set.insert(x) {
            continue;
        }
        if set.len() > LOOPGUARD_BLOCKS {
            return None;
        }
        stack.extend(cfg.pred_iter(x).map(|p| p.block));
    }
    Some(set)
}

/// Region-walk budget per function (block transfers).
const CARRY_BUDGET: usize = 4000;

fn pred_blocks(cfg: &ControlFlowGraph, b: Block) -> Vec<Block> {
    let mut v: Vec<Block> = cfg.pred_iter(b).map(|p| p.block).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The value `loc` holds on entry to `b`: the single predecessor's value, or
/// a new block param whose args are filled in later. `None` when the pred's
/// end state lacks `loc` — `ins[b]` comes from the `out` fixpoint while
/// `pre.end` comes from the scan, and the two can disagree (MAX_ENTRIES
/// cap, a back-edge pred not yet scanned).
fn start_val(func: &mut Function, pre: &mut Pre, b: Block, loc: Loc) -> Option<Value> {
    if let Some(&v) = pre.start.get(&(b, loc)) {
        return Some(v);
    }
    let preds = pred_blocks(pre.cfg, b);
    let v = if let [p] = preds[..]
        && p != b
    {
        end_val(func, pre, p, loc)?
    } else {
        pre.pending.push((b, loc));
        func.dfg.append_block_param(b, loc.2)
    };
    pre.start.insert((b, loc), v);
    Some(v)
}

fn end_val(func: &mut Function, pre: &mut Pre, b: Block, loc: Loc) -> Option<Value> {
    match pre.end.get(&b)?.get(&loc) {
        Some(&St::Local(v)) => Some(v),
        Some(St::In) => start_val(func, pre, b, loc),
        None => None,
    }
}

fn kill_st(
    st: &mut FxHashMap<Loc, St>,
    r: Root,
    o: i64,
    ty: Type,
    ms: Option<(Root, i64)>,
    alt: Option<(Root, i64)>,
    stop0: Option<&dyn Fn(Value) -> Option<(Root, i64)>>,
    iso: &RootSet,
    ncc: &RootSet,
) {
    let n = i64::from(ty.bytes());
    let plain_pair = (alt.is_some() || stop0.is_some()).then(|| alt.unwrap_or((r, o)));
    // Same retain rule as `kill` (minus the invariant sets `pre` doesn't
    // track): `st` must agree with the `out` availability sets or
    // `end_val`'s `St::In` lookup finds a loc `st` dropped.
    let shel = |x: &Root| iso.contains(x) || ncc.contains(x);
    let has_dyn = !iso.dyn_owner.is_empty();
    st.retain(|&(r2, o2, t2), _| {
        if r == r2 {
            return o2 >= o.saturating_add(n) || o >= o2.saturating_add(i64::from(t2.bytes()));
        }
        if let Some((sr0, so0)) = plain_pair {
            let er_opt = match (r2, stop0) {
                (Root::V(x), Some(f)) => match f(x) {
                    Some((rx, ox)) => ox.checked_add(o2).map(|eo0| (rx, eo0)),
                    None => Some((r2, o2)),
                },
                _ => Some((r2, o2)),
            };
            if let Some((er0, eo0)) = er_opt
                && sr0 == er0
            {
                return disjoint_bytes(so0, n, eo0, i64::from(t2.bytes()));
            }
        }
        match (r, r2) {
            _ if has_dyn && iso.dyn_owner.get(&r2) == Some(&r) => false,
            (Root::S(_), Root::S(_)) => true,
            _ => {
                shel(&r)
                    || shel(&r2)
                    || ms.is_some_and(|(mr, mo)| mr == r2 && mo >= o2.saturating_add(i64::from(t2.bytes())))
            }
        }
    });
}

/// Whether a store footprint `w = (root, offset, type)` may clobber `l` —
/// the complement of `kill_st`'s keep rule. `ms` is the store address's
/// proven `(root, min offset)`, as in `kill`.
pub(crate) fn may_write(w: Loc, ms: Option<(Root, i64)>, l: Loc) -> bool {
    let (r, o, ty) = w;
    let (r2, o2, t2) = l;
    match (r, r2) {
        _ if r == r2 => !(o2 >= o.saturating_add(i64::from(ty.bytes())) || o >= o2.saturating_add(i64::from(t2.bytes()))),
        (Root::S(_), Root::S(_)) => false,
        _ => !ms.is_some_and(|(mr, mo)| mr == r2 && mo >= o2.saturating_add(i64::from(t2.bytes()))),
    }
}

/// `may_write` under `kill_st`'s full keep rule: a store to another root
/// can't reach an isolated or bounded-escape (`ncc`) root's memory, nor
/// can a store to such a root reach anything else. PRE's "clobbered
/// earlier in this block?" check must agree with the availability sets
/// it was computed against, or a store to an unrelated `Vec` header
/// (`v25+152` in regex's `follow_epsilons`) blocks PRE of a `noalias`
/// param's fields.
pub(crate) fn may_write_iso(
    w: Loc,
    ms: Option<(Root, i64)>,
    l: Loc,
    iso: &impl RootMember,
    ncc: &impl RootMember,
) -> bool {
    let shel = |x: &Root| iso.has(x) || ncc.has(x);
    if iso.owns(&l.0, &w.0) {
        return true;
    }
    if w.0 != l.0 && (shel(&w.0) || shel(&l.0)) {
        return false;
    }
    may_write(w, ms, l)
}

/// `PLIRON_LOADFWD_NARROW=0` disables forwarding a narrower or extending
/// load from a wider stored value.
static NARROW: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| !pliron_cfg::env_is("PLIRON_LOADFWD_NARROW", "0"));

/// `PLIRON_LOADFWD_EXTSRC` (default on since 2026-12-26; `=0` disables):
/// record unforwarded `uloadN`/`sloadN` results under their memory width `mty`
/// so later `load.<mty>` / `uloadN` / `sloadN` at the same location reuse them
/// (`ireduce` / `sextend` / exact).
static EXTSRC: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::pass_enabled("PLIRON_LOADFWD_EXTSRC"));

/// `PLIRON_LOADFWD_SRCCOPY` (opt-in): a load covered by `store (load s)`
/// re-reads `s` directly instead of the copied destination — memcpy→load
/// forwarding through a stack round-trip.
static SRCCOPY: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADFWD_SRCCOPY", "1"));

/// `PLIRON_LOADFWD_NARROWFIRST=1` (opt-in): try narrow extraction before
/// the copy-source re-read in the plain-load arm. Narrow-first is strictly
/// better code when both apply (the register halving beats the reload).
/// It is not the default: the win it was built for (brotli's compaction
/// loop, compression x1.028 in the cr4 measurement) turned out to be the
/// copy_src self-copy fix's — with that fix in, srccopy refuses the no-op
/// self-copy and the narrow fallback below fires anyway, so the reorder
/// measures neutral (rust-compression retired instructions x1.0005,
/// 2026-11-28). It also sat on top of the `istore16` PRE miscompile the
/// self-copy session exposed (neonpair `addp16`; fixed in the pre scan —
/// non-call memory writers are not calls) — narrow-first only widened
/// that bug's exposure, it was never the cause. Kept as an opt-in.
static NARROWFIRST: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADFWD_NARROWFIRST", "1"));

/// `PLIRON_LOADPRE_CARRY=1`: loop-carried PRE. At a merge, a missing pred
/// that the merge dominates and that preserves the location all the way
/// from the merge's start carries the new param around (its edge arg is
/// the param itself) instead of needing a compensating load; and when no
/// pred of the merge has the location, the search climbs the dominator
/// tree while every block on the way preserves it. LLVM's GVN load PRE
/// gets the same result through its full availability fixpoint: regex's
/// `next_state` reloaded its `&mut SparseSet`'s five fields per decoded
/// element because the only loads sat in one arm of the loop body, so no
/// pred of the arm's merge had them, while the loop header had them on
/// the arm's back edge and lost them only after the `follow_epsilons` call.
static LOADPRE_CARRY: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADPRE_CARRY", "1"));

/// Every block on a path from `top` to `from` (both inclusive) preserves
/// `loc`, and every path into `from` passes `top` (so `top` dominates it).
fn region_preserves(
    func: &Function,
    cfg: &ControlFlowGraph,
    reach: &cranelift_codegen::entity::SecondaryMap<Block, bool>,
    pre: &Pre,
    top: Block,
    from: Block,
    incl_from: bool,
    loc: Loc,
    preserves: &dyn Fn(&Function, Block, Loc) -> bool,
) -> bool {
    let keeps = |x: Block| -> bool {
        let key = (x, loc, Value::reserved_value());
        if let Some(&r) = pre.memo.borrow().get(&key) {
            return r == Some(Value::reserved_value());
        }
        if pre.budget.get() == 0 {
            return false;
        }
        pre.budget.set(pre.budget.get() - 1);
        let r = preserves(func, x, loc);
        pre.memo.borrow_mut().insert(key, r.then_some(Value::reserved_value()));
        r
    };
    if !keeps(top) {
        return false;
    }
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![from];
    // `from` excluded (`!incl_from`) means only its prefix up to the load
    // is vouched for by the caller. If the region re-enters `from` — a
    // cycle through it back to itself — its tail is on the path too and
    // the whole block must preserve: lol_html's state machine loaded
    // `self.state` in the block whose `try_call_indirect` then wrote it,
    // and the loop edge came straight back to that block.
    let mut reenters_from = false;
    while let Some(x) = stack.pop() {
        if x == top || !seen.insert(x) {
            continue;
        }
        if seen.len() > 256 || !reach[x] || ((incl_from || x != from) && !keeps(x)) {
            return false;
        }
        let ps = pred_blocks(cfg, x);
        if ps.is_empty() {
            return false;
        }
        if ps.contains(&from) {
            reenters_from = true;
        }
        stack.extend(ps);
    }
    !(reenters_from && !incl_from) || keeps(from)
}

/// The value `loc` holds at the end of `p` when it holds `seed` at the
/// start of `top`, following every path inside the region `top` dominates
/// down to `p` (`carry` runs one block's transfer): `None` when a path
/// clobbers it, two paths disagree at a merge, or the region has a cycle.
fn region_value(
    func: &Function,
    cfg: &ControlFlowGraph,
    reach: &cranelift_codegen::entity::SecondaryMap<Block, bool>,
    pre: &Pre,
    top: Block,
    p: Block,
    loc: Loc,
    seed: Value,
    carry0: &dyn Fn(&Function, Block, Loc, Value) -> Option<Value>,
) -> Option<Value> {
    let carry = |f: &Function, x: Block, loc: Loc, v: Value| -> Option<Value> {
        let key = (x, loc, v);
        if let Some(&r) = pre.memo.borrow().get(&key) {
            return r;
        }
        if pre.budget.get() == 0 {
            return None;
        }
        pre.budget.set(pre.budget.get() - 1);
        let r = carry0(f, x, loc, v);
        pre.memo.borrow_mut().insert(key, r);
        r
    };
    let carry = &carry;
    let mut region: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![p];
    while let Some(x) = stack.pop() {
        if x == top || !region.insert(x) {
            continue;
        }
        if region.len() > 256 || !reach[x] {
            return None;
        }
        let ps = pred_blocks(cfg, x);
        if ps.is_empty() {
            return None;
        }
        stack.extend(ps);
    }
    // Forward fixpoint over the region: a block's value goes unknown ->
    // some value -> lost (never one value to another), so it converges;
    // inner cycles that preserve the value pass it through.
    let mut out: FxHashMap<Block, Option<Option<Value>>> = FxHashMap::default();
    out.insert(top, Some(carry(func, top, loc, seed)));
    let mut order: Vec<Block> = region.iter().copied().collect();
    order.sort_unstable();
    for _ in 0..64 {
        let mut changed = false;
        for &x in &order {
            let known: Vec<Option<Value>> =
                pred_blocks(cfg, x).iter().filter_map(|q| out.get(q).copied().flatten()).collect();
            let new = match known.first() {
                None => None,
                Some(&Some(v)) if known.iter().all(|&k| k == Some(v)) => {
                    let o = carry(func, x, loc, v);
                    if o.is_none() && *LOADPRE_DEBUG {
                        eprintln!("    region {top}->{p} {loc:?}: lost in {x}");
                    }
                    Some(o)
                }
                _ => {
                    if *LOADPRE_DEBUG && out.get(&x).copied().unwrap_or(None) != Some(None) {
                        eprintln!("    region {top}->{p} {loc:?}: disagree/lost at {x}: {known:?}");
                    }
                    Some(None)
                }
            };
            if new != out.get(&x).copied().unwrap_or(None) {
                out.insert(x, new);
                changed = true;
            }
        }
        if !changed {
            return out.get(&p).copied().flatten().flatten();
        }
    }
    if *LOADPRE_DEBUG {
        eprintln!("    region {top}->{p} {loc:?}: no fixpoint");
    }
    None
}

/// `PLIRON_LOADPRE_CARRY_LIMIT`: numbers every carried PRE and every climb
/// attempt in this process; `false` once past the limit.
fn carry_app(kind: &str, b: Block, loc: Loc) -> bool {
    // `PLIRON_LOADPRE_CARRY_ONLY=<substr>`: only in matching symbols.
    if let Some(only) = &*CARRY_ONLY
        && !LF_SYM.with(|s| s.borrow().contains(only.as_str()))
    {
        return false;
    }
    let Some(limit) = *CARRY_LIMIT else { return true };
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    LF_SYM.with(|s| eprintln!("carry-app {n} {kind} {} {b} {loc:?}", s.borrow()));
    n <= limit
}

static CARRY_ONLY: pliron_cfg::EnvMemo<Option<String>> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_get("PLIRON_LOADPRE_CARRY_ONLY").map(str::to_string));

static CARRY_LIMIT: pliron_cfg::EnvMemo<Option<u64>> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_get("PLIRON_LOADPRE_CARRY_LIMIT").and_then(|v| v.parse().ok()));

static LOADPRE_DEBUG: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("PLIRON_LOADPRE_DEBUG").is_some());
static LOADPRE_UP: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| !pliron_cfg::env_is("PLIRON_LOADPRE_UP", "0"));

/// Bound on compensating loads `edge_pre` inserts per function.
const MAX_INSERTS: usize = 64;

/// Partial-availability PRE (LLVM GVN's load PRE on the missing edges): a
/// `notrap` load in `b` whose `loc` is available at the end of some but not
/// all predecessors is made fully available by inserting a compensating
/// copy of the load at the end of each missing predecessor, then merging
/// all arms' values through a new block param (the same `start`/`pending`
/// machinery as fully-available locs; `inserted` supplies the edge arg for
/// the preds that got a fresh load).
///
/// Soundness, checked per missing pred `p` before committing: `p`'s
/// terminator must be a plain branch — a `try_call` edge would need the
/// post-call state but anything inserted before it reads pre-call memory
/// — and the load's address operand must dominate it (a pointer computed
/// in `b` can't be reloaded upstream). Callers guarantee nothing in `b`
/// before the load may write `loc`, so the value the load sees equals the
/// memory state at end of every pred. A pred that can also branch elsewhere
/// (a critical edge) would run the load on that other path too, where the
/// address need not be valid — `notrap` only holds where the load was. So
/// such a pred needs a `can_move` (dereferenceable) load: btree's
/// `search_tree_for_bifurcation` loads a `Bound` key through a pointer that
/// is null for `Unbounded`, and the compensating load ran on the
/// `Unbounded` arm of the pred's `br_table` (wasmtime's GC free list
/// segfaulted in `BTreeMap::range`, 2026-10-24).
fn edge_pre(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dom: &mut Option<DominatorTree>,
    out: &BlockOut<Avail>,
    reach: &cranelift_codegen::entity::SecondaryMap<Block, bool>,
    pre: &mut Pre,
    b: Block,
    i: Inst,
    loc: Loc,
    deref: &FxHashMap<Value, (u64, bool)>,
    preserves: Option<&dyn Fn(&Function, Block, Loc) -> bool>,
    carry: Option<&dyn Fn(&Function, Block, Loc, Value) -> Option<Value>>,
    climb: bool,
) -> Option<Value> {
    // Keyed by `climb` too: the merge-only evaluation of a block failing
    // says nothing about a climb that starts from it.
    if pre.failed.contains(&(b, loc, climb)) {
        return None;
    }
    let r = edge_pre_inner(func, cfg, dom, out, reach, pre, b, i, loc, deref, preserves, carry, climb);
    if r.is_none() {
        pre.failed.insert((b, loc, climb));
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn edge_pre_inner(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dom: &mut Option<DominatorTree>,
    out: &BlockOut<Avail>,
    reach: &cranelift_codegen::entity::SecondaryMap<Block, bool>,
    pre: &mut Pre,
    b: Block,
    i: Inst,
    loc: Loc,
    deref: &FxHashMap<Value, (u64, bool)>,
    preserves: Option<&dyn Fn(&Function, Block, Loc) -> bool>,
    carry: Option<&dyn Fn(&Function, Block, Loc, Value) -> Option<Value>>,
    climb: bool,
) -> Option<Value> {
    // `climb`: this is the outermost call for the load, allowed to walk
    // upward (single-pred chain, dominator climb). The calls it makes
    // for the merges it reaches evaluate that merge only: a climb inside
    // a climb multiplied the walk by the depth at every level (rustlantis
    // seed 74680: one `f64` load produced 1.1M climb steps, past the fuzz
    // compile timeout).
    // Inside a dereferenceable parameter's range, by the loc's root and
    // root-relative offset (the load's own address operand may be a copy
    // or a derived pointer the `deref` table doesn't key).
    let in_deref = |loc: Loc| -> bool {
        let size = i64::from(loc.2.bytes());
        match loc.0 {
            Root::V(r) => deref.get(&r).is_some_and(|&(bytes, _)| {
                u64::try_from(loc.1)
                    .ok()
                    .and_then(|o| o.checked_add(size as u64))
                    .is_some_and(|e| e <= bytes)
            }),
            _ => false,
        }
    };
    let mut avail = false;
    let mut missing: Vec<(Block, Inst)> = Vec::new();
    for p in cfg.pred_iter(b) {
        if !reach[p.block] {
            return None;
        }
        if out.get(&p.block).is_some_and(|o| o.contains_key(&loc)) {
            avail = true;
        } else {
            missing.push((p.block, p.inst));
        }
    }
    missing.sort_unstable();
    missing.dedup();
    // Upward (`PLIRON_LOADPRE_UP=0` disables): the load's block has one
    // predecessor and the loc is available at none of its ends, but higher
    // up a merge block has it on some in-edges (a loop header: available
    // on the back edges, not on entry). If every block on the single-pred
    // chain from that merge down to `b` keeps the loc (`preserves`), PRE
    // at the merge and use its value here: it dominates the chain. The
    // merge's compensating loads run on paths that never reach this load,
    // so the load must be speculatable. regex's `follow_epsilons` reloaded
    // its `&mut SparseSet`'s buffer pointer and length every iteration.
    if climb && !avail && missing.len() >= 2 && *LOADPRE_CARRY && *LOADPRE_UP {
        // The load's own block is a merge with the loc on no pred: climb
        // the dominator tree from here (the chain walk below is for the
        // single-pred case).
        let Some(preserves) = preserves else { return None };
        if !in_deref(loc)
            && !func.dfg.insts[i].memflags_data(&func.dfg).is_some_and(|f| f.can_move())
        {
            return None;
        }
        if !carry_app("merge-climb", b, loc) {
            return None;
        }
        let mut m = b;
        for _ in 0..8 {
            if dom.is_none() {
                *dom = Some(DominatorTree::with_function(func, cfg));
            }
            let Some(idom) = dom.as_ref().unwrap().idom(m) else { return None };
            if !reach[idom] || !region_preserves(func, cfg, reach, pre, idom, m, m != b, loc, preserves) {
                if *LOADPRE_DEBUG {
                    eprintln!("edge_pre {b} {i} {loc:?}: merge climb stops at {idom}");
                }
                return None;
            }
            if *LOADPRE_DEBUG {
                eprintln!("edge_pre {b} {i} {loc:?}: merge climb to {idom}");
            }
            m = idom;
            if let Some(v) = edge_pre(func, cfg, dom, out, reach, pre, m, i, loc, deref, Some(preserves), carry, false) {
                return Some(v);
            }
            if cfg.pred_iter(m).any(|p| out.get(&p.block).is_some_and(|o| o.contains_key(&loc))) {
                return None;
            }
        }
        return None;
    }
    if climb && !avail && missing.len() == 1 && *LOADPRE_UP {
        let Some(preserves) = preserves else { return None };
        let off = match func.dfg.insts[i] {
            InstructionData::Load { offset, .. } => i64::from(i32::from(offset)),
            _ => return None,
        };
        let arg0 = func.dfg.resolve_aliases(func.dfg.inst_args(i)[0]);
        let size = i64::from(func.dfg.value_type(func.dfg.first_result(i)).bytes());
        let spec = func.dfg.insts[i].memflags_data(&func.dfg).is_some_and(|f| f.can_move())
            || deref.get(&arg0).is_some_and(|&(bytes, _)| off >= 0 && off + size <= bytes as i64)
            || in_deref(loc);
        if !spec {
            if *LOADPRE_DEBUG {
                eprintln!("edge_pre {b} {i} {loc:?}: upward bail: not speculatable (deref {:?})", deref.get(&arg0));
            }
            return None;
        }
        let mut m = missing[0].0;
        let mut chain: Vec<Block> = Vec::new();
        loop {
            if m == b || chain.contains(&m) || !reach[m] || !preserves(func, m, loc) {
                if *LOADPRE_DEBUG {
                    eprintln!(
                        "edge_pre {b} {i} {loc:?}: upward bail at {m}: self={} seen={} reach={} preserves={}",
                        m == b,
                        chain.contains(&m),
                        reach[m],
                        preserves(func, m, loc)
                    );
                }
                return None;
            }
            chain.push(m);
            let ps = pred_blocks(cfg, m);
            if ps.len() == 1 {
                m = ps[0];
                continue;
            }
            break;
        }
        if chain.len() > 16 {
            return None;
        }
        if *LOADPRE_DEBUG {
            eprintln!("edge_pre {b} {i} {loc:?}: upward to {m} via {chain:?}");
        }
        if !*LOADPRE_CARRY {
            return edge_pre(func, cfg, dom, out, reach, pre, m, i, loc, deref, None, None, false);
        }
        if !carry_app("chain-climb", b, loc) {
            return edge_pre(func, cfg, dom, out, reach, pre, m, i, loc, deref, None, None, false);
        }
        // Climb while the merge has the loc on no pred: each step needs
        // every block between the dominator and the merge to preserve it.
        let mut m = m;
        for _ in 0..8 {
            if let Some(v) = edge_pre(func, cfg, dom, out, reach, pre, m, i, loc, deref, Some(preserves), carry, false) {
                return Some(v);
            }
            if cfg.pred_iter(m).any(|p| out.get(&p.block).is_some_and(|o| o.contains_key(&loc))) {
                return None;
            }
            if dom.is_none() {
                *dom = Some(DominatorTree::with_function(func, cfg));
            }
            let Some(idom) = dom.as_ref().unwrap().idom(m) else { return None };
            if !reach[idom] || !region_preserves(func, cfg, reach, pre, idom, m, true, loc, preserves) {
                if *LOADPRE_DEBUG {
                    eprintln!("edge_pre {b} {i} {loc:?}: climb stops at {idom}");
                }
                return None;
            }
            if *LOADPRE_DEBUG {
                eprintln!("edge_pre {b} {i} {loc:?}: climb to {idom}");
            }
            m = idom;
        }
        return None;
    }
    if *LOADPRE_DEBUG {
        eprintln!("edge_pre {b} {i} {loc:?}: avail={avail} missing={}", missing.len());
    }
    // `missing` empty is the fully-available case (`st` would have hit);
    // `avail` false is plain hoisting, not redundancy elimination.
    if !avail || missing.is_empty() {
        return None;
    }
    // Already PRE'd here for an earlier load of the same loc: reuse the
    // param instead of inserting a second set of compensating loads.
    if let Some(&v) = pre.start.get(&(b, loc))
        && missing.iter().all(|&(p, _)| pre.inserted.contains_key(&(b, loc, p)))
    {
        return Some(v);
    }
    // Loop-carried preds (`PLIRON_LOADPRE_CARRY`): dominated by `b`, with
    // the loc's value known at their end given the new param at `b`'s
    // start — the param itself (reserved marker) or a value stored on
    // the way. A self back-edge among the non-carried missing would read
    // memory past the load itself.
    let carried: Vec<Option<Value>> = missing
        .iter()
        .map(|&(p, _)| {
            if !*LOADPRE_CARRY {
                return None;
            }
            let c = carry?;
            region_value(func, cfg, reach, pre, b, p, loc, Value::reserved_value(), c)
        })
        .collect();
    if missing.iter().zip(&carried).any(|(&(p, _), c)| p == b && c.is_none()) {
        return None;
    }
    // `PLIRON_LOADPRE_CARRY_LIMIT=N`: only the first N loop-carried PREs
    // of this process apply (a bisect knob of its own: `PLIRON_OPT_BISECT`
    // counts every gate in every crate, and a limit that cuts other
    // passes short breaks the build before it reaches these). Each
    // application prints `carry-app <n> <symbol>` to stderr when the
    // limit is set.
    if carried.iter().any(|c| c.is_some()) && !carry_app("carried", b, loc) {
        return None;
    }
    let real = carried.iter().filter(|c| c.is_none()).count();
    if real == 0 {
        // Nothing to insert: the loc would be fully available only if
        // every missing pred were carried, which `out` already rejects.
        return None;
    }
    // `PLIRON_LOADPRE_MAXMISS=<N>` (default `2` in `DEFAULT_VALUES`; `=0`
    // disables the cap): skip `edge_pre` when it would insert more than `N`
    // compensating loads to serve one load.
    static MAXMISS: pliron_cfg::EnvMemo<Option<usize>> = pliron_cfg::EnvMemo::new(|| {
        pliron_cfg::env_get("PLIRON_LOADPRE_MAXMISS")
            .and_then(|v| v.parse().ok())
            .filter(|&n| n > 0)
    });
    if let Some(m) = *MAXMISS
        && real > m
    {
        return None;
    }
    if pre.inserted.len() + real > MAX_INSERTS {
        if *LOADPRE_DEBUG {
            eprintln!("  bail: MAX_INSERTS ({})", pre.inserted.len());
        }
        return None;
    }
    let InstructionData::Load {
        arg, flags, offset, ..
    } = func.dfg.insts[i]
    else {
        return None;
    };
    let arg = func.dfg.resolve_aliases(arg);
    // Speculatable: `can_move`, or inside a dereferenceable parameter's
    // range (`deref`, from rustc's `dereferenceable`: a reference stays
    // valid for the whole call). regex's `follow_epsilons` reloaded its
    // `&mut SparseSet`'s buffer pointer and length at an inner-loop header
    // with ten critical in-edges.
    let in_deref_arg = || {
        let off = match func.dfg.insts[i] {
            InstructionData::Load { offset, .. } => i64::from(i32::from(offset)),
            _ => return false,
        };
        let size = i64::from(func.dfg.value_type(func.dfg.first_result(i)).bytes());
        deref.get(&arg).is_some_and(|&(bytes, _)| off >= 0 && off + size <= bytes as i64)
    };
    let speculatable = func.dfg.insts[i].memflags_data(&func.dfg).is_some_and(|f| f.can_move())
        || in_deref_arg()
        || in_deref(loc);
    // `PLIRON_LOADPRE_LOOPGUARD=1`: a compensating load on a back edge of
    // `b` runs once per trip of that loop. That pays only when the load it
    // serves is in the loop too; for a load behind the loop's exit (the
    // upward climb reaches the header from there) it trades one load after
    // the loop for one per trip. `sortw`: `v.sort_unstable()` after
    // `v.reverse()` reloaded `Vec`'s pointer and length on every swap, and
    // the two loop-carried values kept loopvec off the loop. LLVM's GVN
    // refuses a PRE insertion into a block hotter than the load's.
    if pre.depth_guard {
        if let Some(lb) = func.layout.inst_block(i) {
            if dom.is_none() {
                *dom = Some(DominatorTree::with_function(func, cfg));
            }
            let la = pre.la.get_or_insert_with(|| {
                let mut la = LoopAnalysis::new();
                la.compute(func, cfg, dom.as_ref().unwrap());
                la
            });
            let lb_d = block_loop_depth(la, lb);
            if block_loop_depth(la, b) > lb_d
                || missing.iter().any(|&(p, _)| block_loop_depth(la, p) > lb_d)
            {
                if *LOADPRE_DEBUG {
                    eprintln!("  bail: depth_guard {b} (load in {lb} depth {lb_d})");
                }
                return None;
            }
        }
    }
    if pre.loopguard || pre.backedge_dom {
        let lb = func.layout.inst_block(i);
        for (&(p, _), c) in missing.iter().zip(&carried) {
            if c.is_some() {
                continue;
            }
            if dom.is_none() {
                *dom = Some(DominatorTree::with_function(func, cfg));
            }
            let d = dom.as_ref().unwrap();
            if !d.block_dominates(b, p) {
                continue;
            }
            if pre.backedge_dom
                && !*LOADPRE_CARRY
                && !lb.is_some_and(|lb| d.block_dominates(lb, p))
            {
                if *LOADPRE_DEBUG {
                    eprintln!("  bail: back edge {p} -> {b} not dominated by load block {lb:?}");
                }
                return None;
            }
            if !pre.loopguard {
                continue;
            }
            let inside = lb.is_some_and(|lb| {
                pre.loops
                    .entry(b)
                    .or_insert_with(|| {
                        let latches = cfg.pred_iter(b).map(|q| q.block).filter(|&q| d.block_dominates(b, q)).collect();
                        natural_loop(cfg, b, latches)
                    })
                    .as_ref()
                    .is_some_and(|l| l.contains(&lb))
            });
            if !inside {
                if *LOADPRE_DEBUG {
                    eprintln!("  bail: back edge {p} -> {b}, load outside its loop");
                }
                return None;
            }
        }
    }
    for (&(p, pinst), c) in missing.iter().zip(&carried) {
        if c.is_some() {
            continue;
        }
        if func.layout.last_inst(p) != Some(pinst)
            || !matches!(
                func.dfg.insts[pinst].opcode(),
                Opcode::Jump | Opcode::Brif | Opcode::BrTable
            )
        {
            if *LOADPRE_DEBUG {
                eprintln!("  bail: {p} terminator {:?}", func.dfg.insts[pinst].opcode());
            }
            return None;
        }
        let only_b = func.dfg.insts[pinst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .all(|c| c.block(&func.dfg.value_lists) == b);
        if !only_b && !speculatable {
            if *LOADPRE_DEBUG {
                eprintln!("  bail: {p} not only-b and not speculatable");
            }
            return None;
        }
        if dom.is_none() {
            *dom = Some(DominatorTree::with_function(func, cfg));
        }
        let dominates = |v: Value| match func.dfg.value_def(v) {
            ValueDef::Result(di, _) => dom.as_ref().unwrap().try_dominates(di, pinst, &func.layout),
            ValueDef::Param(db, _) => dom.as_ref().unwrap().try_dominates(db, pinst, &func.layout),
            _ => false,
        };
        // The address may be `base + k` computed inside the loop: rebuild
        // it from a dominating `base` in the inserted load's offset.
        let ok = dominates(arg) || {
            let (base, k) = peel_const(func, arg);
            dominates(base) && i32::try_from(k + i64::from(i32::from(offset))).is_ok()
        };
        if !ok {
            if *LOADPRE_DEBUG {
                eprintln!("  bail: address doesn't dominate {p}");
            }
            return None;
        }
    }
    let v = match pre.start.get(&(b, loc)) {
        Some(&v) => v,
        None => {
            pre.pending.push((b, loc));
            let v = func.dfg.append_block_param(b, loc.2);
            pre.start.insert((b, loc), v);
            v
        }
    };
    for (&(p, pinst), c) in missing.iter().zip(&carried) {
        if let Some(cv) = *c {
            let cv = if cv == Value::reserved_value() { v } else { cv };
            if *LOADPRE_DEBUG {
                eprintln!("  carried: {p} -> {cv}");
            }
            pre.inserted.insert((b, loc, p), cv);
            continue;
        }
        let d = dom.as_ref().unwrap();
        let dom_arg = match func.dfg.value_def(arg) {
            ValueDef::Result(di, _) => d.try_dominates(di, pinst, &func.layout),
            ValueDef::Param(db, _) => d.try_dominates(db, pinst, &func.layout),
            _ => false,
        };
        let (arg, offset) = if dom_arg {
            (arg, offset)
        } else {
            let (base, k) = peel_const(func, arg);
            (base, cranelift_codegen::ir::immediates::Offset32::new(i32::try_from(k + i64::from(i32::from(offset))).unwrap()))
        };
        let li = func.dfg.make_inst(InstructionData::Load {
            opcode: Opcode::Load,
            arg,
            flags,
            offset,
        });
        func.dfg.make_inst_results(li, loc.2);
        func.layout.insert_inst(li, pinst);
        pre.inserted.insert((b, loc, p), func.dfg.first_result(li));
    }
    Some(v)
}

/// `v` as `base + k` through `iadd` by constants (either operand order).
fn peel_const(func: &Function, v: Value) -> (Value, i64) {
    let (mut v, mut k) = (func.dfg.resolve_aliases(v), 0i64);
    for _ in 0..8 {
        let Some(i) = func.dfg.value_def(v).inst() else { break };
        let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[i] else { break };
        let c = |x: Value| match func.dfg.value_def(func.dfg.resolve_aliases(x)).inst().map(|j| &func.dfg.insts[j]) {
            Some(InstructionData::UnaryImm { opcode: Opcode::Iconst, imm }) => Some(imm.bits()),
            _ => None,
        };
        match (c(args[0]), c(args[1])) {
            (_, Some(n)) => {
                k = k.wrapping_add(n);
                v = func.dfg.resolve_aliases(args[0]);
            }
            (Some(n), _) => {
                k = k.wrapping_add(n);
                v = func.dfg.resolve_aliases(args[1]);
            }
            _ => break,
        }
    }
    (v, k)
}

/// Load forwarding with PRE at joins (LLVM GVN's load PRE / LICM scalar
/// promotion for loop-carried fields): a location available from every
/// predecessor, even as different values, becomes a block param. The key
/// sets follow `transfer` exactly, so every needed end value exists.
fn pre(
    func: &mut Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    na0: &FxHashSet<Value>,
    cfg: &ControlFlowGraph,
    rpo: &[Block],
    entry: Block,
    iso: &RootSet,
    ncc: &RootSet,
    bnd: &VMap<u64>,
    pm: &VMap<(Root, i64)>,
    deref: &FxHashMap<Value, (u64, bool)>,
    has_ldst: &cranelift_codegen::entity::SecondaryMap<Block, bool>,
) -> usize {
    let nw: &FxHashMap<FuncRef, bool> = &FxHashMap::default();
    let nocap: &FxHashMap<(Inst, u32), u64> = &FxHashMap::default();
    let wclean: &FxHashSet<(Inst, u32)> = &FxHashSet::default();
    let eh = false;
    let has_stops = na.len() > na0.len();
    let mut reach: cranelift_codegen::entity::SecondaryMap<Block, bool> =
        cranelift_codegen::entity::SecondaryMap::new();
    for &b in rpo {
        reach[b] = true;
    }
    let mut out: BlockOut<Avail> = BlockOut::default();
    let input = |out: &BlockOut<Avail>, b: Block| -> Option<Avail> {
        if b == entry || cfg.pred_iter(b).any(|p| !reach[p.block]) {
            return Some(Avail::default());
        }
        // Seed from the smallest pred set: the intersection can't
        // outgrow it, so a 16k-pred merge pays O(min) per pred instead
        // of O(first-set × preds).
        let mut min: Option<&Avail> = None;
        for p in cfg.pred_iter(b) {
            if let Some(o) = out.get(&p.block)
                && min.is_none_or(|m| o.len() < m.len())
            {
                min = Some(o);
            }
        }
        let m = min?;
        if m.is_empty() {
            return Some(Avail::default());
        }
        let mut acc = m.clone();
        for p in cfg.pred_iter(b) {
            if acc.is_empty() {
                break;
            }
            if let Some(o) = out.get(&p.block)
                && !std::ptr::eq(o, m)
            {
                acc.retain(|k, _| o.contains_key(k));
            }
        }
        Some(acc)
    };
    // Same worklist shape as the forwarding fixpoint above: the key-set
    // meet only shrinks, so re-transferring is needed only when an
    // input changed. Per-block change cap mirrors `MAX_ITERS` rounds.
    // Keep `out` as `Avail` (values pinned to `reserved_value()`) to
    // avoid converting `FxHashSet<Loc> -> Avail -> FxHashSet<Loc>` on
    // every block transfer.
    let mut work: VecDeque<Block> = rpo.iter().copied().collect();
    let mut inq: cranelift_codegen::entity::SecondaryMap<Block, bool> =
        cranelift_codegen::entity::SecondaryMap::new();
    for &b in rpo {
        inq[b] = true;
    }
    let empty_set: FxHashSet<Inst> = FxHashSet::default();
    let empty_map: FxHashMap<Value, Vec<(u64, Region)>> = FxHashMap::default();
    let empty_col: pliron::cols::ColMap<Region, Region> = pliron::cols::ColMap::default();
    let invs_sc = std::cell::RefCell::new(FxHashSet::default());
    let invreg_sc = std::cell::RefCell::new(FxHashMap::default());
    let mut nch: FxHashMap<Block, u32> = FxHashMap::default();
    let mut stable = true;
    // One root-walk memo for this whole fixpoint + the apply scan —
    // `ps`/`na`/`na0`/`bnd`/`pm` are fixed for the phase.
    let nm = NrMemo::default();
    while let Some(b) = work.pop_front() {
        inq[b] = false;
        let Some(mut av) = input(&out, b) else {
            continue;
        };
        if !(av.is_empty() && !has_ldst[b]) {
            let mut invs = invs_sc.borrow_mut();
            if !invs.is_empty() {
                invs.clear();
            }
            let mut invreg = invreg_sc.borrow_mut();
            if !invreg.is_empty() {
                invreg.clear();
            }
            transfer(
                func,
                ps,
                na,
                na0,
                b,
                &mut av,
                None,
                iso,
                ncc,
                // `out` must agree with the `st` scan below, which tracks
                // no invariant immunity — pass empty sets so `transfer`
                // marks and retains nothing extra here. `iso` is real:
                // `kill` needs it to keep locs disjoint from the store's
                // root, or every unrelated store empties the set.
                &empty_set,
                &mut invs,
                None,
                &empty_map,
                &mut invreg,
                &empty_col,
                nw,
                nocap,
                wclean,
                bnd,
                pm,
                eh,
                &nm,
                None,
                None,
                false,
            );
            drop(invs);
            drop(invreg);
        }
        let same = out.get(&b).is_some_and(|prev| {
            prev.len() == av.len() && prev.keys().all(|k| av.contains_key(k))
        });
        if !same {
            for v in av.values_mut() {
                *v = Value::reserved_value();
            }
            out.insert(b, av);
            let c = nch.entry(b).or_default();
            *c += 1;
            if *c > MAX_ITERS as u32 {
                stable = false;
                break;
            }
            for s in cfg.succ_iter(b) {
                if !inq[s] {
                    inq[s] = true;
                    work.push_back(s);
                }
            }
        }
    }
    static LOOPGUARD: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADPRE_LOOPGUARD", "1"));
    static BACKEDGE_DOM: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADPRE_BACKEDGE_DOM", "1"));
    static DEPTH_GUARD: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADPRE_DEPTH", "1"));
    static X64_NORMW: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LOADPRE_X64_NORMW", "1"));
    let mut pre = Pre {
        cfg,
        end: BlockOut::default(),
        start: FxHashMap::default(),
        pending: Vec::new(),
        inserted: FxHashMap::default(),
        budget: std::cell::Cell::new(CARRY_BUDGET),
        memo: std::cell::RefCell::new(FxHashMap::default()),
        failed: FxHashSet::default(),
        loopguard: *LOOPGUARD,
        backedge_dom: *BACKEDGE_DOM,
        depth_guard: *DEPTH_GUARD,
        la: None,
        loops: FxHashMap::default(),
    };
    let x64_normw = LF_X64.with(|c| c.get()) && *X64_NORMW;
    let mut dom: Option<DominatorTree> = None;
    let mut fwd: Vec<(Inst, Value)> = Vec::new();
    // `PLIRON_LOADPRE_EXT`: `uloadN`/`sloadN` hits, rewritten to an
    // extension of the available narrow value (`signed`).
    let mut fwd_ext: Vec<(Inst, Value, bool)> = Vec::new();
    let ext_pre = *LOADPRE_EXT >= 1;
    let ext_edge = *LOADPRE_EXT >= 2;
    // Would block `x` keep `loc` if it were available at its start (the
    // same transfer as the `out` fixpoint)? For `edge_pre`'s upward walk.
    // The entry value must survive, not just the key: a block that
    // overwrites `loc` and then reloads it ends with `loc` available under
    // a new value, and PRE would hand the chain the stale entry value
    // (fuzz seed 27992: block27 stored to `v6` and reloaded it; the
    // `out` fixpoint had dropped the reload at `MAX_ENTRIES`, so PRE
    // went upward through block27).
    // Scratch reused across `carry` and `preserves` checks (non-reentrant:
    // `transfer` never invokes either closure).
    let av_sc = std::cell::RefCell::new(Avail::default());
    let carry = |f: &Function, x: Block, loc: Loc, seed: Value| -> Option<Value> {
        let mut av = av_sc.borrow_mut();
        av.clear();
        av.insert(loc, seed);
        transfer(
            f,
            ps,
            na,
            na0,
            x,
            &mut av,
            None,
            iso,
            ncc,
            &empty_set,
            &mut invs_sc.borrow_mut(),
            None,
            &empty_map,
            &mut invreg_sc.borrow_mut(),
            &empty_col,
            nw,
            nocap,
            wclean,
            bnd,
            pm,
            eh,
            &nm,
            None,
            None,
            false,
        );
        av.get(&loc)
            .copied()
            .filter(|&v| v == seed || f.dfg.value_type(v) == loc.2)
    };
    let preserves = |f: &Function, x: Block, loc: Loc| -> bool {
        let mut av = av_sc.borrow_mut();
        av.clear();
        av.insert(loc, Value::reserved_value());
        transfer(
            f,
            ps,
            na,
            na0,
            x,
            &mut av,
            None,
            iso,
            ncc,
            &empty_set,
            &mut invs_sc.borrow_mut(),
            None,
            &empty_map,
            &mut invreg_sc.borrow_mut(),
            &empty_col,
            nw,
            nocap,
            wclean,
            bnd,
            pm,
            eh,
            &nm,
            None,
            None,
            false,
        );
        av.get(&loc) == Some(&Value::reserved_value())
    };
    // `nm` covers the apply scan too — `func` mutates only through
    // `edge_pre`'s add-only inserts and the `fwd` rewrites below.
    let mut insts_buf: Vec<Inst> = Vec::new();
    for &b in rpo {
        // The block-entry key set, met here rather than up front: `out`,
        // `cfg` and `reach` are fixed for the scan (edge_pre only inserts
        // instructions), and `st` is only ever filtered or probed, never
        // walked in order.
        let mut st: FxHashMap<Loc, St> = match input(&out, b) {
            Some(m) => m.into_keys().map(|l| (l, St::In)).collect(),
            None => FxHashMap::default(),
        };
        // May-write footprints since block start plus a cleared-state flag,
        // so a load miss can tell "never tracked — it still reads
        // block-start memory" from "clobbered on the way" (edge PRE would
        // then feed it the stale end-of-pred value).
        let mut writes: Vec<(Loc, Option<(Root, i64)>)> = Vec::new();
        let mut clobbered = false;
        // Snapshot: `edge_pre` may insert instructions while this walks.
        insts_buf.clear();
        insts_buf.extend(func.layout.block_insts(b));
        for &i in &insts_buf {
            let op = func.dfg.insts[i].opcode();
            match func.dfg.insts[i] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    offset,
                    ..
                } if notrap(func, i) => {
                    let res = func.dfg.first_result(i);
                    let ty = func.dfg.value_type(res);
                    let (r, o) = nm.pair(func, ps, na, arg).1;
                    let loc = (r, o.wrapping_add(i64::from(i32::from(offset))), ty);
                    if let Some(&s) = st.get(&loc) {
                        // `St::In` with no materializable entry value
                        // (scan/fixpoint divergence) — keep the load.
                        let v = match s {
                            St::Local(v) => Some(v),
                            St::In => start_val(func, &mut pre, b, loc),
                        };
                        match v {
                            Some(v) => {
                                fwd.push((i, v));
                                st.insert(loc, St::Local(v));
                            }
                            None => {
                                st.insert(loc, St::Local(res));
                            }
                        }
                    } else if !clobbered
                        && !(x64_normw && is_x64_rmw_load(func, b, i, arg, offset))
                        && writes.iter().all(|&(w, ms)| !may_write_iso(w, ms, loc, iso, ncc))
                        && let Some(v) =
                            edge_pre(func, cfg, &mut dom, &out, &reach, &mut pre, b, i, loc, deref, Some(&preserves), Some(&carry), true)
                    {
                        fwd.push((i, v));
                        st.insert(loc, St::Local(v));
                    } else if st.len() < MAX_ENTRIES {
                        st.insert(loc, St::Local(res));
                    }
                }
                // `PLIRON_LOADPRE_EXT=1`: an extending load of a location
                // whose narrow value is known here (a block-entry value or
                // one this block made) is that value extended. fdeflate's
                // `write_bits` reads `self.nbits` as `load.i8` for the add
                // and as `uload8.i64` for `bits << self.nbits`: PRE gave the
                // first a loop-header parameter and left the second a load
                // every trip. A miss records nothing (the result is not
                // the location's type).
                InstructionData::Load { opcode: lop, arg, offset, .. }
                    if ext_pre
                        && notrap(func, i)
                        && matches!(
                            lop,
                            Opcode::Uload8
                                | Opcode::Uload16
                                | Opcode::Uload32
                                | Opcode::Sload8
                                | Opcode::Sload16
                                | Opcode::Sload32
                        ) =>
                {
                    let mty = match lop {
                        Opcode::Uload8 | Opcode::Sload8 => types::I8,
                        Opcode::Uload16 | Opcode::Sload16 => types::I16,
                        _ => types::I32,
                    };
                    let signed = matches!(lop, Opcode::Sload8 | Opcode::Sload16 | Opcode::Sload32);
                    let (r, o) = nm.pair(func, ps, na, arg).1;
                    let loc = (r, o.wrapping_add(i64::from(i32::from(offset))), mty);
                    let v = if let Some(&s) = st.get(&loc) {
                        match s {
                            St::Local(v) => Some(v),
                            St::In => start_val(func, &mut pre, b, loc),
                        }
                    } else if ext_edge
                        && !clobbered
                        && writes.iter().all(|&(w, ms)| !may_write_iso(w, ms, loc, iso, ncc))
                        && pliron_cfg::bisect("loadpre-ext-edge")
                    {
                        // `=2`: `edge_pre`, whose compensating loads are plain
                        // `load.<loc type>` from this load's address. Mixed:
                        // the narrow parameter is not known zero-extended,
                        // and once the egraph narrows a compare of its
                        // `uextend` each compare extends it again.
                        edge_pre(func, cfg, &mut dom, &out, &reach, &mut pre, b, i, loc, deref, Some(&preserves), Some(&carry), true)
                    } else {
                        None
                    };
                    if let Some(v) = v
                        && pliron_cfg::bisect("loadpre-ext")
                    {
                        fwd_ext.push((i, v, signed));
                        st.insert(loc, St::Local(v));
                    }
                }
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    offset,
                    ..
                } if notrap(func, i) => {
                    let val = func.dfg.resolve_aliases(args[0]);
                    let ty = func.dfg.value_type(val);
                    let (r, o) = nm.pair(func, ps, na, args[1]).1;
                    let o = o.wrapping_add(i64::from(i32::from(offset)));
                    let ms_of = |rv: Value, off: i64| {
                        let (mr, mo) = nm.rm(func, ps, na, bnd, rv);
                        let (mr, mo) = match mr {
                            Root::V(q) => match pm.get(&q) {
                                Some(&(qr, qo)) => (qr, mo.wrapping_add(qo)),
                                None => (mr, mo),
                            },
                            _ => (mr, mo),
                        };
                        match mo.wrapping_add(off) {
                            mo if mo != 0 => Some((mr, mo)),
                            _ => None,
                        }
                    };
                    let ms = match r {
                        Root::V(rv) => ms_of(rv, o),
                        _ => None,
                    };
                    let (r0_base, o0_base) = nm.n0(func, ps, na0, args[1]);
                    let o0_checked = o0_base.checked_add(i64::from(i32::from(offset)));
                    let (r0, o0) = (r0_base, o0_base.wrapping_add(i64::from(i32::from(offset))));
                    let stop_alt = has_stops && *STOPALT;
                    let stop0 = |x: Value| {
                        (has_stops && na.contains(&x) && !na0.contains(&x))
                            .then(|| nm.n0(func, ps, na0, x))
                    };
                    let alt = (stop_alt && (r0 != r || o0 != o))
                        .then_some(o0_checked.map(|oc| (r0, oc)))
                        .flatten();
                    let stop0_opt: Option<&dyn Fn(Value) -> Option<(Root, i64)>> =
                        stop_alt.then_some(&stop0);
                    kill_st(&mut st, r, o, ty, ms, alt, stop0_opt, &iso, ncc);
                    writes.push(((r, o, ty), ms));
                    // `na0` name too — `iso`/`ncc` classify under it,
                    // so a store named only under `na`'s `ofrozen` stop
                    // would dodge its kill set (see `transfer`).
                    if r0 != r || o0 != o {
                        kill_st(&mut st, r0, o0, ty, None, None, stop0_opt, &iso, ncc);
                        writes.push(((r0, o0, ty), None));
                    }
                    // Stop-named locs, as in `transfer` (no immunities
                    // here, matching the empty sets the fixpoint used).
                    if has_stops {
                        kill_stops(&mut st, (r0, o0, ty), &stop0, &iso, ncc, &|_| false, None);
                    }
                    // A store through `select c, pa, pb` may write either
                    // arm's location — kill both, mirroring `transfer` (a
                    // stale `St` here would forward values the store
                    // overwrote).
                    if let Root::V(rv) = r
                        && let ValueDef::Result(si, _) = func.dfg.value_def(rv)
                        && let InstructionData::Ternary {
                            opcode: Opcode::Select,
                            args: sargs,
                        } = func.dfg.insts[si]
                    {
                        for &a in &sargs[1..] {
                            let (ra, oa) = nm.pair(func, ps, na, a).1;
                            let oa = oa.wrapping_add(o);
                            let ms = match ra {
                                Root::V(arv) => ms_of(arv, oa),
                                _ => None,
                            };
                            let (ra0, oa0_base) = nm.n0(func, ps, na0, a);
                            let oa0_checked = oa0_base.checked_add(o);
                            let oa0 = oa0_base.wrapping_add(o);
                            let aalt = (stop_alt && (ra0 != ra || oa0 != oa))
                                .then_some(oa0_checked.map(|oc| (ra0, oc)))
                                .flatten();
                            let al = (ra, oa, ty);
                            kill_st(&mut st, al.0, al.1, al.2, ms, aalt, stop0_opt, &iso, ncc);
                            writes.push((al, ms));
                            if ra0 != ra || oa0 != oa {
                                let a0 = (ra0, oa0, ty);
                                kill_st(&mut st, a0.0, a0.1, a0.2, None, None, stop0_opt, &iso, ncc);
                                writes.push((a0, None));
                            }
                            if has_stops {
                                kill_stops(&mut st, (ra0, oa0, ty), &stop0, &iso, ncc, &|_| false, None);
                            }
                        }
                    }
                    if st.len() < MAX_ENTRIES {
                        st.insert((r, o, ty), St::Local(val));
                    }
                }
                _ if op.is_call()
                    || op.can_store()
                    || op.other_side_effects()
                    || matches!(op, Opcode::AtomicLoad | Opcode::Fence) =>
                {
                    if op.is_call() {
                        // `transfer`'s call arm keeps `iso` roots plus `ncc`
                        // roots the call can't reach — retain the same set
                        // here or `st` disagrees with `out`. Same dual
                        // normalization as `transfer`: the classification
                        // ran under `na0`, so both names must be in `reach`.
                        let mut reach: FxHashSet<Root> = FxHashSet::default();
                        for v in func.dfg.inst_values(i) {
                            reach.insert(nm.pair(func, ps, na, v).1.0);
                            reach.insert(nm.n0(func, ps, na0, v).0);
                        }
                        st.retain(|&(r, _, _), _| {
                            iso.contains(&r) || (ncc.contains(&r) && !reach.contains(&r))
                        });
                    } else {
                        // A non-call memory writer is not a call: it writes
                        // through its own explicit address operand, so the
                        // call argument-reachability reasoning does not
                        // apply. `istore16` of an isolated slot's bytes is
                        // a direct write to that slot — keeping `iso` locs
                        // across it forwarded the zero-init of neonpair's
                        // `addp16` want array past the eight lane stores
                        // that overwrote it. `transfer`'s catch-all wipes
                        // everything here; `st` must agree with `out`.
                        st.clear();
                    }
                    clobbered = true;
                }
                _ => {}
            }
        }
        pre.end.insert(b, st);
    }
    // Feed every new block param one edge arg per predecessor, resolved
    // from `inserted` or the pred's `end` state. Resolve before mutating:
    // the `st` scan above can disagree with the `out` fixpoint on rare
    // shapes (cap-order divergence, lazy `edge_pre` inserts), leaving a loc
    // out of a pred's `end` — poison those pairs (and, transitively, pairs
    // whose arg would be a poisoned param) and roll their params back out
    // rather than violate edge-arg arity.
    let mut resolved: FxHashMap<(Block, Loc), Vec<(Block, Inst, Value)>> = FxHashMap::default();
    let mut dead: FxHashSet<(Block, Loc)> = FxHashSet::default();
    let mut k = 0;
    while k < pre.pending.len() {
        let (b, loc) = pre.pending[k];
        k += 1;
        if resolved.contains_key(&(b, loc)) {
            continue;
        }
        let mut pinsts: Vec<(Block, Inst)> = cfg.pred_iter(b).map(|p| (p.block, p.inst)).collect();
        pinsts.sort_unstable();
        pinsts.dedup();
        let mut args: Vec<(Block, Inst, Value)> = Vec::with_capacity(pinsts.len());
        let mut bad = false;
        for (pb, pinst) in pinsts {
            let v = match pre.inserted.get(&(b, loc, pb)) {
                Some(&v) => Some(v),
                None => match pre.end.get(&pb).and_then(|e| e.get(&loc)) {
                    Some(&St::Local(v)) => Some(v),
                    Some(&St::In) => start_val(func, &mut pre, pb, loc),
                    _ => None,
                },
            };
            match v {
                Some(v) => args.push((pb, pinst, v)),
                None => {
                    bad = true;
                    break;
                }
            }
        }
        if bad {
            dead.insert((b, loc));
        } else {
            resolved.insert((b, loc), args);
        }
    }
    // A pair dies if it failed to resolve or if an arg is a dead pair's
    // param; propagate the latter to fixpoint (dep order is not guaranteed).
    let mut dead_vals: FxHashSet<Value> = FxHashSet::default();
    // Only pending pairs own the param they map to: `start_val` also
    // records single-pred pass-throughs (`(b, loc)` -> the pred's param),
    // and inverting all of `start` let such an alias shadow the owning
    // pair, so a dead pair's param slipped onto an edge unpoisoned
    // (rustlantis seeds 810/1276: "argument v14720 is not attached").
    let param_of: FxHashMap<Value, (Block, Loc)> = pre
        .pending
        .iter()
        .filter_map(|&k| pre.start.get(&k).map(|&v| (v, k)))
        .collect();
    loop {
        let mut grown = false;
        for (k, args) in &resolved {
            if dead.contains(k) {
                continue;
            }
            if args
                .iter()
                .any(|&(_, _, v)| param_of.get(&v).is_some_and(|d| dead.contains(d)))
            {
                dead.insert(*k);
                grown = true;
            }
        }
        if !grown {
            break;
        }
    }
    for &k in &dead {
        if let Some(&v) = pre.start.get(&k) {
            dead_vals.insert(v);
            func.dfg.remove_block_param(v);
        }
    }
    // Params that can only ever hold one value (`PLIRON_LF_TRIVPHI=0`
    // off). Every merge a location is live into gets a param above, so a
    // value loaded once ahead of a loop nest (LICM's hoist of a `&mut`
    // field, read again in the outer body) came out as a web of params
    // through every header and join of the nest, all fed by that one load
    // or by each other. `sameargs2` dissolved the web much later; until
    // then the inner loops carried the extra params, and the passes in
    // between that match loop shapes (`taildup2`, `mergechain`, the late
    // threading) refused them: regex's `Fsm::next_state` kept its varint
    // loop's `select`s (`PLIRON_LICM_INNERPRESS=2`, +1.07M instructions).
    // A live param whose arguments, followed through other new params,
    // reach exactly one other value `V` is `V`: on every path into the
    // block the first non-param argument met going backwards is `V`, so
    // `V` dominates the block.
    let mut trivial: FxHashMap<(Block, Loc), Value> = FxHashMap::default();
    if crate::pass_enabled("PLIRON_LF_TRIVPHI") && !resolved.is_empty() {
        // Leaf lattice per pair: none yet, one value, or many (`None`).
        #[derive(Clone, Copy, PartialEq)]
        enum Leaf {
            Bot,
            One(Value),
            Many,
        }
        let join = |a: Leaf, b: Leaf| match (a, b) {
            (Leaf::Bot, x) | (x, Leaf::Bot) => x,
            (Leaf::One(x), Leaf::One(y)) if x == y => a,
            _ => Leaf::Many,
        };
        let mut leaf: FxHashMap<(Block, Loc), Leaf> = FxHashMap::default();
        let mut users: FxHashMap<(Block, Loc), Vec<(Block, Loc)>> = FxHashMap::default();
        let mut work: Vec<(Block, Loc)> = Vec::new();
        for (k, args) in &resolved {
            if dead.contains(k) {
                continue;
            }
            let own = pre.start.get(k).copied();
            let mut l = Leaf::Bot;
            for &(_, _, v) in args {
                if Some(v) == own {
                    continue;
                }
                match param_of.get(&v) {
                    Some(d) => users.entry(*d).or_default().push(*k),
                    None => l = join(l, Leaf::One(func.dfg.resolve_aliases(v))),
                }
            }
            leaf.insert(*k, l);
            work.push(*k);
        }
        // Each pair's leaf only climbs Bot -> One -> Many: at most two
        // requeues per user edge.
        while let Some(k) = work.pop() {
            let l = leaf[&k];
            if l == Leaf::Bot {
                continue;
            }
            if let Some(us) = users.get(&k) {
                for u in us {
                    let old = leaf[u];
                    let new = join(old, l);
                    if new != old {
                        leaf.insert(*u, new);
                        work.push(*u);
                    }
                }
            }
        }
        for (k, l) in &leaf {
            if let Leaf::One(v) = *l {
                trivial.insert(*k, v);
            }
        }
        for (k, &v) in &trivial {
            let p = pre.start[k];
            func.dfg.remove_block_param(p);
            func.dfg.change_to_alias(p, v);
        }
    }
    // `PLIRON_LF_DEDUPPHI` (default on since 2026-12-27, `=0` off): drop any
    // newly inserted PRE param that is coinductively identical to an existing
    // block param of the same block on every incoming edge (resolving
    // `trivial` and `fwd` aliases). On `ripgrep::PikeVM::search_imp`,
    // `loadfwd2` runs after `webmerge2`/`dupweb` and previously appended 12
    // duplicate `SparseSet::len` params across 8 join and 4 split blocks
    // (`dup-src 88 -> 1`, warm TurboFan ARM64 `mov 939 -> 726`, native x86-64
    // `ripgrep -225,720`, `image -115,704`, `zstd -73,284`).
    let mut dedup: FxHashMap<(Block, Loc), Value> = FxHashMap::default();
    if crate::pass_enabled("PLIRON_LF_DEDUPPHI") && !resolved.is_empty() {
        let mut live_keys: Vec<(Block, Loc)> = Vec::new();
        let mut key_of_param: FxHashMap<Value, (Block, Loc)> = FxHashMap::default();
        let mut live_by_blk: FxHashMap<Block, Vec<(Block, Loc)>> = FxHashMap::default();
        for &k in &pre.pending {
            if dead.contains(&k) || trivial.contains_key(&k) || !resolved.contains_key(&k) {
                continue;
            }
            if key_of_param.contains_key(&pre.start[&k]) {
                continue;
            }
            let p = pre.start[&k];
            key_of_param.insert(p, k);
            live_keys.push(k);
            live_by_blk.entry(k.0).or_default().push(k);
        }
        if !live_keys.is_empty() {
            // Alias table including pending `fwd` replacements (not yet
            // committed to `func.dfg` until after edge args are appended).
            let mut fwd_alias: FxHashMap<Value, Value> = FxHashMap::default();
            for &(i, v) in &fwd {
                if !dead_vals.contains(&v) {
                    fwd_alias.insert(func.dfg.first_result(i), v);
                }
            }
            let canon = |dfg: &cranelift_codegen::ir::DataFlowGraph, mut v: Value| -> Value {
                for _ in 0..32 {
                    let v2 = dfg.resolve_aliases(v);
                    if let Some(&w) = fwd_alias.get(&v2) {
                        if w == v {
                            return v2;
                        }
                        v = w;
                    } else {
                        return v2;
                    }
                }
                dfg.resolve_aliases(v)
            };
            // Pre-collect incoming `BlockCall` args targeting `b` on each
            // `pinst` in `resolved[k]`, plus candidate existing params of `b`.
            let mut cands: FxHashMap<(Block, Loc), Vec<(usize, Value)>> = FxHashMap::default();
            for (&b, ks) in &live_by_blk {
                let ps = func.dfg.block_params(b);
                // Existing params (not created by this `pre()` run) with
                // their original slot index.
                let existing: Vec<(usize, Value)> = ps
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(|(_, q)| !param_of.contains_key(q))
                    .collect();
                if existing.is_empty() || existing.len().saturating_mul(ks.len()) > 1024 {
                    continue;
                }
                for &k in ks {
                    let ty = k.1.2;
                    let cs: Vec<(usize, Value)> = existing
                        .iter()
                        .copied()
                        .filter(|&(_, q)| func.dfg.value_type(q) == ty)
                        .collect();
                    if !cs.is_empty() {
                        cands.insert(k, cs);
                    }
                }
            }
            // Greatest fixpoint: drop any `(k, q_old)` that disagrees on any
            // incoming edge slot targeting `k.0`.
            if !cands.is_empty() {
                let mut converged = false;
                for _ in 0..16 {
                    let mut changed = false;
                    for &k in &live_keys {
                        let Some(cs) = cands.get(&k) else { continue };
                        if cs.is_empty() {
                            continue;
                        }
                        let b = k.0;
                        let args = &resolved[&k];
                        let mut keep: Vec<(usize, Value)> = Vec::with_capacity(cs.len());
                        'cand: for &(ix_old, q_old) in cs {
                            for &(_, pinst, v_new_raw) in args {
                                let v_new = canon(&func.dfg, v_new_raw);
                                let k_new_opt = key_of_param.get(&v_new).copied();
                                let mut saw = false;
                                for bc in func.dfg.insts[pinst].branch_destination(
                                    &func.dfg.jump_tables,
                                    &func.dfg.exception_tables,
                                ) {
                                    if bc.block(&func.dfg.value_lists) != b {
                                        continue;
                                    }
                                    saw = true;
                                    let Some(cranelift_codegen::ir::BlockArg::Value(vo_raw)) =
                                        bc.args(&func.dfg.value_lists).nth(ix_old)
                                    else {
                                        continue 'cand;
                                    };
                                    let v_old = canon(&func.dfg, vo_raw);
                                    if v_new == v_old {
                                        continue;
                                    }
                                    let coind = k_new_opt.is_some_and(|kn| {
                                        cands
                                            .get(&kn)
                                            .is_some_and(|ncs| ncs.iter().any(|&(_, q)| q == v_old))
                                    });
                                    if !coind {
                                        continue 'cand;
                                    }
                                }
                                if !saw {
                                    continue 'cand;
                                }
                            }
                            keep.push((ix_old, q_old));
                        }
                        if keep.len() != cs.len() {
                            cands.insert(k, keep);
                            changed = true;
                        }
                    }
                    if !changed {
                        converged = true;
                        break;
                    }
                }
                if converged {
                    for &k in &live_keys {
                        if let Some(&(_, q_old)) = cands.get(&k).and_then(|v| v.first()) {
                            let p = pre.start[&k];
                            func.dfg.remove_block_param(p);
                            func.dfg.change_to_alias(p, q_old);
                            dedup.insert(k, q_old);
                        }
                    }
                }
            }
        }
    }
    for (b, loc) in pre.pending.iter().copied() {
        // A pair that died during propagation had its param removed — its
        // resolved args (which can be dead pairs' own params, now
        // unattached) must not reach the edges (rustlantis seed 410:
        // dangling `v5971` in a block10 call arg).
        if dead.contains(&(b, loc))
            || trivial.contains_key(&(b, loc))
            || dedup.contains_key(&(b, loc))
        {
            continue;
        }
        let Some(args) = resolved.get(&(b, loc)) else {
            continue;
        };
        for &(pb, pinst, v) in args {
            let _ = pb;
            let dfg = &mut func.dfg;
            for bc in dfg.insts[pinst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            {
                if bc.block(&dfg.value_lists) == b {
                    bc.append_argument(v, &mut dfg.value_lists);
                }
            }
        }
    }
    let mut n = 0;
    for &(i, v) in &fwd {
        if dead_vals.contains(&v) {
            continue;
        }
        let r = func.dfg.first_result(i);
        func.layout.remove_inst(i);
        func.dfg.clear_results(i);
        func.dfg.change_to_alias(r, v);
        n += 1;
    }
    for &(i, v, signed) in &fwd_ext {
        use cranelift_codegen::ir::InstBuilder as _;
        if dead_vals.contains(&v) {
            continue;
        }
        let rty = func.dfg.value_type(func.dfg.first_result(i));
        if signed {
            func.replace(i).sextend(rty, v);
        } else {
            func.replace(i).uextend(rty, v);
        }
        n += 1;
    }
    n
}

/// `PLIRON_LOADPRE_EXT` (`1` by default since 2026-12-25, `=0` off): load
/// PRE also answers `uloadN`/`sloadN` from the narrow value it tracks for
/// the location (`pre`); `=2` (opt-in, measured mixed) also places a
/// parameter for one by edge PRE.
static LOADPRE_EXT: pliron_cfg::EnvMemo<u8> = pliron_cfg::EnvMemo::new(|| {
    pliron_cfg::env_get("PLIRON_LOADPRE_EXT").and_then(|v| v.parse().ok()).unwrap_or(0)
});

/// Remove stores into stack slots that nothing reads and whose address never
/// escapes, typically left behind once every load out of the slot has been
/// forwarded (`PLIRON_SLOT_DSE`). Returns the number of stores removed.
pub fn dead_slot_stores(func: &mut Function) -> usize {
    let mut dead: FxHashSet<StackSlot> = func.sized_stack_slots.keys().collect();
    if dead.is_empty() {
        return 0;
    }
    let ps = &param_src(func);
    let na: &FxHashSet<Value> = &FxHashSet::default();
    let mut stores = Vec::new();
    // `root` per value: the scan does not mutate `func`, and a slot address
    // is an operand of every access through it.
    let mut roots: VMap<Root> = VMap::default();
    'scan: for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            // Every candidate is out: no store can be removed.
            if dead.is_empty() {
                break 'scan;
            }
            let data = &func.dfg.insts[i];
            if let InstructionData::StackAddr {
                opcode, stack_slot, ..
            } = *data
                && opcode != Opcode::StackAddr
            {
                dead.remove(&stack_slot);
            }
            for (k, v) in func.dfg.inst_values(i).enumerate() {
                let Root::S(s) = *roots.or_insert_with(v, || root(func, ps, na, v).0) else {
                    continue;
                };
                if !dead.contains(&s) {
                    continue;
                }
                let ok = match data {
                    InstructionData::Store { .. } if k == 1 => {
                        stores.push((i, s));
                        true
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        ..
                    } => {
                        let r = func.dfg.first_result(i);
                        *roots.or_insert_with(r, || root(func, ps, na, r).0) == Root::S(s)
                    }
                    _ => false,
                };
                if !ok {
                    dead.remove(&s);
                }
            }
        }
    }
    let mut n = 0;
    for (i, s) in stores {
        if dead.contains(&s) {
            func.layout.remove_inst(i);
            n += 1;
        }
    }
    n
}

/// Widen a plain `notrap` little-endian `load.i32` / `uload32.i64` to
/// `load.i64` when a later plain `notrap` little-endian `load.i64` reads the
/// exact same address with no intervening store, call, or barrier — either
/// in the same block, or in a sole-predecessor `brif` target when the address
/// is a `stack_addr` whose slot provably holds all 8 bytes
/// (`PLIRON_WIDEN_LOAD_PAIR=1`, opt-in).
///
/// Eliminates the double reload generated by `petgraph::Graph::add_node`
/// (`self.nodes.len() as u32 == u32::MAX` followed by `Vec::push`'s
/// `self.nodes.len() == self.nodes.cap`).
pub fn widen_narrow_load_pairs(func: &mut Function) -> usize {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::Endianness;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum AddrKey {
        Slot(StackSlot, i64),
        Ptr(Value, i64),
    }

    let addr_key = |f: &Function, addr: Value, mem_off: i32| -> AddrKey {
        let mut cur = f.dfg.resolve_aliases(addr);
        let mut off = i64::from(mem_off);
        for _ in 0..6 {
            let Some(di) = f.dfg.value_def(cur).inst() else {
                break;
            };
            match f.dfg.insts[di] {
                InstructionData::StackAddr {
                    stack_slot,
                    offset,
                    ..
                } => {
                    return AddrKey::Slot(stack_slot, off.wrapping_add(i64::from(i32::from(offset))));
                }
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } => {
                    let (a0, a1) = (
                        f.dfg.resolve_aliases(args[0]),
                        f.dfg.resolve_aliases(args[1]),
                    );
                    if let Some(di1) = f.dfg.value_def(a1).inst()
                        && let InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm,
                        } = f.dfg.insts[di1]
                    {
                        off = off.wrapping_add(imm.bits());
                        cur = a0;
                        continue;
                    }
                    if let Some(di0) = f.dfg.value_def(a0).inst()
                        && let InstructionData::UnaryImm {
                            opcode: Opcode::Iconst,
                            imm,
                        } = f.dfg.insts[di0]
                    {
                        off = off.wrapping_add(imm.bits());
                        cur = a1;
                        continue;
                    }
                    break;
                }
                _ => break,
            }
        }
        AddrKey::Ptr(cur, off)
    };

    let is_clobber = |f: &Function, i: Inst| -> bool {
        let op = f.dfg.insts[i].opcode();
        op.can_store()
            || op.is_call()
            || op.other_side_effects()
            || matches!(op, Opcode::AtomicLoad | Opcode::Fence)
    };

    let slot_fits_i64 = |f: &Function, ss: StackSlot, off: i64| -> bool {
        off >= 0
            && (off as u64)
                .checked_add(8)
                .is_some_and(|end| end <= u64::from(f.sized_stack_slots[ss].size))
    };

    let cfg = ControlFlowGraph::with_function(func);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut edits: Vec<(
        Inst,
        Opcode,
        Inst,
        cranelift_codegen::ir::MemFlagsData,
        cranelift_codegen::ir::MemFlagsData,
    )> = Vec::new();
    let mut claimed: FxHashSet<Inst> = FxHashSet::default();

    for &b in &blocks {
        let mut narrows: FxHashMap<AddrKey, (Inst, Opcode, cranelift_codegen::ir::MemFlagsData)> =
            FxHashMap::default();
        let mut clobbered_after = false;
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for &inst in &insts {
            if is_clobber(func, inst) {
                narrows.clear();
                clobbered_after = true;
                continue;
            }
            if let InstructionData::Load {
                opcode,
                arg,
                flags,
                offset,
            } = func.dfg.insts[inst]
            {
                let fdata = func.dfg.mem_flags[flags];
                if !notrap(func, inst) || fdata.explicit_endianness() == Some(Endianness::Big) {
                    continue;
                }
                let res_ty = func.dfg.value_type(func.dfg.first_result(inst));
                let key = addr_key(func, arg, i32::from(offset));
                if (opcode == Opcode::Load && res_ty == types::I32)
                    || (opcode == Opcode::Uload32 && res_ty == types::I64)
                {
                    if !claimed.contains(&inst) {
                        narrows.insert(key, (inst, opcode, fdata));
                        clobbered_after = false;
                    }
                } else if opcode == Opcode::Load
                    && res_ty == types::I64
                    && !claimed.contains(&inst)
                    && let Some((ni, nop, nf)) = narrows.remove(&key)
                {
                    claimed.insert(ni);
                    claimed.insert(inst);
                    edits.push((ni, nop, inst, nf, fdata));
                }
            }
        }
        if narrows.is_empty() || clobbered_after {
            continue;
        }
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { blocks: dests, .. } = func.dfg.insts[term] else {
            continue;
        };
        let d0 = dests[0].block(&func.dfg.value_lists);
        let d1 = dests[1].block(&func.dfg.value_lists);
        let succs = if d0 == d1 { [Some(d0), None] } else { [Some(d0), Some(d1)] };
        for succ_opt in succs {
            let Some(succ) = succ_opt else { continue };
            if succ == b {
                continue;
            }
            let mut preds = cfg.pred_iter(succ);
            if preds.next().is_none() || preds.next().is_some() {
                continue;
            }
            for sinst in func.layout.block_insts(succ) {
                if is_clobber(func, sinst) {
                    break;
                }
                if let InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    flags,
                    offset,
                } = func.dfg.insts[sinst]
                {
                    let res_ty = func.dfg.value_type(func.dfg.first_result(sinst));
                    let fdata = func.dfg.mem_flags[flags];
                    if res_ty != types::I64
                        || !notrap(func, sinst)
                        || fdata.explicit_endianness() == Some(Endianness::Big)
                        || claimed.contains(&sinst)
                    {
                        continue;
                    }
                    let key = addr_key(func, arg, i32::from(offset));
                    if let AddrKey::Slot(ss, off) = key
                        && slot_fits_i64(func, ss, off)
                        && let Some((ni, nop, nf)) = narrows.remove(&key)
                    {
                        claimed.insert(ni);
                        claimed.insert(sinst);
                        edits.push((ni, nop, sinst, nf, fdata));
                    }
                }
            }
        }
    }

    let n = edits.len();
    for (ni, nop, wi, nf, wf) in edits {
        let (addr, offset) = match func.dfg.insts[ni] {
            InstructionData::Load { arg, offset, .. } => (arg, offset),
            _ => continue,
        };
        let mut combined = cranelift_codegen::ir::MemFlagsData::new().with_notrap();
        if nf.aligned() && wf.aligned() {
            combined = combined.with_aligned(true);
        }
        if nf.readonly() && wf.readonly() {
            combined = combined.with_readonly(true);
        }
        if nf.can_move() && wf.can_move() {
            combined = combined.with_can_move(true);
        }
        if let Some(e) = nf.explicit_endianness() {
            combined = combined.with_endianness(e);
        }
        let nres = func.dfg.first_result(ni);
        let wres = func.dfg.first_result(wi);
        let (wide_v, red_v) = {
            let mut pos = FuncCursor::new(func).at_inst(ni);
            let wide_v = pos.ins().load(types::I64, combined, addr, offset);
            let r32 = pos.ins().ireduce(types::I32, wide_v);
            let red_v = if nop == Opcode::Uload32 {
                pos.ins().uextend(types::I64, r32)
            } else {
                r32
            };
            (wide_v, red_v)
        };
        func.dfg.detach_inst_results(ni);
        func.dfg.change_to_alias(nres, red_v);
        func.layout.remove_inst(ni);
        func.dfg.detach_inst_results(wi);
        func.dfg.change_to_alias(wres, wide_v);
        func.layout.remove_inst(wi);
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::InstBuilder;
    use cranelift_codegen::ir::condcodes::IntCC;
    use cranelift_codegen::ir::types;
    use cranelift_codegen::ir::{AbiParam, Signature, UserFuncName};
    use cranelift_codegen::isa::CallConv;

    /// Two available stores cover the byte a narrow load reads (an `i64`
    /// and an `i32` at the same offset). The pick must be the same
    /// however the table was filled: the narrowest store. A first-match
    /// scan answers by hashbrown's iteration order instead, which the
    /// insertion order and filler entries below move.
    #[test]
    fn narrow_src_pick_is_independent_of_table_order() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let base = func.dfg.append_block_param(entry, types::I64);
        let wide = func.dfg.append_block_param(entry, types::I64);
        let narrow = func.dfg.append_block_param(entry, types::I32);
        FuncCursor::new(&mut func).at_bottom(entry).ins().return_(&[]);
        let r = Root::V(base);
        let mut picks = FxHashSet::default();
        for fill in 0..48i64 {
            for wide_first in [false, true] {
                let mut av: Avail = FxHashMap::default();
                for k in 0..fill {
                    av.insert((Root::V(wide), 64 + 8 * k, types::I64), wide);
                }
                let es = [((r, 0, types::I64), wide), ((r, 0, types::I32), narrow)];
                let order: [usize; 2] = if wide_first { [0, 1] } else { [1, 0] };
                for &j in &order {
                    av.insert(es[j].0, es[j].1);
                }
                for k in 0..fill / 2 {
                    av.remove(&(Root::V(wide), 64 + 8 * k, types::I64));
                }
                picks.insert(narrow_src(&func, &av, r, 0, 1));
            }
        }
        assert_eq!(picks.len(), 1, "{picks:?}");
        assert!(picks.contains(&Some((narrow, 0))));
    }

    /// `p` fed `base + 8` on the entry edge and `p + 16` on the back
    /// edge bounds as `≥ base + 8` (the self-feed only raises the
    /// bound); `q` fed a foreign pointer on one edge stays unsolved.
    /// `pmroots` feeds `kill`'s disjointness check only, so a wrong
    /// bound here would clobber a loc that a store could reach — the
    /// assertions pin the exact claim the pass may make.
    #[test]
    fn pmroots_cursor_bounds_and_foreign_source_fails() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let head = func.dfg.make_block();
        let tail = func.dfg.make_block();
        for b in [entry, head, tail] {
            func.layout.append_block(b);
        }
        let base = func.dfg.append_block_param(entry, types::I64);
        let other = func.dfg.append_block_param(entry, types::I64);
        let p = func.dfg.append_block_param(head, types::I64);
        let q = func.dfg.append_block_param(head, types::I64);
        let r = func.dfg.append_block_param(tail, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let e = cur.ins().iconst(types::I64, 8);
        let p0 = cur.ins().iadd(base, e);
        cur.ins().jump(head, &[p0.into(), p0.into()]);

        let mut cur = FuncCursor::new(&mut func).at_bottom(head);
        let e1 = cur.ins().iconst(types::I64, 8);
        let p1 = cur.ins().iadd(p, e1);
        let e2 = cur.ins().iconst(types::I64, 8);
        let p2 = cur.ins().iadd(p1, e2);
        let done = cur.ins().icmp(IntCC::Equal, p2, q);
        // `q`'s back edge carries a foreign root — `q` must stay
        // unsolved even though its other edge matches `p`'s bound.
        cur.ins()
            .brif(done, tail, &[q.into()], head, &[p2.into(), other.into()]);

        FuncCursor::new(&mut func)
            .at_bottom(tail)
            .ins()
            .return_(&[r]);

        let pf = crate::proots::facts(&func);
        let ps = crate::proots::alias_of(&pf);
        let bnd = crate::proots::bounds(&func, &pf);
        let na: FxHashSet<Value> = FxHashSet::default();
        let pm = pmroots(&func, &ps, &na, &bnd, &pf);
        assert_eq!(pm.get(&p), Some(&(Root::V(base), 8)));
        assert!(!pm.contains_key(&q));
    }

    /// Past `MAX_ARMS` the set is a truncated superset — useless for
    /// `clobbers` (a dropped arm is a real root the checks never see)
    /// and the traversal itself went exponential on a fuzz seed
    /// (compile-timeout, rustlantis 12309: symmetric `iadd` doubles the
    /// recursion per level). The give-up answer is one wild arm.
    #[test]
    fn addr_arms_over_cap_gives_up_wild() {
        let mut sig = Signature::new(CallConv::Fast);
        for _ in 0..25 {
            sig.params.push(AbiParam::new(types::I64));
        }
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let b = func.dfg.make_block();
        func.layout.append_block(b);
        let leaves: Vec<Value> = (0..25)
            .map(|_| func.dfg.append_block_param(b, types::I64))
            .collect();

        let mut cur = FuncCursor::new(&mut func).at_bottom(b);
        let c = cur.ins().iconst(types::I8, 0);
        let mut acc = leaves[0];
        for &l in &leaves[1..] {
            acc = cur.ins().select(c, acc, l);
        }
        cur.ins().return_(&[acc]);

        let pf = crate::proots::facts(&func);
        let ps = crate::proots::alias_of(&pf);
        let arms = addr_arms(&func, &ps, &pf, &mut |_, _| None, acc);
        assert_eq!(
            arms,
            vec![(Root::V(func.dfg.resolve_aliases(acc)), i64::MIN, i64::MAX)],
            "over-cap decomposition must give up wild, not truncate"
        );
    }

    /// Regression test for self-host `cmp3::Sets::build` miscompile:
    /// an indexed store `store val, (stack_addr ss + (idx << 3))` writes
    /// into `ss` itself, so it must NOT be sheltered by an `!invariant.load`
    /// or region-frozen (`ofrozen`) entry on `ss + 8` — otherwise a
    /// subsequent reload of `ss + 8` forwards the stale pre-store value.
    #[test]
    fn indexed_store_kills_invariant_and_frozen_slot_loads() {
        use cranelift_codegen::ir::MemFlagsData;
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64)); // idx
        sig.params.push(AbiParam::new(types::I64)); // val
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let ss = func.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            32,
            3,
        ));
        let b = func.dfg.make_block();
        func.layout.append_block(b);
        let idx = func.dfg.append_block_param(b, types::I64);
        let val = func.dfg.append_block_param(b, types::I64);

        let mut cur = FuncCursor::new(&mut func).at_bottom(b);
        let p_froz = cur.ins().stack_addr(types::I64, ss, 0);
        let _init_ld = cur.ins().load(types::I64, MemFlagsData::trusted(), p_froz, 8);
        let inv_inst = cur.func.dfg.value_def(_init_ld).inst().unwrap();

        let base = cur.ins().stack_addr(types::I64, ss, 0);
        let z = cur.ins().iconst(types::I64, 0);
        cur.ins().store(MemFlagsData::trusted(), z, base, 0);
        cur.ins().store(MemFlagsData::trusted(), z, base, 8);
        let sh = cur.ins().iconst(types::I64, 3);
        let off = cur.ins().ishl(idx, sh);
        let elem_ptr = cur.ins().iadd(base, off);
        cur.ins().store(MemFlagsData::trusted(), val, elem_ptr, 0);
        let reload = cur.ins().load(types::I64, MemFlagsData::trusted(), base, 8);
        let reload_inst = cur.func.dfg.value_def(reload).inst().unwrap();
        cur.ins().return_(&[reload]);

        // Case 1: `!invariant.load` on `ss + 8` must not shelter `ss + 8` from `store val, ss + idx*8`.
        let mut f1 = func.clone();
        let cfg1 = ControlFlowGraph::with_function(&f1);
        let pf1 = crate::proots::facts(&f1);
        let ps1 = crate::proots::alias_of(&pf1);
        let mut inv1 = FxHashSet::default();
        inv1.insert(inv_inst);
        run(
            &mut f1,
            &cfg1,
            &pf1,
            &ps1,
            &FxHashSet::default(),
            &FxHashSet::default(),
            &inv1,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
        );
        assert!(
            f1.layout.inst_block(reload_inst).is_some(),
            "indexed store into ss must kill ss+8 even when an earlier load was !invariant.load"
        );

        // Case 2: region-frozen (`ofrozen`) on `p_froz` must not shelter `ss + 8` from `store val, ss + idx*8`.
        let mut f2 = func;
        let cfg2 = ControlFlowGraph::with_function(&f2);
        let pf2 = crate::proots::facts(&f2);
        let ps2 = crate::proots::alias_of(&pf2);
        let mut ctx = pliron::context::Context::new();
        let reg = pliron::basic_block::BasicBlock::new(&mut ctx, None, vec![]);
        let mut ofz = FxHashMap::default();
        ofz.insert(p_froz, vec![(32u64, reg)]);
        let mut breg = FxHashMap::default();
        breg.insert(b, reg);
        run(
            &mut f2,
            &cfg2,
            &pf2,
            &ps2,
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &ofz,
            &breg,
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
        );
        assert!(
            f2.layout.inst_block(reload_inst).is_some(),
            "indexed store into ss must kill ss+8 even when ss was marked region-frozen"
        );
    }

    #[test]
    fn forwards_scalar_from_vconst_store() {
        let src = "function %f() -> i32 {
            ss0 = explicit_slot 16
        block0:
            v0 = stack_addr.i64 ss0
            v1 = vconst.i8x16 0x00112233445566778899aabbccddeeff
            store notrap v1, v0
            v2 = load.i32 notrap v0+4
            return v2
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let cfg = ControlFlowGraph::with_function(&func);
        let pf = crate::proots::facts(&func);
        let ps = crate::proots::alias_of(&pf);
        let n = run(
            &mut func,
            &cfg,
            &pf,
            &ps,
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
        );
        assert!(n >= 1, "expected scalar load from vconst store to forward");
        let text = format!("{func}");
        assert!(!text.contains("load.i32"), "load should be folded to iconst:\n{text}");
        assert!(text.contains("iconst.i32"), "expected iconst:\n{text}");
    }

    #[test]
    fn forwards_scalar_from_splat_const_store() {
        let src = "function %f() -> i32 {
            ss0 = explicit_slot 16
        block0:
            v0 = stack_addr.i64 ss0
            v1 = iconst.i32 0x12345678
            v2 = splat.i32x4 v1
            store notrap v2, v0
            v3 = load.i32 notrap v0+8
            return v3
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let cfg = ControlFlowGraph::with_function(&func);
        let pf = crate::proots::facts(&func);
        let ps = crate::proots::alias_of(&pf);
        let n = run(
            &mut func,
            &cfg,
            &pf,
            &ps,
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
        );
        assert!(n >= 1, "expected scalar load from splat(const) store to forward");
        let text = format!("{func}");
        assert!(!text.contains("load.i32"), "load should be folded to iconst:\n{text}");
        assert!(text.contains("0x1234_5678"), "expected splat constant lane:\n{text}");
    }

    #[test]
    fn forwards_i32_load_from_four_i8_stores() {
        let src = "function %f(i8, i8, i8, i8) -> i32 {
            ss0 = explicit_slot 4
        block0(v0: i8, v1: i8, v2: i8, v3: i8):
            v10 = stack_addr.i64 ss0
            store notrap v0, v10+0
            store notrap v1, v10+1
            store notrap v2, v10+2
            store notrap v3, v10+3
            v20 = load.i32 notrap v10
            return v20
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let cfg = ControlFlowGraph::with_function(&func);
        let pf = crate::proots::facts(&func);
        let ps = crate::proots::alias_of(&pf);
        let n = run(
            &mut func,
            &cfg,
            &pf,
            &ps,
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &pliron::cols::ColMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashSet::default(),
        );
        assert!(n >= 1, "expected load.i32 from 4 store.i8s to forward");
        let text = format!("{func}");
        assert!(!text.contains("load.i32"), "load.i32 should be synthesized:\n{text}");
        assert!(text.contains("bor"), "expected shift-or synthesis:\n{text}");
    }

    #[test]
    fn stopalt_preserves_disjoint_and_kills_overlapping_stop_aliases() {
        let v17 = Value::from_u32(17);
        let v3698 = Value::from_u32(3698); // v17 + 32
        let v3700 = Value::from_u32(3700); // v17 + 0
        let v99 = Value::from_u32(99);
        let val = Value::from_u32(50);
        let iso = RootSet::new(FxHashSet::default());
        let ncc = RootSet::new(FxHashSet::default());
        let invs = FxHashSet::default();
        let invreg = FxHashMap::default();
        let rpar = pliron::cols::ColMap::default();
        let stop0 = |x: Value| -> Option<(Root, i64)> {
            if x == v3698 {
                Some((Root::V(v17), 32))
            } else if x == v3700 {
                Some((Root::V(v17), 0))
            } else {
                None
            }
        };

        // Pre-fix baseline: storing through stop v3698 (v17+32) wipes (v17, 0).
        let mut av0 = Avail::default();
        av0.insert((Root::V(v17), 0, types::I32), val);
        kill_inner(&mut av0, Root::V(v3698), 0, types::I32, None, &[], &iso, &ncc, &invs, None, &invreg, &rpar, None);
        assert!(av0.is_empty(), "expected pre-fix kill_inner to wipe disjoint (v17, 0)");

        // STOPALT: store through stop v3698 (v17+32) keeps (v17, 0) & (v3700, 0), kills (v17, 32) & (v3698, 0) & unrelated (v99, 0).
        let mut av = Avail::default();
        av.insert((Root::V(v17), 0, types::I32), val);
        av.insert((Root::V(v17), 32, types::I32), val);
        av.insert((Root::V(v3698), 0, types::I32), val);
        av.insert((Root::V(v3700), 0, types::I32), val);
        av.insert((Root::V(v99), 0, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v3698),
            0,
            types::I32,
            None,
            Some((Root::V(v17), 32)),
            Some(&stop0),
            &[],
            &iso,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(av.contains_key(&(Root::V(v17), 0, types::I32)));
        assert!(av.contains_key(&(Root::V(v3700), 0, types::I32)));
        assert!(!av.contains_key(&(Root::V(v17), 32, types::I32)));
        assert!(!av.contains_key(&(Root::V(v3698), 0, types::I32)));
        assert!(!av.contains_key(&(Root::V(v99), 0, types::I32)));

        // Mirror check on kill_st (PRE).
        let mut st: FxHashMap<Loc, St> = FxHashMap::default();
        st.insert((Root::V(v17), 0, types::I32), St::Local(val));
        st.insert((Root::V(v17), 32, types::I32), St::Local(val));
        st.insert((Root::V(v3698), 0, types::I32), St::Local(val));
        st.insert((Root::V(v3700), 0, types::I32), St::Local(val));
        st.insert((Root::V(v99), 0, types::I32), St::Local(val));
        kill_st(
            &mut st,
            Root::V(v3698),
            0,
            types::I32,
            None,
            Some((Root::V(v17), 32)),
            Some(&stop0),
            &iso,
            &ncc,
        );
        assert!(st.contains_key(&(Root::V(v17), 0, types::I32)));
        assert!(st.contains_key(&(Root::V(v3700), 0, types::I32)));
        assert!(!st.contains_key(&(Root::V(v17), 32, types::I32)));
        assert!(!st.contains_key(&(Root::V(v3698), 0, types::I32)));
        assert!(!st.contains_key(&(Root::V(v99), 0, types::I32)));

        // Reverse direction: store through plain (v17, 0) keeps stop (v3698, 0), kills stop (v3700, 0).
        let mut av2 = Avail::default();
        av2.insert((Root::V(v3698), 0, types::I32), val);
        av2.insert((Root::V(v3700), 0, types::I32), val);
        kill_inner_alt(
            &mut av2,
            Root::V(v17),
            0,
            types::I32,
            None,
            None,
            Some(&stop0),
            &[],
            &iso,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(av2.contains_key(&(Root::V(v3698), 0, types::I32)));
        assert!(!av2.contains_key(&(Root::V(v3700), 0, types::I32)));
    }

    #[test]
    fn stopalt_adversarial_overlaps_overflow_iso_and_dyn_owner() {
        let v0 = Value::from_u32(0); // iso root
        let v17 = Value::from_u32(17); // non-iso root
        let v_s24 = Value::from_u32(100); // v17 + 24
        let v_s32 = Value::from_u32(101); // v17 + 32
        let v_smax = Value::from_u32(102); // v17 + (i64::MAX - 2)
        let v_sunk = Value::from_u32(103); // opaque/dynamic stop
        let v_iso32 = Value::from_u32(104); // v0 + 32
        let v_dyn = Value::from_u32(105); // v0 + dyn_idx (in dyn_owner)
        let val = Value::from_u32(200);
        let stop0 = |x: Value| -> Option<(Root, i64)> {
            if x == v_s24 {
                Some((Root::V(v17), 24))
            } else if x == v_s32 {
                Some((Root::V(v17), 32))
            } else if x == v_smax {
                Some((Root::V(v17), i64::MAX - 2))
            } else if x == v_sunk {
                Some((Root::V(v_sunk), 0))
            } else if x == v_iso32 {
                Some((Root::V(v0), 32))
            } else {
                None
            }
        };
        let empty = FxHashSet::default();
        let invs = FxHashSet::default();
        let invreg = FxHashMap::default();
        let rpar = pliron::cols::ColMap::default();
        let iso_empty = RootSet::new(empty.clone());
        let ncc = RootSet::new(empty.clone());

        // 1. Partial overlaps: store.i32 at v_s24+5 (plain [29,33)) kills:
        //    (v17, 28, i32) [28,32), (v17, 32, i32) [32,36), (v_s32, 0, i32) [32,36)
        //    and keeps (v17, 25, i32) [25,29) and (v17, 33, i32) [33,37).
        let mut av = Avail::default();
        av.insert((Root::V(v17), 25, types::I32), val);
        av.insert((Root::V(v17), 28, types::I32), val);
        av.insert((Root::V(v17), 32, types::I32), val);
        av.insert((Root::V(v17), 33, types::I32), val);
        av.insert((Root::V(v_s32), 0, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v_s24),
            5,
            types::I32,
            None,
            Some((Root::V(v17), 29)),
            Some(&stop0),
            &[],
            &iso_empty,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(av.contains_key(&(Root::V(v17), 25, types::I32)));
        assert!(av.contains_key(&(Root::V(v17), 33, types::I32)));
        assert!(!av.contains_key(&(Root::V(v17), 28, types::I32)));
        assert!(!av.contains_key(&(Root::V(v17), 32, types::I32)));
        assert!(!av.contains_key(&(Root::V(v_s32), 0, types::I32)));

        // 2. Narrow 1-byte store at v_s24+9 (plain [33,34)) inside (v_s32, 0, i32) [32,36) kills it.
        let mut av = Avail::default();
        av.insert((Root::V(v_s32), 0, types::I32), val);
        av.insert((Root::V(v17), 32, types::I32), val);
        av.insert((Root::V(v17), 34, types::I8), val);
        kill_inner_alt(
            &mut av,
            Root::V(v_s24),
            9,
            types::I8,
            None,
            Some((Root::V(v17), 33)),
            Some(&stop0),
            &[],
            &iso_empty,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(!av.contains_key(&(Root::V(v_s32), 0, types::I32)));
        assert!(!av.contains_key(&(Root::V(v17), 32, types::I32)));
        assert!(av.contains_key(&(Root::V(v17), 34, types::I8)));

        // 3. Negative-offset partial overlap: (v17, -2, i32) [-2,2) vs store at v17+0 [0,4).
        let mut av = Avail::default();
        av.insert((Root::V(v17), -2, types::I32), val);
        av.insert((Root::V(v17), -4, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v_s24),
            -24,
            types::I32,
            None,
            Some((Root::V(v17), 0)),
            Some(&stop0),
            &[],
            &iso_empty,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(!av.contains_key(&(Root::V(v17), -2, types::I32)));
        assert!(av.contains_key(&(Root::V(v17), -4, types::I32)));

        // 4. Offset overflow on stop entry: ox = i64::MAX - 2, o2 = 8 overflows -> conservative kill!
        let mut av = Avail::default();
        av.insert((Root::V(v_smax), 8, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v_s32),
            0,
            types::I32,
            None,
            Some((Root::V(v17), 32)),
            Some(&stop0),
            &[],
            &iso_empty,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(!av.contains_key(&(Root::V(v_smax), 8, types::I32)));

        // 5. Unknown/dynamic n0 stop (v_sunk) must be conservatively killed by store to (v17, 0).
        let mut av = Avail::default();
        av.insert((Root::V(v_sunk), 0, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v_s32),
            0,
            types::I32,
            None,
            Some((Root::V(v17), 32)),
            Some(&stop0),
            &[],
            &iso_empty,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(!av.contains_key(&(Root::V(v_sunk), 0, types::I32)));

        // 6. iso root + dyn_owner + stop alias:
        //    - Store through iso v0+32 kills overlapping (v_iso32, 0) and dyn_owner (v_dyn, 0),
        //      while keeping disjoint (v0, 0).
        //    - Store through stop v_iso32 (plain v0+32) kills overlapping (v0, 32) and dyn_owner (v_dyn, 0),
        //      while keeping disjoint (v0, 0).
        let mut iso_set = FxHashSet::default();
        iso_set.insert(Root::V(v0));
        let mut dyn_owner = FxHashMap::default();
        dyn_owner.insert(Root::V(v_dyn), Root::V(v0));
        let iso = RootSet::with_dyn_owner(iso_set, dyn_owner);

        let mut av = Avail::default();
        av.insert((Root::V(v0), 0, types::I32), val);
        av.insert((Root::V(v_iso32), 0, types::I32), val);
        av.insert((Root::V(v_dyn), 0, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v0),
            32,
            types::I32,
            None,
            None,
            Some(&stop0),
            &[],
            &iso,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(av.contains_key(&(Root::V(v0), 0, types::I32)));
        assert!(!av.contains_key(&(Root::V(v_iso32), 0, types::I32)));
        assert!(!av.contains_key(&(Root::V(v_dyn), 0, types::I32)));

        let mut av = Avail::default();
        av.insert((Root::V(v0), 0, types::I32), val);
        av.insert((Root::V(v0), 32, types::I32), val);
        av.insert((Root::V(v_dyn), 0, types::I32), val);
        kill_inner_alt(
            &mut av,
            Root::V(v_iso32),
            0,
            types::I32,
            None,
            Some((Root::V(v0), 32)),
            Some(&stop0),
            &[],
            &iso,
            &ncc,
            &invs,
            None,
            &invreg,
            &rpar,
            None,
        );
        assert!(av.contains_key(&(Root::V(v0), 0, types::I32)));
        assert!(!av.contains_key(&(Root::V(v0), 32, types::I32)));
        assert!(!av.contains_key(&(Root::V(v_dyn), 0, types::I32)));

        // 7. kill_st (PRE) mirror: partial overlap, overflow, and unknown stop.
        let mut st: FxHashMap<Loc, St> = FxHashMap::default();
        st.insert((Root::V(v17), 25, types::I32), St::Local(val));
        st.insert((Root::V(v17), 28, types::I32), St::Local(val));
        st.insert((Root::V(v_s32), 0, types::I32), St::Local(val));
        st.insert((Root::V(v_smax), 8, types::I32), St::Local(val));
        st.insert((Root::V(v_sunk), 0, types::I32), St::Local(val));
        kill_st(
            &mut st,
            Root::V(v_s24),
            5,
            types::I32,
            None,
            Some((Root::V(v17), 29)),
            Some(&stop0),
            &iso_empty,
            &ncc,
        );
        assert!(st.contains_key(&(Root::V(v17), 25, types::I32)));
        assert!(!st.contains_key(&(Root::V(v17), 28, types::I32)));
        assert!(!st.contains_key(&(Root::V(v_s32), 0, types::I32)));
        assert!(!st.contains_key(&(Root::V(v_smax), 8, types::I32)));
        assert!(!st.contains_key(&(Root::V(v_sunk), 0, types::I32)));
    }
}

/// `PLIRON_LDFWD_PUN=1` (opt-in): a scalar load forwards from a same-size
/// store of the other kind (`f32`/`i32`, `f64`/`i64`) through a `bitcast`.
fn pun_on() -> bool {
    static M: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_LDFWD_PUN", "1"));
    *M
}

fn pun_twin(t: Type) -> Option<Type> {
    match t {
        types::F32 => Some(types::I32),
        types::I32 => Some(types::F32),
        types::F64 => Some(types::I64),
        types::I64 => Some(types::F64),
        _ => None,
    }
}
