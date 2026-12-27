//! `ldn` (`PLIRON_A64_LDN`, aarch64 with SIMD): interleaved vector
//! accesses become structure loads and stores (`ld3`/`ld4`/`st3`/`st4`).
//!
//! `loopvec`'s interleave groups (`PLIRON_VEC_ILV`) and SLP read `S`
//! contiguous 16-byte vectors and pull each field out with byte shuffles
//! (`tbl` on aarch64, two registers a table, each pair copied into
//! `v30`/`v31` first), and store fields by shuffling them back together.
//! LLVM emits one `ld3 {v0.4s, v1.4s, v2.4s}` for the first and one `st3`
//! for the second. This step runs after every memory pass of the pipeline
//! (nothing later reasons about these ops) and finds both shapes by what the
//! bytes are, not by how they were built:
//!
//! - every value a chain of `shuffle`/`bitcast` builds is followed back to
//!   the bytes of its leaves (`bmap`). A value whose sixteen bytes are field
//!   `f` of `S` (3 or 4) loads at `base + off + 16 m`, elements `eb` bytes
//!   wide, is result `f` of one `a64_ldS` at `base + off`. Taken only when
//!   the group's loads then die (every use of them is such a value or a
//!   shuffle feeding only such values), and with no write between the
//!   group's first and last load (the structure load is placed at the
//!   first);
//! - `S` stores at `base + off + 16 m` whose bytes are the interleaving of
//!   `S` whole 16-byte leaves are one `a64_stS` of those leaves, placed at
//!   the last store, with no other access between the first and the last.
//!
//! Both read and write exactly the bytes the replaced accesses did, so the
//! rewrite is exact whatever the alignment; lanes are little-endian, the
//! order of the aarch64 targets this is gated to.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Block, Endianness, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, Type,
    Value, types,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::uses::Uses;

type BMap = [Option<(Value, u8)>; 16];

const MAX_DEPTH: u32 = 12;

fn is_v128(ty: Type) -> bool {
    ty.is_vector() && ty.bits() == 128
}

/// The bytes of `v` as `(leaf, byte)` pairs, through `shuffle` and same-size
/// little-endian `bitcast`s. A byte a shuffle zeroes is `None`.
fn bmap(func: &Function, v: Value, memo: &mut FxHashMap<Value, BMap>, depth: u32) -> Option<BMap> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(m) = memo.get(&v) {
        return Some(*m);
    }
    if !is_v128(func.dfg.value_type(v)) {
        return None;
    }
    let leaf = || {
        let mut m: BMap = [None; 16];
        for (i, b) in m.iter_mut().enumerate() {
            *b = Some((v, i as u8));
        }
        m
    };
    let m = match func.dfg.value_def(v).inst().map(|i| (i, &func.dfg.insts[i])) {
        Some((_, &InstructionData::Shuffle { opcode: Opcode::Shuffle, args, imm })) if depth > 0 => {
            let mask = func.dfg.immediates.get(imm)?.as_slice().to_vec();
            if mask.len() != 16 {
                return None;
            }
            let a = bmap(func, args[0], memo, depth - 1)?;
            let b = bmap(func, args[1], memo, depth - 1)?;
            let mut m: BMap = [None; 16];
            for (i, &k) in mask.iter().enumerate() {
                m[i] = match k {
                    0..16 => a[usize::from(k)],
                    16..32 => b[usize::from(k) - 16],
                    _ => None,
                };
            }
            m
        }
        Some((_, &InstructionData::LoadNoOffset { opcode: Opcode::Bitcast, arg, flags }))
            if depth > 0
                && is_v128(func.dfg.value_type(arg))
                && func.dfg.mem_flags[flags].explicit_endianness() != Some(Endianness::Big) =>
        {
            bmap(func, arg, memo, depth - 1)?
        }
        _ => leaf(),
    };
    memo.insert(v, m);
    Some(m)
}

fn writes(func: &Function, i: Inst) -> bool {
    let op = func.dfg.insts[i].opcode();
    op.can_store() || op.is_call() || op.other_side_effects()
}

fn accesses(func: &Function, i: Inst) -> bool {
    writes(func, i) || func.dfg.insts[i].opcode().can_load()
}

#[derive(Clone, Copy)]
struct Acc {
    inst: Inst,
    /// Loaded or stored value.
    val: Value,
    base: Value,
    off: i64,
    flags: MemFlagsData,
    pos: usize,
}

