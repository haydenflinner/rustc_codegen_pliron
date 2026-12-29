//! `ldmerge` (`PLIRON_LDMERGE=0` off): fold byte-assembly `bor` trees of
//! consecutive narrow loads into one wide load — LLVM's
//! `CombineConsecutiveLoads`.
//!
//! Slice/array equality and `memcmp` expansion reach the end of the
//! pipeline as
//!
//! ```text
//!   b0 = uload8.W notrap p+0
//!   b1 = uload8.W notrap p+1
//!   b2 = uload8.W notrap p+2
//!   b3 = uload8.W notrap p+3
//!   v = bor b0, (ishl b1, 8), (ishl b2, 16), (ishl b3, 24)
//! ```
//!
//! one `ldrb` + `orr`/`lsl` per byte where LLVM emits a single `ldr w`.
//! For a `bor` tree whose terms are `uload8/16/32` (or `uextend` of a
//! narrow `load`) at consecutive offsets on one base, at shifts matching
//! little-endian assembly (`shift - 8*off` constant across the merged
//! range), this pass emits `load.i{16,32,64} (base+lo)` placed at the
//! same field position.
//!
//! Only `bor` trees are rewritten — `bxor` is not idempotent, so two
//! terms covering the same field would cancel where the merge would
//! keep one. All merged loads must share flags and be `notrap` (the
//! wide access must not introduce a trap), and no memory-writing inst
//! may sit between the first and last merged load in the block (the
//! wide load reads the whole range at the first load's position).
//! Explicit little-endian on the new load pins the byte order the shift
//! assembly implied.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Endianness, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, Type, Value,
    ValueDef, types,
};
use rustc_hash::{FxHashMap, FxHashSet};

/// Largest position gap between first and last merged load scanned for
/// intervening stores. Byte assemblies are tight; a wider span is not
/// this pattern and the bound keeps the check linear.
const MAX_SPAN: usize = 96;

/// One leaf of a `bor` tree: a narrow unsigned load of `width` bytes at
/// `base+off`, shifted left `shift` bits inside the assembled value.
#[derive(Clone, Copy)]
struct Term {
    /// The load instruction itself (position anchor).
    ld: Inst,
    base: Value,
    /// Byte offset of the access, from the inst's offset field.
    off: i64,
    /// Bytes loaded (1, 2 or 4).
    width: i64,
    flags: MemFlagsData,
    /// Left shift applied to the loaded value (0 for none).
    shift: i64,
}

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// `v` as a narrow unsigned load: `uloadN`, `uextend (load.iN)`, or
/// `ireduce.T (uloadN)` where `T` is at least `N` bytes wide (truncating
/// only zero upper bits).
/// Returns (load inst, base, offset, width in bytes, flags).
fn narrow_load(func: &Function, v: Value) -> Option<(Inst, Value, i64, i64, MemFlagsData)> {
    let v = func.dfg.resolve_aliases(v);
    let dest_bytes = i64::from(func.dfg.value_type(v).bytes());
    let ValueDef::Result(mut i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    let mut reduced = false;
    match func.dfg.insts[i] {
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => {
            if let ValueDef::Result(li, 0) = func.dfg.value_def(func.dfg.resolve_aliases(arg)) {
                i = li;
            }
        }
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => {
            if let ValueDef::Result(li, 0) = func.dfg.value_def(func.dfg.resolve_aliases(arg)) {
                i = li;
                reduced = true;
            }
        }
        _ => {}
    }
    match func.dfg.insts[i] {
        InstructionData::Load {
            opcode,
            arg,
            offset,
            flags: lf,
        } => {
            let w = match opcode {
                Opcode::Uload8 => 1,
                Opcode::Uload16 => 2,
                Opcode::Uload32 => 4,
                Opcode::Load if !reduced => {
                    match func.dfg.value_type(func.dfg.first_result(i)) {
                        t if t == types::I8 => 1,
                        t if t == types::I16 => 2,
                        t if t == types::I32 => 4,
                        _ => return None,
                    }
                }
                _ => return None,
            };
            if reduced && dest_bytes < w {
                return None;
            }
            Some((
                i,
                func.dfg.resolve_aliases(arg),
                i64::from(i32::from(offset)),
                w,
                func.dfg.mem_flags[lf],
            ))
        }
        _ => None,
    }
}

/// `v` as `leaf << shift`: peels one `ishl` by a positive constant
/// multiple of 8.
fn shifted(func: &Function, v: Value) -> (Value, i64) {
    let v = func.dfg.resolve_aliases(v);
    if let ValueDef::Result(i, 0) = func.dfg.value_def(v)
        && let InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } = func.dfg.insts[i]
        && let Some(s) = iconst(func, b)
        && s > 0
        && s % 8 == 0
        && s < 128
    {
        return (a, s);
    }
    (v, 0)
}

