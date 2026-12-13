//! `memwide` (`PLIRON_MEMWIDE=0` off): widen adjacent scalar memory
//! copies and swaps to one unaligned 16-byte vector access on native
//! 64-bit targets.
//!
//! SROA's per-field expansion of `core::mem::swap` reaches the end of
//! the pipeline as repeated qword exchanges
//!
//! ```text
//!   a0 = load.i64 p+o
//!   b0 = load.i64 q+r
//!   store b0, p+o
//!   store a0, q+r
//!   a1 = load.i64 p+o+8
//!   b1 = load.i64 q+r+8
//!   store b1, p+o+8
//!   store a1, q+r+8
//! ```
//!
//! where LLVM emits one unaligned vector load/store per side. The wide
//! loads read the second qwords before the first stores did, so the two
//! 16-byte footprints must be provably disjoint (same root at
//! non-overlapping constant offsets, distinct stack slots, or the exact
//! same footprint — a self-swap, whose scalar form is also a no-op).
//! Adjacent interleaved copy pairs get the same treatment under the same
//! disjointness proof. Every access must be a `notrap` scalar `i64` with
//! one consistent little-endian memory-flag shape: two notrap adjacent
//! qwords cover exactly the wide access's bytes, while a trapping or
//! endianness-reinterpreting access would not. Volatile accesses are
//! never widened: their exact access widths and ordering are the semantics.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Endianness, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, StackSlot,
    Value, ValueDef, types,
};
use rustc_hash::FxHashSet;

use crate::uses::Uses;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Root {
    S(StackSlot),
    V(Value),
}

/// One scalar access, with its address both as written (`base+imm`) and
/// as a peeled root plus constant effective offset (`root+off`).
#[derive(Clone, Copy)]
struct Acc {
    root: Root,
    base: Value,
    off: i64,
    imm: i32,
    flags: MemFlagsData,
}

#[derive(Clone, Copy)]
struct Load {
    inst: Inst,
    result: Value,
    value: Value,
    acc: Acc,
}

#[derive(Clone, Copy)]
struct Store {
    value: Value,
    acc: Acc,
}

#[derive(Clone, Copy)]
struct SwapUnit {
    a_load: Load,
    b_load: Load,
    a_store: Store,
    b_store: Store,
    insts: [Inst; 4],
}