fn vload(func: &Function, i: Inst, pos: usize) -> Option<Acc> {
    let InstructionData::Load { opcode: Opcode::Load, arg, offset, flags } = func.dfg.insts[i] else {
        return None;
    };
    let val = func.dfg.first_result(i);
    let fl = func.dfg.mem_flags[flags];
    (is_v128(func.dfg.value_type(val)) && fl.explicit_endianness() != Some(Endianness::Big)).then(
        || Acc {
            inst: i,
            val,
            base: func.dfg.resolve_aliases(arg),
            off: i64::from(i32::from(offset)),
            flags: fl,
            pos,
        },
    )
}

fn vstore(func: &Function, i: Inst, pos: usize) -> Option<Acc> {
    let InstructionData::Store { opcode: Opcode::Store, args, offset, flags } = func.dfg.insts[i] else {
        return None;
    };
    let val = func.dfg.resolve_aliases(args[0]);
    let fl = func.dfg.mem_flags[flags];
    (is_v128(func.dfg.value_type(val)) && fl.explicit_endianness() != Some(Endianness::Big)).then(
        || Acc {
            inst: i,
            val,
            base: func.dfg.resolve_aliases(args[1]),
            off: i64::from(i32::from(offset)),
            flags: fl,
            pos,
        },
    )
}

/// Runs of accesses to one base at offsets 16 apart, in offset order.
fn runs(mut accs: Vec<Acc>) -> Vec<Vec<Acc>> {
    accs.sort_by_key(|a| (a.base, a.off));
    let mut out: Vec<Vec<Acc>> = Vec::new();
    for a in accs {
        match out.last_mut() {
            Some(r) if r.last().is_some_and(|l| l.base == a.base && l.off + 16 == a.off) => r.push(a),
            _ => out.push(vec![a]),
        }
    }
    out.retain(|r| r.len() >= 3);
    out
}

/// Field `f` of `s` structures of `eb`-byte elements over `loads`?
fn is_field(m: &BMap, loads: &[Value], s: usize, eb: usize, f: usize) -> bool {
    (0..16).all(|i| {
        let (k, b) = (i / eb, i % eb);
        let lin = (k * s + f) * eb + b;
        m[i] == Some((loads[lin / 16], (lin % 16) as u8))
    })
}

fn lane_type(eb: usize, float: bool) -> Type {
    match (eb, float) {
        (4, true) => types::F32X4,
        (8, true) => types::F64X2,
        (1, _) => types::I8X16,
        (2, _) => types::I16X8,
        (4, _) => types::I32X4,
        _ => types::I64X2,
    }
}

struct LoadGroup {
    loads: Vec<Acc>,
    eb: usize,
    /// `(value, field)`.
    fields: Vec<(Value, usize)>,
}

fn block_positions(func: &Function, b: Block) -> Vec<Inst> {
    func.layout.block_insts(b).collect()
}

/// No instruction in `insts[lo+1..hi]` for which `bad` holds, other than
/// those in `skip`.
fn clear_between(
    func: &Function,
    insts: &[Inst],
    lo: usize,
    hi: usize,
    skip: &FxHashSet<Inst>,
    bad: impl Fn(&Function, Inst) -> bool,
) -> bool {
    insts[lo + 1..hi].iter().all(|&i| skip.contains(&i) || !bad(func, i))
}