/// Classify a `bor`-tree leaf as a mergeable narrow-load term.
fn term(func: &Function, leaf: Value) -> Option<Term> {
    let (inner, shift) = shifted(func, leaf);
    let (ld, base, off, width, flags) = narrow_load(func, inner)?;
    if !flags.notrap() || flags.volatile() {
        return None;
    }
    // The merged load is little-endian: a wider term read big-endian
    // would land its bytes in the wrong order.
    if width > 1 && flags.explicit_endianness() == Some(Endianness::Big) {
        return None;
    }
    Some(Term {
        ld,
        base,
        off,
        width,
        flags,
        shift,
    })
}

/// The bits a `bor`-tree leaf may set: a (shifted) narrow load sets only
/// its own bytes; anything else may set every bit.
fn leaf_bits(func: &Function, leaf: Value) -> u128 {
    let (inner, shift) = shifted(func, leaf);
    match narrow_load(func, inner) {
        Some((_, _, _, w, _)) if 8 * w + shift <= 128 => ((1u128 << (8 * w)) - 1) << shift,
        _ => u128::MAX,
    }
}

/// `band x, K` (`K` a constant, either side): `(x, K as a mask of the
/// type's bits)`.
fn band_const(func: &Function, i: Inst) -> Option<(Value, u128)> {
    let InstructionData::Binary {
        opcode: Opcode::Band,
        args: [a, b],
    } = func.dfg.insts[i]
    else {
        return None;
    };
    let bits = func.dfg.value_type(func.dfg.first_result(i)).bits();
    if bits > 64 {
        return None;
    }
    let ty_mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let (x, k) = match (iconst(func, a), iconst(func, b)) {
        (_, Some(k)) => (a, k),
        (Some(k), None) => (b, k),
        _ => return None,
    };
    Some((x, u128::from(k as u64 & ty_mask) | !u128::from(ty_mask)))
}

/// Collect the leaves of the `bor` tree at `v` into `out` (non-`bor`
/// defs included as leaves). `in_tree` gets every `bor` inst walked.
/// With `masks` (`PLIRON_LDMERGE_MASK`), a `band x, K` whose `x` can set
/// no bit `K` clears is the identity and is walked through: slotprom
/// builds `[b0, b1, b2, b3]` in a promoted word as
/// `(w & !(0xff << 8k)) | (bk << 8k)`, each mask a no-op on the zero
/// bits above the bytes already in. Returns the bits the tree may set.
fn collect(
    func: &Function,
    v: Value,
    out: &mut Vec<Value>,
    in_tree: &mut FxHashSet<Inst>,
    masks: bool,
) -> u128 {
    let v = func.dfg.resolve_aliases(v);
    if let ValueDef::Result(i, 0) = func.dfg.value_def(v) {
        if let InstructionData::Binary {
            opcode: Opcode::Bor,
            args: [a, b],
        } = func.dfg.insts[i]
        {
            in_tree.insert(i);
            return collect(func, a, out, in_tree, masks) | collect(func, b, out, in_tree, masks);
        }
        if masks && let Some((x, k)) = band_const(func, i) {
            let (mut sub_out, mut sub_tree) = (Vec::new(), FxHashSet::default());
            let m = collect(func, x, &mut sub_out, &mut sub_tree, masks);
            if m & !k == 0 {
                out.extend(sub_out);
                in_tree.extend(sub_tree);
                in_tree.insert(i);
                return m;
            }
        }
    }
    out.push(v);
    leaf_bits(func, v)
}

/// Flags the merged load keeps: minus `aligned` (a wider access is not
/// necessarily as aligned) and `can_move` (it is anchored at the first
/// load's position). Endianness is pinned little — the byte order the
/// shift assembly computed.
pub(crate) fn merged_flags(f: MemFlagsData) -> MemFlagsData {
    let mut nf = MemFlagsData::new()
        .with_alias_region(f.alias_region())
        .with_trap_code(f.trap_code())
        .with_endianness(Endianness::Little);
    if f.notrap() {
        nf = nf.with_notrap();
    }
    if f.readonly() {
        nf = nf.with_readonly(true);
    }
    nf
}

pub(crate) fn no_writes_between(func: &Function, insts: &[Inst], lo: usize, hi: usize) -> bool {
    insts[lo..=hi].iter().all(|&i| {
        let op = func.dfg.insts[i].opcode();
        !(op.can_store() || op.is_call() || op.other_side_effects())
    })
}

fn load_ty(w: i64) -> Type {
    match w {
        2 => types::I16,
        4 => types::I32,
        _ => types::I64,
    }
}

/// One planned piece: `load.ty (base+lo)` whose byte-0 value lands at
/// bit `place` of the assembled result, anchored at `anchor`'s
/// position. `cover` indexes the merged terms.
struct Piece {
    anchor: Inst,
    base: Value,
    lo: i64,
    ty: Type,
    flags: MemFlagsData,
    place: i64,
    cover: Vec<usize>,
}