#[derive(Clone, Copy)]
struct CopyPair {
    src0: Load,
    src1: Load,
    dst0: Store,
    dst1: Store,
    insts: [Inst; 4],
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

/// `v` as `root + off`, peeling `stack_addr` and constant adds. This is
/// the same conservative normalization copypair uses; long chains are
/// simply left opaque after eight steps.
fn root_of(func: &Function, v: Value) -> (Root, i64) {
    let mut v = func.dfg.resolve_aliases(v);
    let mut off = 0i64;
    for _ in 0..8 {
        let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
            break;
        };
        match func.dfg.insts[i] {
            InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset,
            } => return (Root::S(stack_slot), off + i64::from(i32::from(offset))),
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                if let Some(c) = iconst(func, b) {
                    off = off.wrapping_add(c);
                    v = func.dfg.resolve_aliases(a);
                } else if let Some(c) = iconst(func, a) {
                    off = off.wrapping_add(c);
                    v = func.dfg.resolve_aliases(b);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (Root::V(v), off)
}

fn mk_acc(func: &Function, base: Value, imm: i32, flags: MemFlagsData) -> Acc {
    let base = func.dfg.resolve_aliases(base);
    let (root, off) = root_of(func, base);
    Acc {
        root,
        base,
        off: off.wrapping_add(i64::from(imm)),
        imm,
        flags,
    }
}

/// Flags for a widened access: everything but `can_move` (the access is
/// anchored here) and `aligned` (the two scalar halves do not imply
/// 16-byte alignment). Explicit big-endian accesses are rejected before
/// this; native and explicit little-endian are the same thing on the
/// targets this pass runs on, so normalize the flag to little for both
/// comparison and emission.
fn wide_flags(f: MemFlagsData) -> MemFlagsData {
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

/// The common flags every scalar access in one widened piece must have.
/// `aligned`/`can_move` differences are immaterial (both are dropped);
/// endianness, alias-region, trap and readonly facts are not.
fn common_flags(accesses: &[Acc]) -> Option<MemFlagsData> {
    let f0 = wide_flags(accesses.first()?.flags);
    for a in accesses {
        let f = a.flags;
        if !f.notrap()
            || f.volatile()
            || matches!(f.explicit_endianness(), Some(Endianness::Big))
            || wide_flags(f) != f0
        {
            return None;
        }
    }
    Some(f0)
}

fn scalar_load(func: &Function, inst: Inst) -> Option<Load> {
    let InstructionData::Load {
        opcode: Opcode::Load,
        arg,
        offset,
        flags: lf,
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let value = func.dfg.first_result(inst);
    if func.dfg.value_type(value) != types::I64 {
        return None;
    }
    Some(Load {
        inst,
        result: value,
        value: func.dfg.resolve_aliases(value),
        acc: mk_acc(func, arg, i32::from(offset), func.dfg.mem_flags[lf]),
    })
}

fn scalar_store(func: &Function, inst: Inst) -> Option<Store> {
    let InstructionData::Store {
        opcode: Opcode::Store,
        args: [sv, base],
        offset,
        flags: sf,
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let value = func.dfg.resolve_aliases(sv);
    if func.dfg.value_type(value) != types::I64 {
        return None;
    }
    Some(Store {
        value,
        acc: mk_acc(func, base, i32::from(offset), func.dfg.mem_flags[sf]),
    })
}

fn same_addr(a: &Acc, b: &Acc) -> bool {
    a.root == b.root && a.off == b.off
}

/// Prove the two 16-byte ranges either cannot overlap or are exactly
/// the same range (a self-copy/self-swap, which the scalar form also
/// performs as a byte-for-byte no-op).
fn disjoint_or_same16(a: &Acc, b: &Acc) -> bool {
    if let (Root::S(sa), Root::S(sb)) = (a.root, b.root)
        && sa != sb
    {
        return true;
    }
    if a.root != b.root {
        return false;
    }
    if a.off == b.off {
        return true;
    }
    let Some(ae) = a.off.checked_add(16) else {
        return false;
    };
    let Some(be) = b.off.checked_add(16) else {
        return false;
    };
    ae <= b.off || be <= a.off
}

/// `ldur`/`stur` vector offsets on aarch64 reach [-256, 255] unscaled;
/// beyond that the scaled form needs a multiple of 16. x64 accepts any
/// i32, but keeping this shared bound is conservative and covers the
/// small aggregate frames this pass is for.
fn ok_vec_off(off: i64) -> bool {
    (-256..256).contains(&off) || off % 16 == 0
}

/// Adjacent ascending qwords that can be emitted as one 16-byte access
/// through the first access's address as written.
fn adjacent_emitable(a0: &Acc, a1: &Acc) -> bool {
    a0.root == a1.root
        && a0.base == a1.base
        && a1.off == a0.off.wrapping_add(8)
        && a1.imm == a0.imm.wrapping_add(8)
        && ok_vec_off(i64::from(a0.imm))
}

/// Match one four-instruction scalar swap unit. The stores may occur in
/// either order; both loads are already before both stores inside the
/// unit, so no reordering within it is needed.
fn swap_unit(func: &Function, w: &[Inst]) -> Option<SwapUnit> {
    let l0 = scalar_load(func, w[0])?;
    let l1 = scalar_load(func, w[1])?;
    let s2 = scalar_store(func, w[2])?;
    let s3 = scalar_store(func, w[3])?;
    // Normal order: store l1 into l0's address, then l0 into l1's.
    // Reversed order is the same swap with the two stores transposed.
    let normal = s2.value == l1.value
        && s3.value == l0.value
        && same_addr(&s2.acc, &l0.acc)
        && same_addr(&s3.acc, &l1.acc);
    let reversed = s2.value == l0.value
        && s3.value == l1.value
        && same_addr(&s2.acc, &l1.acc)
        && same_addr(&s3.acc, &l0.acc);
    if !normal && !reversed {
        return None;
    }
    let (a_store, b_store) = if normal { (s2, s3) } else { (s3, s2) };
    Some(SwapUnit {
        a_load: l0,
        b_load: l1,
        a_store,
        b_store,
        insts: [w[0], w[1], w[2], w[3]],
    })
}

/// Two adjacent swap units at `w[0..8]` become one vector swap.
fn swap_pair(
    func: &Function,
    w: &[Inst],
) -> Option<(SwapUnit, SwapUnit, MemFlagsData)> {
    if w.len() < 8 {
        return None;
    }
    let u0 = swap_unit(func, &w[0..4])?;
    let u1 = swap_unit(func, &w[4..8])?;
    if !adjacent_emitable(&u0.a_load.acc, &u1.a_load.acc)
        || !adjacent_emitable(&u0.b_load.acc, &u1.b_load.acc)
    {
        return None;
    }
    if !disjoint_or_same16(&u0.a_load.acc, &u0.b_load.acc) {
        return None;
    }
    let flags = common_flags(&[
        u0.a_load.acc,
        u0.b_load.acc,
        u0.a_store.acc,
        u0.b_store.acc,
        u1.a_load.acc,
        u1.b_load.acc,
        u1.a_store.acc,
        u1.b_store.acc,
    ])?;
    Some((u0, u1, flags))
}

/// `ld` needs a scalar materialization when anything besides the scalar
/// stores being deleted reads it. Extract that qword from the wide vector
/// rather than keeping a duplicate memory load.
fn extract_if_used(
    cur: &mut FuncCursor,
    uses: &Uses,
    ld: Load,
    vec: Value,
    lane: u8,
    deleted: &FxHashSet<Inst>,
) -> Option<(Value, Value)> {
    let outside = uses
        .sites(ld.value)
        .iter()
        .any(|&(_, i)| !deleted.contains(&i));
    if !outside || ld.result != ld.value {
        return None;
    }
    let x = cur.ins().extractlane(vec, lane);
    // Alias destinations must be detached values: the scalar load this
    // lane replaces is about to leave the layout. If the load result was
    // already aliased, its uses belong to that earlier value and need no
    // replacement here.
    cur.func.dfg.clear_results(ld.inst);
    Some((ld.result, x))
}

fn emit_swap(
    func: &mut Function,
    uses: &Uses,
    u0: SwapUnit,
    u1: SwapUnit,
    flags: MemFlagsData,
) {
    let a = u0.a_load.acc;
    let b = u0.b_load.acc;
    let deleted: FxHashSet<Inst> = u0.insts.into_iter().chain(u1.insts).collect();
    let mut cur = FuncCursor::new(func).at_inst(u0.a_load.inst);
    let va = cur.ins().load(types::I64X2, flags, a.base, a.imm);
    let vb = cur.ins().load(types::I64X2, flags, b.base, b.imm);
    let mut repl = Vec::new();
    for (ld, vec, lane) in [
        (u0.a_load, va, 0),
        (u1.a_load, va, 1),
        (u0.b_load, vb, 0),
        (u1.b_load, vb, 1),
    ] {
        if let Some(r) = extract_if_used(&mut cur, uses, ld, vec, lane, &deleted) {
            repl.push(r);
        }
    }
    cur.ins().store(flags, vb, a.base, a.imm);
    cur.ins().store(flags, va, b.base, b.imm);
    for (old, new) in repl {
        func.dfg.change_to_alias(old, new);
    }
    for i in deleted {
        func.layout.remove_inst(i);
    }
}

/// An interleaved or grouped pair of adjacent qword copies. In either
/// case every source byte is read before the wide stores when the two
/// footprints are disjoint; overlapping copies are direction-dependent
/// and stay scalar. Unlike swaps, copies whose loaded qwords have other
/// consumers stay scalar: a vector lane extraction there can cost as much
/// as the single hot scalar load it replaces, while the swap shape already
/// needs both wide loads and saves the whole exchange.
fn copy_pair(func: &Function, uses: &Uses, w: &[Inst]) -> Option<(CopyPair, MemFlagsData)> {
    if w.len() < 4 {
        return None;
    }
    // Interleaved: l0; store l0; l1; store l1.
    if let (Some(l0), Some(s0), Some(l1), Some(s1)) = (
        scalar_load(func, w[0]),
        scalar_store(func, w[1]),
        scalar_load(func, w[2]),
        scalar_store(func, w[3]),
    ) && s0.value == l0.value
        && s1.value == l1.value
        && uses.sites(l0.value).len() == 1
        && uses.sites(l1.value).len() == 1
    {
        return finish_copy(
            CopyPair {
                src0: l0,
                src1: l1,
                dst0: s0,
                dst1: s1,
                insts: [w[0], w[1], w[2], w[3]],
            },
        );
    }

    // Grouped: l0; l1; store l0; store l1.
    if let (Some(l0), Some(l1), Some(s0), Some(s1)) = (
        scalar_load(func, w[0]),
        scalar_load(func, w[1]),
        scalar_store(func, w[2]),
        scalar_store(func, w[3]),
    ) && s0.value == l0.value
        && s1.value == l1.value
        && uses.sites(l0.value).len() == 1
        && uses.sites(l1.value).len() == 1
    {
        return finish_copy(
            CopyPair {
                src0: l0,
                src1: l1,
                dst0: s0,
                dst1: s1,
                insts: [w[0], w[1], w[2], w[3]],
            },
        );
    }
    None
}

fn finish_copy(c: CopyPair) -> Option<(CopyPair, MemFlagsData)> {
    if !adjacent_emitable(&c.src0.acc, &c.src1.acc)
        || !adjacent_emitable(&c.dst0.acc, &c.dst1.acc)
        || !disjoint_or_same16(&c.src0.acc, &c.dst0.acc)
    {
        return None;
    }
    let flags = common_flags(&[
        c.src0.acc, c.src1.acc, c.dst0.acc, c.dst1.acc,
    ])?;
    Some((c, flags))
}

fn emit_copy(func: &mut Function, c: CopyPair, flags: MemFlagsData) {
    let src = c.src0.acc;
    let dst = c.dst0.acc;
    let mut cur = FuncCursor::new(func).at_inst(c.src0.inst);
    let v = cur.ins().load(types::I64X2, flags, src.base, src.imm);
    cur.ins().store(flags, v, dst.base, dst.imm);
    for i in c.insts {
        func.layout.remove_inst(i);
    }
}

/// Returns the number of 16-byte pieces rewritten.
pub fn run(func: &mut Function) -> usize {
    let uses = Uses::new(func);
    let mut n = 0;
    let mut consumed: FxHashSet<Inst> = FxHashSet::default();
    for block in func.layout.blocks().collect::<Vec<_>>() {
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        let mut k = 0;
        while k < insts.len() {
            if consumed.contains(&insts[k]) {
                k += 1;
                continue;
            }
            if k + 8 <= insts.len()
                && insts[k..k + 8].iter().all(|i| !consumed.contains(i))
                && let Some((u0, u1, flags)) = swap_pair(func, &insts[k..])
            {
                emit_swap(func, &uses, u0, u1, flags);
                consumed.extend(u0.insts);
                consumed.extend(u1.insts);
                n += 1;
                k += 8;
                continue;
            }
            if k + 4 <= insts.len()
                && insts[k..k + 4].iter().all(|i| !consumed.contains(i))
                && let Some((c, flags)) = copy_pair(func, &uses, &insts[k..])
            {
                emit_copy(func, c, flags);
                consumed.extend(c.insts);
                n += 1;
                k += 4;
                continue;
            }
            k += 1;
        }
    }
    n
}