fn plan_loads(func: &Function, uses: &Uses, b: Block) -> Vec<LoadGroup> {
    let insts = block_positions(func, b);
    let loads: Vec<Acc> = insts.iter().enumerate().filter_map(|(p, &i)| vload(func, i, p)).collect();
    if loads.len() < 3 {
        return Vec::new();
    }
    let runs = runs(loads);
    if runs.is_empty() {
        return Vec::new();
    }
    let mut where_: FxHashMap<Value, (usize, usize)> = FxHashMap::default();
    for (ri, r) in runs.iter().enumerate() {
        for (k, a) in r.iter().enumerate() {
            where_.insert(a.val, (ri, k));
        }
    }
    // Candidate fields, by `(run, start, s)`.
    let mut memo: FxHashMap<Value, BMap> = FxHashMap::default();
    let mut cands: FxHashMap<(usize, usize, usize), Vec<(Value, usize, usize)>> = FxHashMap::default();
    for &i in &insts {
        let op = func.dfg.insts[i].opcode();
        if !matches!(op, Opcode::Shuffle | Opcode::Bitcast) {
            continue;
        }
        let v = func.dfg.first_result(i);
        let Some(m) = bmap(func, v, &mut memo, MAX_DEPTH) else { continue };
        let mut run = None;
        let mut lo = usize::MAX;
        let mut hi = 0;
        let ok = m.iter().all(|x| {
            let Some((src, _)) = x else { return false };
            let Some(&(ri, k)) = where_.get(src) else { return false };
            if run.is_some_and(|r| r != ri) {
                return false;
            }
            run = Some(ri);
            lo = lo.min(k);
            hi = hi.max(k);
            true
        });
        let Some(ri) = run.filter(|_| ok) else { continue };
        let r = &runs[ri];
        let vb = (func.dfg.value_type(v).lane_bits() / 8) as usize;
        'found: for s in [3usize, 4] {
            // Field `f`'s first element is in vector 0 and its last in
            // vector `s - 1`, so the group starts where the bytes start.
            if hi != lo + s - 1 || lo + s > r.len() {
                continue;
            }
            let lv: Vec<Value> = r[lo..lo + s].iter().map(|a| a.val).collect();
            for eb in [vb, 1, 2, 4, 8] {
                for f in 0..s {
                    if is_field(&m, &lv, s, eb, f) {
                        cands.entry((ri, lo, s)).or_default().push((v, eb, f));
                        break 'found;
                    }
                }
            }
        }
    }
    // Groups by number of matched values, no two sharing a load.
    let mut keys: Vec<_> = cands.keys().copied().collect();
    keys.sort_by_key(|k| (std::cmp::Reverse(cands[k].len()), *k));
    let mut taken: FxHashSet<Inst> = FxHashSet::default();
    let mut out = Vec::new();
    for key @ (ri, lo, s) in keys {
        let group = &runs[ri][lo..lo + s];
        if group.iter().any(|a| taken.contains(&a.inst)) {
            continue;
        }
        let flags = group[0].flags;
        if group.iter().any(|a| a.flags != flags) {
            continue;
        }
        let first = group.iter().map(|a| a.pos).min().unwrap();
        let last = group.iter().map(|a| a.pos).max().unwrap();
        if !clear_between(func, &insts, first, last, &FxHashSet::default(), writes) {
            continue;
        }
        // One element width for the group: the most common.
        let mut by_eb: FxHashMap<usize, usize> = FxHashMap::default();
        for &(_, eb, _) in &cands[&key] {
            *by_eb.entry(eb).or_default() += 1;
        }
        let eb = *by_eb.iter().max_by_key(|&(eb, n)| (*n, *eb)).unwrap().0;
        let fields: Vec<(Value, usize)> =
            cands[&key].iter().filter(|c| c.1 == eb).map(|c| (c.0, c.2)).collect();
        // Every use of every load must die with the rewrite.
        let set: FxHashSet<Value> = fields.iter().map(|f| f.0).collect();
        let mut covered: FxHashMap<Value, bool> = FxHashMap::default();
        if !group.iter().all(|a| all_users_covered(func, uses, a.val, &set, &mut covered, MAX_DEPTH)) {
            continue;
        }
        taken.extend(group.iter().map(|a| a.inst));
        out.push(LoadGroup { loads: group.to_vec(), eb, fields });
    }
    out
}

/// Every user of `v` is a shuffle or bitcast whose result is in `set` or
/// itself has only such users.
fn all_users_covered(
    func: &Function,
    uses: &Uses,
    v: Value,
    set: &FxHashSet<Value>,
    memo: &mut FxHashMap<Value, bool>,
    depth: u32,
) -> bool {
    if let Some(&c) = memo.get(&v) {
        return c;
    }
    let sites = uses.sites(v);
    let ok = !sites.is_empty()
        && sites.iter().all(|&(_, u)| {
            matches!(func.dfg.insts[u].opcode(), Opcode::Shuffle | Opcode::Bitcast) && {
                let r = func.dfg.resolve_aliases(func.dfg.first_result(u));
                set.contains(&r)
                    || (depth > 0 && all_users_covered(func, uses, r, set, memo, depth - 1))
            }
        });
    memo.insert(v, ok);
    ok
}

fn addr_at(cur: &mut FuncCursor, base: Value, off: i64) -> Value {
    if off == 0 {
        return base;
    }
    let ty = cur.func.dfg.value_type(base);
    let k = cur.ins().iconst(ty, off);
    cur.ins().iadd(base, k)
}