/// Rewrite one `bor` tree rooted at inst `root`. `leaves` are the
/// tree's leaf values in order. Returns wide loads emitted.
fn rewrite(func: &mut Function, root: Inst, leaves: &[Value]) -> usize {
    let wty = func.dfg.value_type(func.dfg.first_result(root));
    let wbits = i64::from(wty.bits());
    let mut terms: Vec<Term> = Vec::new();
    let mut term_of_leaf: FxHashMap<Value, usize> = FxHashMap::default();
    for &leaf in leaves {
        if let Some(t) = term(func, leaf) {
            term_of_leaf.insert(leaf, terms.len());
            terms.push(t);
        }
    }
    if terms.len() < 2 {
        return 0;
    }
    // Group by (base, flags, c): within one merged piece every byte's
    // shift is `8*off + c` (little-endian field placement).
    let mut groups: FxHashMap<(Value, MemFlagsData, i64), Vec<usize>> = FxHashMap::default();
    for (k, t) in terms.iter().enumerate() {
        groups
            .entry((t.base, t.flags, t.shift - 8 * t.off))
            .or_default()
            .push(k);
    }
    let mut pieces: Vec<Piece> = Vec::new();
    for (&(base, flags, c), g) in &groups {
        let mut g = g.clone();
        g.sort_by_key(|&k| terms[k].off);
        let mut k = 0;
        while k < g.len() {
            // Largest consecutive-access prefix starting at g[k] whose
            // cumulative width is a power of two, at most 8.
            let (mut width, mut end, mut best) = (0i64, terms[g[k]].off, (0usize, 0i64));
            for (n, &x) in g[k..].iter().enumerate() {
                let t = &terms[x];
                if t.off != end || width + t.width > 8 {
                    break;
                }
                width += t.width;
                end += t.width;
                if matches!(width, 2 | 4 | 8) {
                    best = (n + 1, width);
                }
            }
            let (take, w) = best;
            if take >= 2 {
                let lo = terms[g[k]].off;
                let place = 8 * lo + c;
                if place >= 0 && place + 8 * w <= wbits {
                    pieces.push(Piece {
                        anchor: terms[g[k]].ld,
                        base,
                        lo,
                        ty: load_ty(w),
                        flags,
                        place,
                        cover: g[k..k + take].to_vec(),
                    });
                }
                k += take;
            } else {
                k += 1;
            }
        }
    }
    if pieces.is_empty() {
        return 0;
    }
    // Each piece's merged loads must sit in one block (the anchor's)
    // with no store/call between the earliest and the latest — the
    // wide load reads the whole range at the anchor's position. Loads
    // and the `bor` tree may live in different blocks; the anchor
    // block dominates the tree since the leaf values do.
    for p in &pieces {
        let Some(block) = func.layout.inst_block(p.anchor) else {
            return 0;
        };
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        let pos: FxHashMap<Inst, usize> =
            insts.iter().enumerate().map(|(k, &i)| (i, k)).collect();
        let (mut lo_pos, mut hi_pos) = (usize::MAX, 0usize);
        for &t in &p.cover {
            let Some(&x) = pos.get(&terms[t].ld) else {
                return 0;
            };
            lo_pos = lo_pos.min(x);
            hi_pos = hi_pos.max(x);
        }
        if hi_pos.wrapping_sub(lo_pos) > MAX_SPAN
            || !no_writes_between(func, &insts, lo_pos, hi_pos)
        {
            return 0;
        }
    }
    // Emit each piece's load at its anchor, then any extend/shift and
    // the rebuilt `bor` chain just before `root`.
    let mut new_terms: Vec<Value> = Vec::with_capacity(pieces.len());
    for p in &pieces {
        let f = merged_flags(p.flags);
        let ld = {
            let mut cur = FuncCursor::new(func).at_inst(p.anchor);
            cur.ins().load(p.ty, f, p.base, p.lo as i32)
        };
        let v = {
            let mut cur = FuncCursor::new(func).at_inst(root);
            let v = if p.ty.bits() < wty.bits() {
                cur.ins().uextend(wty, ld)
            } else {
                ld
            };
            if p.place > 0 {
                // `iconst` maxes out at `i64`; `ishl` on `i128` takes an
                // `i64` (or narrower) shift amount.
                let kty = if wty.bits() > 64 { types::I64 } else { wty };
                let k = cur.ins().iconst(kty, p.place);
                cur.ins().ishl(v, k)
            } else {
                v
            }
        };
        new_terms.push(v);
    }
    let mut used: FxHashSet<usize> = FxHashSet::default();
    for p in &pieces {
        used.extend(p.cover.iter().copied());
    }
    let mut chain: Vec<Value> = Vec::new();
    for &leaf in leaves {
        match term_of_leaf.get(&leaf) {
            Some(&k) if used.contains(&k) => {}
            _ => chain.push(leaf),
        }
    }
    chain.extend(new_terms);
    if chain.len() == leaves.len() {
        return 0;
    }
    let mut cur = FuncCursor::new(func).at_inst(root);
    let mut it = chain.into_iter();
    let Some(mut acc) = it.next() else { return 0 };
    for v in it {
        acc = cur.ins().bor(acc, v);
    }
    let rv = func.dfg.first_result(root);
    func.layout.remove_inst(root);
    func.dfg.detach_inst_results(root);
    func.dfg.change_to_alias(rv, acc);
    pieces.len()
}