fn apply_load(func: &mut Function, g: &LoadGroup) {
    let float = g.fields.iter().any(|&(v, _)| {
        let t = func.dfg.value_type(v);
        t.lane_type().is_float() && (t.lane_bits() / 8) as usize == g.eb
    });
    let ty = lane_type(g.eb, float);
    let res = emit_ld(func, &g.loads, ty);
    let le = MemFlagsData::new().with_endianness(Endianness::Little);
    let mut news = Vec::with_capacity(g.fields.len());
    for &(v, f) in &g.fields {
        let vt = func.dfg.value_type(v);
        let nv = if vt == ty {
            res[f]
        } else {
            let at = func.dfg.value_def(res[f]).unwrap_inst();
            let mut cur = FuncCursor::new(func).after_inst(at);
            cur.ins().bitcast(vt, le, res[f])
        };
        news.push((v, nv));
    }
    for (v, nv) in news {
        let v = func.dfg.resolve_aliases(v);
        let Some(d) = func.dfg.value_def(v).inst() else { continue };
        func.layout.remove_inst(d);
        func.dfg.clear_results(d);
        func.dfg.change_to_alias(v, nv);
    }
}

/// A field of a structure store: a whole 16-byte value, or field `f` of a
/// structure load formed for it (`LoadSrc` index).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leaf {
    Val(Value),
    Field(usize, usize),
}

struct StoreGroup {
    stores: Vec<Acc>,
    leaves: Vec<Leaf>,
    eb: usize,
}

/// A structure load whose fields only a structure store reads (RGBA ->
/// RGB: `ld4` then `st3`, no field vector ever built by shuffles).
struct LoadSrc {
    loads: Vec<Acc>,
    eb: usize,
}

/// The `s` fields, each `eb`-byte elements of 16 bytes, interleaved in
/// `maps`: per field, the bytes lane `k` of it holds.
fn field_maps(maps: &[BMap], s: usize, eb: usize) -> Option<Vec<BMap>> {
    let mut out = vec![[None; 16]; s];
    for (m, map) in maps.iter().enumerate() {
        for (j, x) in map.iter().enumerate() {
            let x = (*x)?;
            let lin = m * 16 + j;
            let (e, b) = (lin / eb, lin % eb);
            out[e % s][(e / s) * eb + b] = Some(x);
        }
    }
    Some(out)
}

/// `m` is one value's bytes in order.
fn whole(m: &BMap) -> Option<Value> {
    let (v, _) = m[0]?;
    m.iter().enumerate().all(|(i, x)| *x == Some((v, i as u8))).then_some(v)
}

/// The load runs of a block with each load's `(run, index)`.
fn load_runs(func: &Function, insts: &[Inst]) -> (Vec<Vec<Acc>>, FxHashMap<Value, (usize, usize)>) {
    let loads: Vec<Acc> = insts.iter().enumerate().filter_map(|(p, &i)| vload(func, i, p)).collect();
    let runs = runs(loads);
    let mut where_ = FxHashMap::default();
    for (ri, r) in runs.iter().enumerate() {
        for (k, a) in r.iter().enumerate() {
            where_.insert(a.val, (ri, k));
        }
    }
    (runs, where_)
}

/// `m` as field `g` of `s` structures over a load run: `((run, start, s), g)`.
fn as_load_field(
    m: &BMap,
    runs: &[Vec<Acc>],
    where_: &FxHashMap<Value, (usize, usize)>,
    eb: usize,
) -> Option<((usize, usize, usize), usize)> {
    let mut run = None;
    let (mut lo, mut hi) = (usize::MAX, 0);
    for x in m {
        let (src, _) = (*x)?;
        let &(ri, k) = where_.get(&src)?;
        if run.is_some_and(|r| r != ri) {
            return None;
        }
        run = Some(ri);
        lo = lo.min(k);
        hi = hi.max(k);
    }
    let ri = run?;
    let r = &runs[ri];
    for s in [3usize, 4] {
        if hi != lo + s - 1 || lo + s > r.len() {
            continue;
        }
        let lv: Vec<Value> = r[lo..lo + s].iter().map(|a| a.val).collect();
        for g in 0..s {
            if is_field(m, &lv, s, eb, g) {
                return Some(((ri, lo, s), g));
            }
        }
    }
    None
}

fn plan_stores(func: &Function, uses: &Uses, b: Block) -> (Vec<StoreGroup>, Vec<LoadSrc>) {
    let insts = block_positions(func, b);
    let stores: Vec<Acc> = insts.iter().enumerate().filter_map(|(p, &i)| vstore(func, i, p)).collect();
    if stores.len() < 3 {
        return (Vec::new(), Vec::new());
    }
    let (lruns, where_) = load_runs(func, &insts);
    let mut memo: FxHashMap<Value, BMap> = FxHashMap::default();
    // Store groups with their leaves; loads are keyed `(run, start, s)`.
    let mut groups: Vec<(Vec<Acc>, Vec<Result<Value, ((usize, usize, usize), usize)>>, usize)> = Vec::new();
    for r in runs(stores) {
        let mut i = 0;
        'next: while i < r.len() {
            for s in [4usize, 3] {
                if i + s > r.len() {
                    continue;
                }
                let group = &r[i..i + s];
                let maps: Option<Vec<BMap>> =
                    group.iter().map(|a| bmap(func, a.val, &mut memo, MAX_DEPTH)).collect();
                let Some(maps) = maps else { continue };
                for eb in [4usize, 1, 2, 8] {
                    let Some(fm) = field_maps(&maps, s, eb) else { continue };
                    let leaves: Option<Vec<_>> = fm
                        .iter()
                        .map(|m| match whole(m) {
                            Some(v) if is_v128(func.dfg.value_type(v)) => Some(Ok(v)),
                            _ => as_load_field(m, &lruns, &where_, eb).map(Err),
                        })
                        .collect();
                    let Some(leaves) = leaves else { continue };
                    // Stored as they are: no interleave happened.
                    if leaves.iter().zip(group).all(|(l, a)| *l == Ok(a.val)) {
                        continue;
                    }
                    // One register a field.
                    if leaves.iter().enumerate().any(|(k, l)| leaves[..k].contains(l)) {
                        continue;
                    }
                    let first = group.iter().map(|a| a.pos).min().unwrap();
                    let last = group.iter().map(|a| a.pos).max().unwrap();
                    let skip: FxHashSet<Inst> = group.iter().map(|a| a.inst).collect();
                    if !clear_between(func, &insts, first, last, &skip, accesses) {
                        continue;
                    }
                    groups.push((group.to_vec(), leaves, eb));
                    i += s;
                    continue 'next;
                }
            }
            i += 1;
        }
    }
    // The structure loads the store groups read, each checked once: one
    // element width, the same flags, no write among its loads, and every
    // use of its loads gone with the stores that read it. A load that
    // fails takes its store groups with it (and so, possibly, another
    // load's cover: to a fixpoint).
    let mut alive = vec![true; groups.len()];
    loop {
        let mut keys: FxHashMap<(usize, usize, usize), Vec<usize>> = FxHashMap::default();
        for (gi, g) in groups.iter().enumerate().filter(|(gi, _)| alive[*gi]) {
            for l in &g.1 {
                if let Err((key, _)) = l {
                    keys.entry(*key).or_default().push(gi);
                }
            }
        }
        let mut changed = false;
        for (key @ (ri, lo, s), gis) in &keys {
            let _ = key;
            let lg = &lruns[*ri][*lo..*lo + *s];
            let flags = lg[0].flags;
            let first = lg.iter().map(|a| a.pos).min().unwrap();
            let last = lg.iter().map(|a| a.pos).max().unwrap();
            let eb = groups[gis[0]].2;
            let set: FxHashSet<Value> =
                gis.iter().flat_map(|&gi| groups[gi].0.iter().map(|a| a.val)).collect();
            let mut covered = FxHashMap::default();
            let ok = lg.iter().all(|a| a.flags == flags)
                && gis.iter().all(|&gi| groups[gi].2 == eb)
                && clear_between(func, &insts, first, last, &FxHashSet::default(), writes)
                && lg.iter().all(|a| all_users_covered(func, uses, a.val, &set, &mut covered, MAX_DEPTH));
            if !ok {
                for &gi in gis {
                    changed |= alive[gi];
                    alive[gi] = false;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut srcs: Vec<LoadSrc> = Vec::new();
    let mut idx: FxHashMap<(usize, usize, usize), usize> = FxHashMap::default();
    let mut out = Vec::new();
    for (gi, (stores, leaves, eb)) in groups.into_iter().enumerate() {
        if !alive[gi] {
            continue;
        }
        let leaves = leaves
            .into_iter()
            .map(|l| match l {
                Ok(v) => Leaf::Val(v),
                Err((key @ (ri, lo, s), g)) => {
                    let k = *idx.entry(key).or_insert_with(|| {
                        srcs.push(LoadSrc { loads: lruns[ri][lo..lo + s].to_vec(), eb });
                        srcs.len() - 1
                    });
                    Leaf::Field(k, g)
                }
            })
            .collect();
        out.push(StoreGroup { stores, leaves, eb });
    }
    (out, srcs)
}

/// One `a64_ldS` of `loads` (field order) at the first of them.
fn emit_ld(func: &mut Function, loads: &[Acc], ty: Type) -> Vec<Value> {
    let first = loads.iter().min_by_key(|a| a.pos).unwrap().inst;
    let mut cur = FuncCursor::new(func).at_inst(first);
    let addr = addr_at(&mut cur, loads[0].base, loads[0].off);
    let flags = loads[0].flags;
    if loads.len() == 3 {
        let (a, b, c) = cur.ins().a64_ld3(ty, flags, addr);
        vec![a, b, c]
    } else {
        let (a, b, c, d) = cur.ins().a64_ld4(ty, flags, addr);
        vec![a, b, c, d]
    }
}

fn apply_store(func: &mut Function, g: &StoreGroup, srcs: &[Vec<Value>]) {
    let s = g.stores.len();
    let last = g.stores.iter().max_by_key(|a| a.pos).unwrap().inst;
    let leaves: Vec<Value> = g
        .leaves
        .iter()
        .map(|l| match *l {
            Leaf::Val(v) => v,
            Leaf::Field(k, f) => srcs[k][f],
        })
        .collect();
    let t0 = func.dfg.value_type(leaves[0]);
    let ty = if (t0.lane_bits() / 8) as usize == g.eb { t0 } else { lane_type(g.eb, false) };
    let le = MemFlagsData::new().with_endianness(Endianness::Little);
    let mut cur = FuncCursor::new(func).at_inst(last);
    let mut args: Vec<Value> = leaves
        .iter()
        .map(|&l| if cur.func.dfg.value_type(l) == ty { l } else { cur.ins().bitcast(ty, le, l) })
        .collect();
    let lo = g.stores.iter().min_by_key(|a| a.off).unwrap();
    args.push(addr_at(&mut cur, lo.base, lo.off));
    if s == 3 {
        cur.ins().a64_st3(&args);
    } else {
        cur.ins().a64_st4(&args);
    }
    for a in &g.stores {
        func.layout.remove_inst(a.inst);
    }
}

/// Run the step; returns the number of structure accesses formed.
pub fn run(func: &mut Function) -> usize {
    // Only blocks with `>= 3` `vload`s (`plan_loads`) or `>= 3` `vstore`s
    // (`plan_stores`) can possibly form a group. Scanning counts once
    // skips both `Uses::new(func)` builds on functions without either.
    let mut load_blocks: Vec<Block> = Vec::new();
    let mut store_blocks: Vec<Block> = Vec::new();
    for b in func.layout.blocks() {
        let (mut nl, mut ns) = (0usize, 0usize);
        for i in func.layout.block_insts(b) {
            if nl < 3 && vload(func, i, 0).is_some() {
                nl += 1;
            }
            if ns < 3 && vstore(func, i, 0).is_some() {
                ns += 1;
            }
            if nl >= 3 && ns >= 3 {
                break;
            }
        }
        if nl >= 3 {
            load_blocks.push(b);
        }
        if ns >= 3 {
            store_blocks.push(b);
        }
    }
    if load_blocks.is_empty() && store_blocks.is_empty() {
        return 0;
    }
    let mut n = 0;
    let mut dead_loads: FxHashSet<Inst> = FxHashSet::default();
    let dce = |func: &mut Function, dead: &FxHashSet<Inst>| {
        crate::uses::worklist_dce(func, |f, i| {
            matches!(f.dfg.insts[i].opcode(), Opcode::Shuffle | Opcode::Bitcast | Opcode::Iconst)
                || dead.contains(&i)
        });
    };
    let mut uses_opt = Some(Uses::new(func));
    if !load_blocks.is_empty() {
        let uses = uses_opt.as_ref().unwrap();
        let plans: Vec<LoadGroup> = load_blocks
            .iter()
            .flat_map(|&b| plan_loads(func, uses, b))
            .collect();
        for g in &plans {
            apply_load(func, g);
            dead_loads.extend(g.loads.iter().map(|a| a.inst));
            n += 1;
        }
    }
    if n > 0 {
        uses_opt = None;
        dce(func, &dead_loads);
    }
    if store_blocks.is_empty() {
        return n;
    }
    let uses = uses_opt.unwrap_or_else(|| Uses::new(func));
    let plans: Vec<(Vec<StoreGroup>, Vec<LoadSrc>)> = store_blocks
        .iter()
        .map(|&b| plan_stores(func, &uses, b))
        .collect();
    drop(uses);
    let mut m = 0;
    for (groups, srcs) in plans {
        let vals: Vec<Vec<Value>> = srcs
            .iter()
            .map(|l| {
                dead_loads.extend(l.loads.iter().map(|a| a.inst));
                m += 1;
                emit_ld(func, &l.loads, lane_type(l.eb, false))
            })
            .collect();
        for g in &groups {
            apply_store(func, g, &vals);
            m += 1;
        }
    }
    if m > 0 {
        dce(func, &dead_loads);
    }
    n + m
}

/// `PLIRON_A64_STMERGE`: lane stores that write one vector's bytes in
/// order (SLP_ACC's sums stored back lane by lane) are one store of it.
fn stmerge_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_A64_STMERGE", "1"));
    *ON
}

/// `base + k` with `k` a constant, followed through up to four adds: the
/// root and the summed offset, so stores through `p` and `p + 16` group.
fn split_const(func: &Function, mut v: Value, mut off: i64) -> (Value, i64) {
    for _ in 0..4 {
        let Some(d) = func.dfg.value_def(v).inst() else { break };
        let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[d] else { break };
        let (a, b) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        let k = |x: Value| {
            let i = func.dfg.value_def(x).inst()?;
            match func.dfg.insts[i] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };
        let (r, c) = match (k(a), k(b)) {
            (_, Some(c)) => (a, c),
            (Some(c), None) => (b, c),
            _ => break,
        };
        let Some(o) = off.checked_add(c).filter(|o| i32::try_from(*o).is_ok()) else { break };
        v = r;
        off = o;
    }
    (v, off)
}

/// `nstmerge` (`PLIRON_A64_NSTMERGE`): `16 / w` stores of `w` bytes at
/// consecutive addresses, each the low byte of every lane of one vector
/// (loopvec's `narrow_lanes`: a `u32 -> u8` lane store of each unrolled
/// group), are one 16-byte store of a `uzp1` tree over those vectors, as
/// LLVM emits (`uzp1.8h; uzp1.8h; uzp1.16b; str q`). Taken when the `lb`
/// sources each give byte 0 of their `lb`-byte lanes in order, with no other
/// access between the first and the last store. Under `PLIRON_A64_STMERGE`
/// the stores may also be one vector's lanes in order (`srcs` is that
/// vector), and their bases are followed through constant adds.
pub fn run_narrow(func: &mut Function) -> usize {
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut n = 0;
    for b in blocks {
        let insts = block_positions(func, b);
        let mut memo: FxHashMap<Value, BMap> = FxHashMap::default();
        // `(inst, base, off, bytes, flags, pos, byte map of the stored value)`.
        let mut sts: Vec<(Inst, Value, i64, usize, MemFlagsData, usize, Vec<Option<(Value, u8)>>)> = Vec::new();
        for (pos, &i) in insts.iter().enumerate() {
            let InstructionData::Store { opcode: Opcode::Store, args, offset, flags } = func.dfg.insts[i] else {
                continue;
            };
            let x = func.dfg.resolve_aliases(args[0]);
            let xt = func.dfg.value_type(x);
            if xt.is_vector() || !matches!(xt.bits(), 16 | 32 | 64) {
                continue;
            }
            let Some(d) = func.dfg.value_def(x).inst() else { continue };
            let InstructionData::BinaryImm8 { opcode: Opcode::Extractlane, arg, imm } = func.dfg.insts[d] else {
                continue;
            };
            let w = (xt.bits() / 8) as usize;
            let Some(m) = bmap(func, arg, &mut memo, MAX_DEPTH) else { continue };
            let lo = usize::from(imm) * w;
            if lo + w > 16 {
                continue;
            }
            let fl = func.dfg.mem_flags[flags];
            if fl.explicit_endianness() == Some(Endianness::Big) {
                continue;
            }
            let (base, off) = if stmerge_on() {
                split_const(func, func.dfg.resolve_aliases(args[1]), i64::from(i32::from(offset)))
            } else {
                (func.dfg.resolve_aliases(args[1]), i64::from(i32::from(offset)))
            };
            sts.push((
                i,
                base,
                off,
                w,
                fl,
                pos,
                m[lo..lo + w].to_vec(),
            ));
        }
        sts.sort_by_key(|s| (s.1, s.2));
        let mut k = 0;
        while k < sts.len() {
            let w = sts[k].3;
            let cnt = 16 / w;
            let lb = cnt; // sources: one per `16 / lb` bytes
            let ok_run = k + cnt <= sts.len()
                && (0..cnt).all(|j| {
                    let s = &sts[k + j];
                    s.1 == sts[k].1 && s.2 == sts[k].2 + (j * w) as i64 && s.3 == w && s.4 == sts[k].4
                });
            let plan = ok_run.then(|| {
                let t: Vec<Option<(Value, u8)>> = (0..cnt).flat_map(|j| sts[k + j].6.clone()).collect();
                // Source `i` gives byte `q * lb` of itself at `i * (16 / lb) + q`.
                let per = 16 / lb;
                // `PLIRON_A64_STMERGE`: the stores write one vector's bytes
                // in order (SLP_ACC's lanes stored back one by one).
                if stmerge_on()
                    && let Some((v, 0)) = t[0]
                    && (0..16).all(|i| t[i] == Some((v, i as u8)))
                {
                    return Some(vec![v]);
                }
                let srcs: Option<Vec<Value>> = (0..lb)
                    .map(|i| {
                        let (v, _) = t[i * per]?;
                        (0..per)
                            .all(|q| t[i * per + q] == Some((v, (q * lb) as u8)))
                            .then_some(v)
                    })
                    .collect();
                srcs
            });
            let Some(Some(srcs)) = plan else {
                k += 1;
                continue;
            };
            let group = &sts[k..k + cnt];
            let first = group.iter().map(|s| s.5).min().unwrap();
            let last = group.iter().map(|s| s.5).max().unwrap();
            let skip: FxHashSet<Inst> = group.iter().map(|s| s.0).collect();
            if (lb < 2 && srcs.len() > 1) || !clear_between(func, &insts, first, last, &skip, accesses) {
                k += 1;
                continue;
            }
            let last_inst = group.iter().max_by_key(|s| s.5).unwrap().0;
            let (base, off, flags) = (group[0].1, group[0].2, group[0].4);
            let le = MemFlagsData::new().with_endianness(Endianness::Little);
            let mut cur = FuncCursor::new(func).at_inst(last_inst);
            let mut vals: Vec<Value> = srcs
                .iter()
                .map(|&v| {
                    if cur.func.dfg.value_type(v) == types::I8X16 { v } else { cur.ins().bitcast(types::I8X16, le, v) }
                })
                .collect();
            // Halve the lane width each round: `uzp1` at element size `e`.
            let mut e = lb / 2;
            while vals.len() > 1 {
                let mut next = Vec::with_capacity(vals.len() / 2);
                for p in vals.chunks(2) {
                    let mut mk = [0u8; 16];
                    for (i, m) in mk.iter_mut().enumerate() {
                        let (j, bb) = (i / e, i % e);
                        *m = (2 * j * e + bb) as u8;
                    }
                    let imm = cur.func.dfg.immediates.push(cranelift_codegen::ir::ConstantData::from(&mk[..]));
                    next.push(cur.ins().shuffle(p[0], p[1], imm));
                }
                vals = next;
                e = (e / 2).max(1);
            }
            // The 16-byte store may be less aligned than its parts: keep
            // everything but `aligned` and `can_move`.
            let mut wf = MemFlagsData::new()
                .with_alias_region(flags.alias_region())
                .with_trap_code(flags.trap_code())
                .with_endianness(Endianness::Little);
            if flags.notrap() {
                wf = wf.with_notrap();
            }
            cur.ins().store(wf, vals[0], base, off as i32);
            for s in group {
                func.layout.remove_inst(s.0);
            }
            n += 1;
            k += cnt;
        }
    }
    if n > 0 {
        crate::uses::worklist_dce(func, |f, i| {
            matches!(f.dfg.insts[i].opcode(), Opcode::Shuffle | Opcode::Bitcast | Opcode::Extractlane)
        });
    }
    n
}