/// Returns the number of wide loads emitted.
pub fn run(func: &mut Function) -> usize {
    run_with(func, pliron_cfg::env_is("PLIRON_LDMERGE_MASK", "1"))
}

/// [`run`] with `PLIRON_LDMERGE_MASK` given: `masks` walks through
/// constant `band`s that clear no bit the tree under them can set.
pub fn run_with(func: &mut Function, masks: bool) -> usize {
    // Values that feed a `bor`: a `bor` result among them is mid-tree.
    // With `masks`, a value under a constant `band` that feeds a `bor`
    // is mid-tree too (the outer tree may walk through the `band`).
    let mut feeds_bor: FxHashSet<Value> = FxHashSet::default();
    let mut under_band: Vec<(Value, Value)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let InstructionData::Binary {
                opcode: Opcode::Bor,
                args,
            } = func.dfg.insts[i]
            {
                feeds_bor.insert(func.dfg.resolve_aliases(args[0]));
                feeds_bor.insert(func.dfg.resolve_aliases(args[1]));
            } else if masks && let Some((x, _)) = band_const(func, i) {
                under_band.push((func.dfg.resolve_aliases(x), func.dfg.first_result(i)));
            }
        }
    }
    let mut mid: FxHashSet<Value> = feeds_bor.clone();
    // Bands of bands: follow each chain to its end (bounded by the
    // number of bands).
    for _ in 0..under_band.len().min(8) {
        let before = mid.len();
        for &(x, r) in &under_band {
            if mid.contains(&r) {
                mid.insert(x);
            }
        }
        if mid.len() == before {
            break;
        }
    }
    let mut n = 0;
    let mut done: FxHashSet<Inst> = FxHashSet::default();
    let blocks: Vec<_> = func.layout.blocks().collect();
    // Pass 0 takes the roots; pass 1 (with `masks`) the trees left under
    // a `band` that was not the identity, as roots of their own.
    for pass in 0..(1 + usize::from(masks)) {
        let roots = if pass == 0 { &mid } else { &feeds_bor };
        for &b in &blocks {
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for i in insts {
                if done.contains(&i)
                    || !matches!(
                        func.dfg.insts[i],
                        InstructionData::Binary {
                            opcode: Opcode::Bor,
                            ..
                        }
                    )
                {
                    continue;
                }
                let rv = func.dfg.first_result(i);
                if roots.contains(&func.dfg.resolve_aliases(rv)) {
                    continue;
                }
                let mut leaves = Vec::new();
                let mut in_tree = FxHashSet::default();
                collect(func, rv, &mut leaves, &mut in_tree, masks);
                done.extend(in_tree.iter().copied());
                if leaves.len() >= 2 && pliron_cfg::bisect("ldmerge") {
                    n += rewrite(func, i, &leaves);
                }
            }
        }
    }
    if n > 0 {
        // Covered loads, their `ishl`/`uextend` covers and the
        // mid-tree `bor`s are dead once the root is aliased — sweep
        // them here or they emit (the pipeline's `since_reap` window
        // is already spent by the late `ldmerge2` run).
        crate::uses::worklist_dce(func, |f, i| {
            let op = f.dfg.insts[i].opcode();
            !op.is_terminator()
                && (crate::jumpthread::pure_op(f, i)
                    || matches!(
                        &f.dfg.insts[i],
                        InstructionData::Load { flags: lf, .. }
                            if matches!(
                                op,
                                Opcode::Uload8
                                    | Opcode::Uload16
                                    | Opcode::Uload32
                                    | Opcode::Load
                            ) && f.dfg.mem_flags[*lf].notrap()
                    ))
        });
    }
    n
}

/// `insload` (`PLIRON_INSLOAD=1`, opt-in): fold a contiguous chain of
/// `insertlane` instructions building a full vector from adjacent `notrap`
/// scalar `load`s into one wide vector `load`.
///
/// CubeCL's `matmul_entry_lhs_f32` emits 128 epilogue chains of the form
///
/// ```text
///   v0 = load.f32 notrap p+0
///   ...
///   v7 = load.f32 notrap p+28
///   r0 = insertlane.f32x8 z, v0, 0
///   ...
///   r7 = insertlane r6, v7, 7
/// ```
///
/// which lower to 8 `vmovss` + 8 `vinsertps` + 8 `vinsertf128` where one
/// `vmovups ymm` suffices.
///
/// Soundness:
/// - All `N` lanes of `vt` must be covered (walking backward from the chain
///   root keeps the final write to any overwritten lane).
/// - Every lane's scalar load must be in the same block, `notrap`,
///   non-volatile, single-use, exact `vt.lane_type()`, and share the same
///   `peel_addr` base, `alias_region`, and `trap_code`, at contiguous
///   offsets `off0 + lane * esz`.
/// - No memory write, call, or side effect may sit between the earliest
///   lane load and the chain root (where the wide load is inserted).
/// - `merged_flags` clears `aligned` and pins `little` endian.
pub fn merge_insertlane_loads(func: &mut Function) -> usize {
    let blocks: Vec<_> = func.layout.blocks().collect();
    let mut uses: Option<crate::uses::Uses> = None;
    let mut total = 0usize;
    let mut rewrote = false;

    for b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        let mut has_ins = false;
        for &i in &insts {
            if func.dfg.insts[i].opcode() == Opcode::Insertlane {
                has_ins = true;
                break;
            }
        }
        if !has_ins {
            continue;
        }
        let mut pos: FxHashMap<Inst, usize> = FxHashMap::default();
        let mut ins_used_as_vec: FxHashSet<Inst> = FxHashSet::default();
        for (idx, &i) in insts.iter().enumerate() {
            pos.insert(i, idx);
            if let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                args: [vec_arg, _],
                ..
            } = func.dfg.insts[i]
            {
                let v = func.dfg.resolve_aliases(vec_arg);
                if let ValueDef::Result(di, 0) = func.dfg.value_def(v)
                    && func.layout.inst_block(di) == Some(b)
                {
                    ins_used_as_vec.insert(di);
                }
            }
        }
        // Only start from chain roots (insertlanes not fed into another
        // insertlane's vector operand in this block).
        let mut roots: Vec<Inst> = Vec::new();
        for &i in &insts {
            if func.dfg.insts[i].opcode() == Opcode::Insertlane
                && !ins_used_as_vec.contains(&i)
            {
                roots.push(i);
            }
        }
        for root in roots {
            let root_res = func.dfg.first_result(root);
            let vt = func.dfg.value_type(root_res);
            let n = vt.lane_count() as usize;
            let esz = i64::from(vt.lane_type().bytes());
            if !vt.is_vector()
                || n < 2
                || n > 32
                || !matches!(esz, 1 | 2 | 4 | 8)
                || !matches!(vt.bits(), 128 | 256 | 512)
            {
                continue;
            }
            let lane_ty = vt.lane_type();
            let mut lanes: Vec<Option<Value>> = vec![None; n];
            let mut filled = 0usize;
            let mut cur_i = root;
            let mut steps = 0usize;
            let mut ok = true;
            while steps < 64 {
                steps += 1;
                let InstructionData::TernaryImm8 {
                    opcode: Opcode::Insertlane,
                    args: [vec_arg, val_arg],
                    imm,
                } = func.dfg.insts[cur_i]
                else {
                    break;
                };
                let lane = imm as usize;
                if lane >= n {
                    ok = false;
                    break;
                }
                if lanes[lane].is_none() {
                    lanes[lane] = Some(func.dfg.resolve_aliases(val_arg));
                    filled += 1;
                    if filled == n {
                        break;
                    }
                }
                let prev = func.dfg.resolve_aliases(vec_arg);
                let ValueDef::Result(pi, 0) = func.dfg.value_def(prev) else {
                    break;
                };
                if func.layout.inst_block(pi) != Some(b) {
                    break;
                }
                cur_i = pi;
            }
            if !ok || filled != n {
                continue;
            }
            // Validate all N scalar loads.
            let mut ld_insts: Vec<Inst> = Vec::with_capacity(n);
            let mut base0: Option<Value> = None;
            let mut off0 = 0i64;
            let mut fl0: Option<MemFlagsData> = None;
            let mut all_readonly = true;
            let mut min_ld_pos = usize::MAX;
            for (k, slot) in lanes.iter().enumerate() {
                let Some(v) = *slot else {
                    ok = false;
                    break;
                };
                let ValueDef::Result(li, 0) = func.dfg.value_def(v) else {
                    ok = false;
                    break;
                };
                let Some(&lp) = pos.get(&li) else {
                    ok = false;
                    break;
                };
                let InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    offset,
                    flags,
                } = func.dfg.insts[li]
                else {
                    ok = false;
                    break;
                };
                if func.dfg.value_type(v) != lane_ty {
                    ok = false;
                    break;
                }
                let fl = func.dfg.mem_flags[flags];
                if !fl.notrap()
                    || fl.volatile()
                    || fl.endianness(Endianness::Little) == Endianness::Big
                {
                    ok = false;
                    break;
                }
                let (base, off) =
                    crate::stmerge::peel_addr(func, arg, i64::from(i32::from(offset)));
                if k == 0 {
                    base0 = Some(base);
                    off0 = off;
                    fl0 = Some(fl);
                } else {
                    let f0 = fl0.unwrap();
                    let expect = off0.checked_add((k as i64) * esz);
                    if Some(base) != base0
                        || Some(off) != expect
                        || fl.alias_region() != f0.alias_region()
                        || fl.trap_code() != f0.trap_code()
                    {
                        ok = false;
                        break;
                    }
                }
                all_readonly &= fl.readonly();
                min_ld_pos = min_ld_pos.min(lp);
                ld_insts.push(li);
            }
            if !ok || i32::try_from(off0).is_err() {
                continue;
            }
            let Some(&root_pos) = pos.get(&root) else {
                continue;
            };
            if min_ld_pos >= root_pos || !no_writes_between(func, &insts, min_ld_pos, root_pos) {
                continue;
            }
            // Lazily build use counts once a real candidate survives.
            let u = uses.get_or_insert_with(|| crate::uses::Uses::new(func));
            if !ld_insts
                .iter()
                .all(|&li| u.sites(func.dfg.first_result(li)).len() == 1)
            {
                continue;
            }
            if !pliron_cfg::bisect("insload") {
                continue;
            }
            let mut nf = merged_flags(fl0.unwrap());
            if all_readonly {
                nf = nf.with_readonly(true);
            }
            let wv = {
                let mut cur = FuncCursor::new(func).at_inst(root);
                cur.ins().load(vt, nf, base0.unwrap(), off0 as i32)
            };
            func.layout.remove_inst(root);
            func.dfg.clear_results(root);
            func.dfg.change_to_alias(root_res, wv);
            total += 1;
            rewrote = true;
        }
    }
    if rewrote {
        crate::uses::worklist_dce(func, |f, i| {
            let op = f.dfg.insts[i].opcode();
            !op.is_terminator()
                && (matches!(op, Opcode::Insertlane | Opcode::Splat | Opcode::Vconst)
                    || crate::jumpthread::pure_op(f, i)
                    || matches!(
                        &f.dfg.insts[i],
                        InstructionData::Load {
                            opcode: Opcode::Load,
                            flags: lf,
                            ..
                        } if f.dfg.mem_flags[*lf].notrap()
                            && !f.dfg.mem_flags[*lf].volatile()
                    ))
        });
    }
    total
}

/// `insfma` (`PLIRON_INSFMA=1`, opt-in): fold a full-width `insertlane` chain
/// updating every lane `0..N` of a float vector `acc` with scalar
/// `fma(shared_a, w_k, extractlane(prev, k))` into one vector `fma`:
///
/// ```text
///   r0 = insertlane acc, fma(a, w0, extractlane(acc, 0)), 0
///   r1 = insertlane r0,  fma(a, w1, extractlane(r0, 1)),  1
///   r2 = insertlane r1,  fma(a, w2, extractlane(r1, 2)),  2
///   r3 = insertlane r2,  fma(a, w3, extractlane(r2, 3)),  3
/// ```
///
/// becomes
///
/// ```text
///   w = insertlane(...insertlane(scalar_to_vector(w0), w1, 1)..., w3, 3)
///   res = fma(splat(a), w, acc)
/// ```
///
/// On AArch64 NEON, ISLE lowers `fma(splat(a), w, acc)` to indexed
/// `fmla.4s acc, w, v[0]` (CubeCL `direct_conv2d` `nin_1_nout_16`:
/// `81 -> ~30` insns/iter, `0 -> 4 fmla.4s`).
pub fn merge_insertlane_fma(func: &mut Function) -> usize {
    let blocks: Vec<_> = func.layout.blocks().collect();
    let mut uses: Option<crate::uses::Uses> = None;
    let mut total = 0usize;
    let mut rewrote = false;

    for b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        let mut ins_used_as_vec: FxHashSet<Inst> = FxHashSet::default();
        let mut has_ins = false;
        for &i in &insts {
            if let InstructionData::TernaryImm8 {
                opcode: Opcode::Insertlane,
                args: [vec_arg, _],
                ..
            } = func.dfg.insts[i]
            {
                has_ins = true;
                let v = func.dfg.resolve_aliases(vec_arg);
                if let ValueDef::Result(di, 0) = func.dfg.value_def(v)
                    && func.layout.inst_block(di) == Some(b)
                {
                    ins_used_as_vec.insert(di);
                }
            }
        }
        if !has_ins {
            continue;
        }
        let mut pos: FxHashMap<Inst, usize> = FxHashMap::default();
        for (idx, &i) in insts.iter().enumerate() {
            pos.insert(i, idx);
        }
        let mut roots: Vec<Inst> = Vec::new();
        for &i in &insts {
            if func.dfg.insts[i].opcode() == Opcode::Insertlane
                && !ins_used_as_vec.contains(&i)
            {
                roots.push(i);
            }
        }
        for root in roots {
            let root_res = func.dfg.first_result(root);
            let vt = func.dfg.value_type(root_res);
            let n = vt.lane_count() as usize;
            let elem = vt.lane_type();
            if !(2..=8).contains(&n)
                || !matches!(
                    elem,
                    cranelift_codegen::ir::types::F32 | cranelift_codegen::ir::types::F64
                )
            {
                continue;
            }
            // Walk backward collecting `(ins_inst, lane, fma_inst, a, b, ext_inst, evec)`.
            let mut chain: Vec<(Inst, usize, Inst, Value, Value, Inst, Value)> =
                Vec::with_capacity(n);
            let mut seen_lanes = 0u16;
            let mut cur_inst = root;
            let mut base_vec: Option<Value> = None;
            loop {
                let InstructionData::TernaryImm8 {
                    opcode: Opcode::Insertlane,
                    args: [prev_v, val_v],
                    imm: lane_u8,
                } = func.dfg.insts[cur_inst]
                else {
                    break;
                };
                let lane = lane_u8 as usize;
                if lane >= n || (seen_lanes & (1 << lane)) != 0 {
                    break;
                }
                let rv = func.dfg.resolve_aliases(val_v);
                let ValueDef::Result(fma_inst, 0) = func.dfg.value_def(rv) else {
                    break;
                };
                if func.layout.inst_block(fma_inst) != Some(b) {
                    break;
                }
                let InstructionData::Ternary {
                    opcode: Opcode::Fma,
                    args: [fa, fb, fc],
                } = func.dfg.insts[fma_inst]
                else {
                    break;
                };
                let rc = func.dfg.resolve_aliases(fc);
                let ValueDef::Result(ext_inst, 0) = func.dfg.value_def(rc) else {
                    break;
                };
                if func.layout.inst_block(ext_inst) != Some(b) {
                    break;
                }
                let InstructionData::BinaryImm8 {
                    opcode: Opcode::Extractlane,
                    arg: evec,
                    imm: elane,
                } = func.dfg.insts[ext_inst]
                else {
                    break;
                };
                if elane as usize != lane {
                    break;
                }
                let evec = func.dfg.resolve_aliases(evec);
                let fa = func.dfg.resolve_aliases(fa);
                let fb = func.dfg.resolve_aliases(fb);
                chain.push((cur_inst, lane, fma_inst, fa, fb, ext_inst, evec));
                seen_lanes |= 1 << lane;
                let prev = func.dfg.resolve_aliases(prev_v);
                if chain.len() == n {
                    base_vec = Some(prev);
                    break;
                }
                if let ValueDef::Result(pi, 0) = func.dfg.value_def(prev)
                    && func.layout.inst_block(pi) == Some(b)
                    && func.dfg.insts[pi].opcode() == Opcode::Insertlane
                {
                    cur_inst = pi;
                } else {
                    break;
                }
            }
            let Some(acc) = base_vec else {
                continue;
            };
            if seen_lanes != (1u16 << n) - 1 || chain.len() != n {
                continue;
            }
            // Reverse to execution order (first insertlane -> root) and verify
            // every `extractlane(evec, lane)` reads the original `acc` lane
            // (not an already-overwritten lane from the same chain).
            chain.reverse();
            let mut lane_owner: Vec<Value> = vec![acc; n];
            let mut chain_ok = true;
            for &(ins_inst, lane, _, _, _, _, evec) in &chain {
                if lane_owner[lane] != acc {
                    chain_ok = false;
                    break;
                }
                let mut valid_src = evec == acc;
                if !valid_src {
                    // Check if `evec` is an earlier chain `insertlane` whose
                    // `lane` has not yet been overwritten.
                    for &(prev_ins, prev_lane, _, _, _, _, _) in &chain {
                        if prev_ins == ins_inst {
                            break;
                        }
                        if prev_lane == lane {
                            valid_src = false;
                            break;
                        }
                        if func.dfg.resolve_aliases(func.dfg.first_result(prev_ins)) == evec {
                            valid_src = true;
                        }
                    }
                }
                if !valid_src {
                    chain_ok = false;
                    break;
                }
                lane_owner[lane] = func.dfg.resolve_aliases(func.dfg.first_result(ins_inst));
            }
            if !chain_ok {
                continue;
            }
            // Find a single scalar value `shared_a` shared by every FMA's
            // multiplicand pair `(fa, fb)`.
            let (a0, b0) = (chain[0].3, chain[0].4);
            let shared_a = [a0, b0].into_iter().find(|&cand| {
                chain.iter().all(|c| c.3 == cand || c.4 == cand)
            });
            let Some(shared_a) = shared_a else {
                continue;
            };
            // Gather the other operand per lane.
            let mut w_vals: Vec<Value> = vec![shared_a; n];
            for c in &chain {
                w_vals[c.1] = if c.3 == shared_a { c.4 } else { c.3 };
            }
            // Reject if any operand def sits after `root` in this block.
            let root_pos = pos[&root];
            let before_root = |v: Value| -> bool {
                match func.dfg.value_def(v) {
                    ValueDef::Result(di, _) if func.layout.inst_block(di) == Some(b) => {
                        pos[&di] < root_pos
                    }
                    _ => true,
                }
            };
            if !before_root(shared_a)
                || !before_root(acc)
                || w_vals.iter().any(|&w| !before_root(w))
            {
                continue;
            }
            // Build dead set and verify no outside uses survive.
            let mut dead: FxHashSet<Inst> = FxHashSet::default();
            for &(ins_inst, _, fma_inst, _, _, ext_inst, _) in &chain {
                dead.insert(ins_inst);
                dead.insert(fma_inst);
                dead.insert(ext_inst);
            }
            if uses.is_none() || rewrote {
                uses = Some(crate::uses::Uses::new(func));
                rewrote = false;
            }
            let u = uses.as_ref().unwrap();
            let mut ext_use = false;
            for &di in &dead {
                if di == root {
                    continue;
                }
                let r = func.dfg.first_result(di);
                if u.sites(r).iter().any(|&(_, ui)| !dead.contains(&ui)) {
                    ext_use = true;
                    break;
                }
            }
            if ext_use {
                continue;
            }
            // Emit `w = gather(w_0..w_{n-1}); res = fma(splat(shared_a), w, acc)`.
            let mut cur = FuncCursor::new(func).at_inst(root);
            let mut wv = cur.ins().scalar_to_vector(vt, w_vals[0]);
            for (k, &wk) in w_vals.iter().enumerate().skip(1) {
                wv = cur.ins().insertlane(wv, wk, k as u8);
            }
            let va = cur.ins().splat(vt, shared_a);
            let res = cur.ins().fma(va, wv, acc);
            cur.func.layout.remove_inst(root);
            cur.func.dfg.clear_results(root);
            cur.func.dfg.change_to_alias(root_res, res);
            for &(ins_inst, _, fma_inst, _, _, ext_inst, _) in chain.iter().rev() {
                if ins_inst != root && cur.func.layout.inst_block(ins_inst).is_some() {
                    cur.func.layout.remove_inst(ins_inst);
                    cur.func.dfg.clear_results(ins_inst);
                }
                if cur.func.layout.inst_block(fma_inst).is_some() {
                    cur.func.layout.remove_inst(fma_inst);
                    cur.func.dfg.clear_results(fma_inst);
                }
                if cur.func.layout.inst_block(ext_inst).is_some() {
                    cur.func.layout.remove_inst(ext_inst);
                    cur.func.dfg.clear_results(ext_inst);
                }
            }
            rewrote = true;
            total += 1;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_ireduce_uload8_pair() {
        let src = "function %f(i64) -> i16 {
        block0(v0: i64):
            v1 = uload8.i32 notrap v0
            v2 = uload8.i32 notrap v0+1
            v3 = ireduce.i16 v1
            v4 = ireduce.i16 v2
            v5 = iconst.i16 8
            v6 = ishl v4, v5
            v7 = bor v3, v6
            return v7
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let merged = run(&mut func);
        assert_eq!(merged, 1);
        let text = format!("{func}");
        assert!(text.contains("load.i16 notrap little"), "expected merged i16 load:\n{text}");
        assert!(!text.contains("uload8"), "old uload8s should be dead:\n{text}");
    }

    #[test]
    fn merges_i128_upper_half_without_iconst_i128() {
        let src = "function %f(i64) -> i128 {
        block0(v0: i64):
            v1 = load.i64 notrap v0
            v2 = uextend.i128 v1
            v3 = load.i32 notrap v0+8
            v4 = uextend.i128 v3
            v5 = iconst.i64 64
            v6 = ishl v4, v5
            v7 = load.i32 notrap v0+12
            v8 = uextend.i128 v7
            v9 = iconst.i64 96
            v10 = ishl v8, v9
            v11 = bor v2, v6
            v12 = bor v11, v10
            return v12
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let merged = run(&mut func);
        assert_eq!(merged, 1);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
            panic!("ldmerge produced invalid i128 IR: {e}\n{func}");
        }
    }
}
