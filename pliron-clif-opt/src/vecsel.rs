//! CLIF emission helpers for `llvm.minnum`/`llvm.maxnum` and for the vector
//! compare + `bitselect` pair behind `select(fcmp/icmp, x, y)` on vectors.
//!
//! They live here (not in `pliron-clif-lower`) so `tests/vecsel_native.rs` can
//! build a function from the exact same emitters, compile it for the host and
//! run it against a scalar reference — no rustc, no pliron IR.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    self, InstBuilder, InstructionData, MemFlagsData, Opcode, StackSlot, Type, Value,
};
use cranelift_frontend::FunctionBuilder;
use rustc_hash::FxHashMap;

/// `bitcast` as the lowerer emits it (vector casts are explicitly little-endian).
pub fn bitcast_to(b: &mut FunctionBuilder, t: Type, x: ir::Value) -> ir::Value {
    let from = b.func.dfg.value_type(x);
    let mf = if t.is_vector() || from.is_vector() {
        MemFlagsData::new().with_endianness(ir::Endianness::Little)
    } else {
        MemFlagsData::new()
    };
    b.ins().bitcast(t, mf, x)
}

/// Which host stock-LLVM lowering `llvm.minnum`/`llvm.maxnum` must mirror.
///
/// The nsz intrinsics leave an opposite-signed-zero tie free, but pliron's
/// parity target is bit-identical output. The NaN-select shape is part of the
/// lowering too: exactly one NaN must lose to the number on every target,
/// while the payload chosen when both operands are NaN is a target artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MinmaxSemantics {
    /// Cranelift `fmin`/`fmax` canonicalize opposite zeros (-0 for min, +0
    /// for max) and propagate NaN; the wrapper selects the non-NaN operand.
    /// This is the aarch64 stock shape observed through `fminnm`/`fmaxnm`.
    CanonicalZero,
    /// Native aarch64 `fminnm`/`fmaxnm` with `fminnm v, v` sNaN quietening
    /// (`PLIRON_A64_FMINMAXNM`): implements IEEE 754-2019 `minimumNumber`/
    /// `maximumNumber` (`llvm.minimumnum`/`llvm.maximumnum`, Rust `f32::min`/
    /// `f32::max`), bit-identical to `CanonicalZero` including `sNaN`.
    Aarch64Nm,
    /// Native aarch64 bare `fminnm`/`fmaxnm` (`PLIRON_A64_FMINMAXNM`):
    /// implements IEEE 754-2008 `minNum`/`maxNum` (`llvm.minnum`/`llvm.maxnum`),
    /// matching stock LLVM's single-instruction lowering on aarch64.
    Aarch64MaxNum,
    /// x86 stock LLVM uses `minsd`/`maxsd` (or the scalar/packed forms) as
    /// the numeric core: an ordered-equal tie chooses the second operand. A
    /// NaN second operand selects the first; a NaN first operand falls
    /// through the core to the second; when both are NaN the first wins.
    X86TieSecond,
    /// wasm stock LLVM lowers the nsz intrinsics as ordered compare+select:
    /// ties choose the second operand, and the two-sided NaN repair makes
    /// the second operand win when both are NaN.
    WasmTieSecond,
}

/// IEEE `minNum`/`maxNum` (LLVM `llvm.minnum`/`llvm.maxnum`, Rust `f32::min`/
/// `max`) on a scalar or one native vector leaf. 64-bit vectors (f32x2) have
/// no `bitselect` lowering and go lane by lane.
pub fn fminmax_num(
    b: &mut FunctionBuilder,
    max: bool,
    x: ir::Value,
    y: ir::Value,
    sem: MinmaxSemantics,
) -> ir::Value {
    let t = b.func.dfg.value_type(x);
    if sem == MinmaxSemantics::Aarch64MaxNum {
        return if max {
            b.ins().a64_fmaxnm(x, y)
        } else {
            b.ins().a64_fminnm(x, y)
        };
    }
    if sem == MinmaxSemantics::Aarch64Nm {
        // ARMv8 `fminnm`/`fmaxnm` implements IEEE 754-2008 minNum/maxNum: a
        // quiet NaN loses to a number, but a signaling NaN propagates as qNaN.
        // Mirror stock LLVM's `maximumnum`/`minimumnum` lowering on aarch64:
        // `fminnm v, v` quiets any sNaN (leaving numbers, +-0 and qNaNs
        // bit-identical) unless `v` is already known quiet (an `a64_fminnm`/
        // `a64_fmaxnm` result or a non-sNaN float constant).
        let is_quiet = |f: &ir::Function, v: ir::Value| -> bool {
            let v = f.dfg.resolve_aliases(v);
            let Some(i) = f.dfg.value_def(v).inst() else {
                return false;
            };
            match f.dfg.insts[i] {
                InstructionData::Binary {
                    opcode: Opcode::A64Fminnm | Opcode::A64Fmaxnm,
                    ..
                } => true,
                InstructionData::UnaryIeee32 {
                    opcode: Opcode::F32const,
                    imm,
                } => {
                    let bits = imm.bits();
                    let exp = (bits >> 23) & 0xff;
                    let frac = bits & 0x7f_ffff;
                    !(exp == 0xff && frac != 0 && (bits & 0x0040_0000) == 0)
                }
                InstructionData::UnaryIeee64 {
                    opcode: Opcode::F64const,
                    imm,
                } => {
                    let bits = imm.bits();
                    let exp = (bits >> 52) & 0x7ff;
                    let frac = bits & 0x000f_ffff_ffff_ffff;
                    !(exp == 0x7ff && frac != 0 && (bits & 0x0008_0000_0000_0000) == 0)
                }
                _ => false,
            }
        };
        let qx = if is_quiet(b.func, x) {
            x
        } else {
            b.ins().a64_fminnm(x, x)
        };
        let qy = if is_quiet(b.func, y) {
            y
        } else {
            b.ins().a64_fminnm(y, y)
        };
        return if max {
            b.ins().a64_fmaxnm(qx, qy)
        } else {
            b.ins().a64_fminnm(qx, qy)
        };
    }
    if t.is_vector() && t.bits() < 128 {
        let mut r = None;
        for i in 0..t.lane_count() {
            let xl = b.ins().extractlane(x, i as u8);
            let yl = b.ins().extractlane(y, i as u8);
            let l = fminmax_num(b, max, xl, yl, sem);
            r = Some(match r {
                None => b.ins().splat(t, l),
                Some(v) => b.ins().insertlane(v, l, i as u8),
            });
        }
        return r.unwrap();
    }
    let ordered_select = |b: &mut FunctionBuilder| {
        // Equal operands choose the second one. With an unordered compare the
        // false arm is also the second operand, which is exactly what the
        // x86/wasm numeric cores need before their target-specific NaN repair.
        let cc = if max {
            FloatCC::GreaterThan
        } else {
            FloatCC::LessThan
        };
        let c = b.ins().fcmp(cc, x, y);
        if t.is_vector() {
            let c = bitcast_to(b, t, c);
            b.ins().bitselect(c, x, y)
        } else {
            b.ins().select(c, x, y)
        }
    };
    let m = match sem {
        MinmaxSemantics::CanonicalZero
        | MinmaxSemantics::Aarch64Nm
        | MinmaxSemantics::Aarch64MaxNum
            if max =>
        {
            b.ins().fmax(x, y)
        }
        MinmaxSemantics::CanonicalZero
        | MinmaxSemantics::Aarch64Nm
        | MinmaxSemantics::Aarch64MaxNum => b.ins().fmin(x, y),
        MinmaxSemantics::X86TieSecond | MinmaxSemantics::WasmTieSecond => ordered_select(b),
    };
    match sem {
        MinmaxSemantics::CanonicalZero
        | MinmaxSemantics::Aarch64Nm
        | MinmaxSemantics::Aarch64MaxNum => {
            // aarch64 `fminnm`/`fmaxnm` returns the first operand when both
            // sides are quiet NaNs, so repair `x` first and `y` second.
            let xn = b.ins().fcmp(FloatCC::Unordered, x, x);
            let yn = b.ins().fcmp(FloatCC::Unordered, y, y);
            if t.is_vector() {
                let xn = bitcast_to(b, t, xn);
                let yn = bitcast_to(b, t, yn);
                let r = b.ins().bitselect(xn, y, m);
                b.ins().bitselect(yn, x, r)
            } else {
                let r = b.ins().select(xn, y, m);
                b.ins().select(yn, x, r)
            }
        }
        MinmaxSemantics::X86TieSecond => {
            let yn = b.ins().fcmp(FloatCC::Unordered, y, y);
            if t.is_vector() {
                let yn = bitcast_to(b, t, yn);
                b.ins().bitselect(yn, x, m)
            } else {
                b.ins().select(yn, x, m)
            }
        }
        MinmaxSemantics::WasmTieSecond => {
            let yn = b.ins().fcmp(FloatCC::Unordered, y, y);
            let xn = b.ins().fcmp(FloatCC::Unordered, x, x);
            if t.is_vector() {
                let yn = bitcast_to(b, t, yn);
                let xn = bitcast_to(b, t, xn);
                let r = b.ins().bitselect(yn, x, m);
                b.ins().bitselect(xn, y, r)
            } else {
                let r = b.ins().select(yn, x, m);
                b.ins().select(xn, y, r)
            }
        }
    }
}

/// `pliron.vcmp.<p>.f` predicate: ordered/unordered float compares.
pub fn vcmp_float_cc(p: &str) -> FloatCC {
    match p {
        "eq" => FloatCC::Equal,
        "ne" => FloatCC::NotEqual,
        "lt" => FloatCC::LessThan,
        "le" => FloatCC::LessThanOrEqual,
        "gt" => FloatCC::GreaterThan,
        "ge" => FloatCC::GreaterThanOrEqual,
        "uno" => FloatCC::Unordered,
        "ord" => FloatCC::Ordered,
        "one" => FloatCC::OrderedNotEqual,
        "ueq" => FloatCC::UnorderedOrEqual,
        "ult" => FloatCC::UnorderedOrLessThan,
        "ule" => FloatCC::UnorderedOrLessThanOrEqual,
        "ugt" => FloatCC::UnorderedOrGreaterThan,
        "uge" => FloatCC::UnorderedOrGreaterThanOrEqual,
        _ => FloatCC::GreaterThanOrEqual,
    }
}

/// `pliron.vcmp.<p>.<s|u>` integer predicate.
pub fn vcmp_int_cc(p: &str, signed: bool) -> IntCC {
    match p {
        "eq" => IntCC::Equal,
        "ne" => IntCC::NotEqual,
        "lt" if signed => IntCC::SignedLessThan,
        "le" if signed => IntCC::SignedLessThanOrEqual,
        "gt" if signed => IntCC::SignedGreaterThan,
        "ge" if signed => IntCC::SignedGreaterThanOrEqual,
        "lt" => IntCC::UnsignedLessThan,
        "le" => IntCC::UnsignedLessThanOrEqual,
        "gt" => IntCC::UnsignedGreaterThan,
        _ => IntCC::UnsignedGreaterThanOrEqual,
    }
}

/// `pliron.vcmp.*` on a native leaf: a lane-mask of type `rt`.
pub fn vcmp(
    b: &mut FunctionBuilder,
    p: &str,
    kind: &str,
    x: ir::Value,
    y: ir::Value,
    rt: Type,
) -> ir::Value {
    if kind == "f" {
        let m = b.ins().fcmp(vcmp_float_cc(p), x, y);
        if b.func.dfg.value_type(m) == rt { m } else { bitcast_to(b, rt, m) }
    } else {
        b.ins().icmp(vcmp_int_cc(p, kind == "s"), x, y)
    }
}

/// `pliron.vbitselect` on a native leaf.
pub fn vbitselect(b: &mut FunctionBuilder, mask: ir::Value, x: ir::Value, y: ir::Value) -> ir::Value {
    let t = b.func.dfg.value_type(x);
    let m = if b.func.dfg.value_type(mask) == t { mask } else { bitcast_to(b, t, mask) };
    b.ins().bitselect(m, x, y)
}


// ----- scalar equality-select chain merge -----
//
// Enum niche/discriminant decoding in rustc's LLVM dialect frequently reaches
// CLIF as two mutually exclusive equality selects choosing the same value:
//
// ```text
// c0 = icmp eq x, 0
// c1 = icmp eq x, 1
// s1 = select c1, T, F
// s0 = select c0, T, s1
// ```
//
// Since `x == 0 || x == 1` is exactly `x u<= 1` for every unsigned integer
// width, the chain needs one compare and one select rather than two of each.
// tiny-skia's edge walk carries this shape dozens of times (the if-converted
// enum payload offset); the second compare/select is pure dependent work in
// the linked-list recurrence.

fn iconst_value(func: &ir::Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// `(compared value, constant operand value, constant)` for `icmp eq x, K`.
fn icmp_eq_const(func: &ir::Function, c: Value) -> Option<(Value, Value, i64)> {
    let c = func.dfg.resolve_aliases(c);
    let i = func.dfg.value_def(c).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: IntCC::Equal,
        args,
    } = func.dfg.insts[i]
    else {
        return None;
    };
    for ix in 0..2 {
        if let Some(k) = iconst_value(func, args[ix]) {
            return Some((func.dfg.resolve_aliases(args[1 - ix]), args[ix], k));
        }
    }
    None
}

fn select_parts(func: &ir::Function, v: Value) -> Option<(ir::Inst, [Value; 3])> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => Some((i, args)),
        _ => None,
    }
}

fn use_counts(func: &ir::Function) -> FxHashMap<Value, u32> {
    let mut uses = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                *uses.entry(func.dfg.resolve_aliases(v)).or_default() += 1;
            }
        }
    }
    uses
}

/// Merge the two-select equality chain described above. Returns the number
/// of outer selects rewritten; dead compare/select instructions are swept by
/// the caller-visible DCE included in the count.
pub fn merge_nested_eq_selects(func: &mut ir::Function) -> usize {
    let has_nested_select = func.layout.blocks().any(|b| {
        func.layout.block_insts(b).any(|inst| {
            matches!(
                func.dfg.insts[inst],
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args,
                } if select_parts(func, args[2]).is_some()
            )
        })
    });
    if !has_nested_select {
        return 0;
    }
    let uses = use_counts(func);
    let mut rewrites = Vec::new();
    for b in func.layout.blocks().collect::<Vec<_>>() {
        for inst in func.layout.block_insts(b).collect::<Vec<_>>() {
            let InstructionData::Ternary {
                opcode: Opcode::Select,
                args: outer_args,
            } = func.dfg.insts[inst]
            else {
                continue;
            };
            let Some((_, inner_args)) = select_parts(func, outer_args[2]) else {
                continue;
            };
            if func.dfg.resolve_aliases(outer_args[1]) != func.dfg.resolve_aliases(inner_args[1]) {
                continue;
            }
            let Some((x0, _k0v, k0)) = icmp_eq_const(func, outer_args[0]) else {
                continue;
            };
            let Some((x1, _k1v, k1)) = icmp_eq_const(func, inner_args[0]) else {
                continue;
            };
            if x0 != x1 || !matches!((k0, k1), (0, 1) | (1, 0)) {
                continue;
            }
            let xty = func.dfg.value_type(x0);
            if !(xty.is_int() && !xty.is_vector()) {
                continue;
            }
            let c_out = func.dfg.resolve_aliases(outer_args[0]);
            let c_in = func.dfg.resolve_aliases(inner_args[0]);
            let inner_v = func.dfg.resolve_aliases(outer_args[2]);
            // Rewriting the compares in place is only a strict win when the
            // now-dead inner half really dies; otherwise leave the chain as-is.
            if uses.get(&c_out).copied().unwrap_or(0) != 1
                || uses.get(&c_in).copied().unwrap_or(0) != 1
                || uses.get(&inner_v).copied().unwrap_or(0) != 1
            {
                continue;
            }
            let Some(ci) = func.dfg.value_def(c_out).inst() else {
                continue;
            };
            rewrites.push((inst, ci, x0, xty, inner_args[2]));
        }
    }
    if rewrites.is_empty() {
        return 0;
    }
    let n = rewrites.len();
    for (seli, ci, x, xty, false_arm) in rewrites {
        // Materialize the range bound immediately before the rewritten
        // compare. Reusing the `1` operand from the inner compare would be a
        // dominance bug: the two compares only both dominate the outer select,
        // not necessarily each other.
        let konst = func.dfg.make_inst(InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm: 1.into(),
        });
        func.dfg.make_inst_results(konst, xty);
        func.layout.insert_inst(konst, ci);
        let one = func.dfg.first_result(konst);
        func.dfg.insts[ci] = InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: IntCC::UnsignedLessThanOrEqual,
            args: [x, one],
        };
        let InstructionData::Ternary { args, .. } = &mut func.dfg.insts[seli] else {
            unreachable!()
        };
        args[2] = false_arm;
    }
    n + crate::jumpthread::remove_dead_insts(func, true)
}

// ----- wide-vector constant memory forwarding (used by the post-mergechain slp sweep) ---
//
// stdarch and tiny-skia often write a vector constant as a small array and
// then read the same bytes back as one wide vector. The generic slotconst
// pass predates 256/512-bit vector leaves and intentionally handles only
// 64/128-bit vector constants. This is the same forwarding restricted to
// newly native wide vectors, where the win is large and the constant-pool
// load has a direct vmovups ymm/zmm lowering.

fn wide_iconst(func: &ir::Function, v: Value) -> Option<i64> {
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// `(slot, byte offset)` for `stack_addr ss` followed only by constant
/// integer adds, with the memory operation's own immediate offset included.
fn wide_slot_addr(func: &ir::Function, v: Value, off: i64) -> Option<(StackSlot, i64)> {
    let mut v = func.dfg.resolve_aliases(v);
    let mut off = off;
    for _ in 0..8 {
        let i = func.dfg.value_def(v).inst()?;
        match func.dfg.insts[i] {
            InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset,
            } => {
                return off
                    .checked_add(i64::from(i32::from(offset)))
                    .map(|off| (stack_slot, off));
            }
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                let (a, b) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                );
                if let Some(k) = wide_iconst(func, b) {
                    off = off.checked_add(k)?;
                    v = a;
                } else if let Some(k) = wide_iconst(func, a) {
                    off = off.checked_add(k)?;
                    v = b;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

/// Little-endian bytes of a scalar or narrow-vector constant value.
fn wide_const_bytes(func: &ir::Function, v: Value) -> Option<Vec<u8>> {
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    let i = func.dfg.value_def(v).inst()?;
    let n = ty.bytes() as usize;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } if ty.is_int() && n <= 8 => Some(imm.bits().to_le_bytes()[..n].to_vec()),
        InstructionData::UnaryIeee32 {
            opcode: Opcode::F32const,
            imm,
        } => Some(imm.bits().to_le_bytes().to_vec()),
        InstructionData::UnaryIeee64 {
            opcode: Opcode::F64const,
            imm,
        } => Some(imm.bits().to_le_bytes().to_vec()),
        InstructionData::UnaryConst {
            opcode: Opcode::Vconst,
            constant_handle,
        } => {
            let d = func.dfg.constants.get(constant_handle).as_slice().to_vec();
            (d.len() == n).then_some(d)
        }
        _ => None,
    }
}

/// Forward constant scalar stores into a same-block 256/512-bit vector load.
///
/// The scan is deliberately local and conservative: any unknown or opaque
/// memory write/call invalidates all byte knowledge, while a known write
/// invalidates or replaces only the bytes it covers. Replacement is exact —
/// the vector constant is the same little-endian byte string the load would
/// have read — so it needs no aliasing or single-use restrictions. Dead
/// stores are left for the ordinary dead-store pass.
pub fn forward_wide_const_loads(func: &mut ir::Function) -> usize {
    let in_slot = |func: &ir::Function, ss: StackSlot, off: i64, size: i64| {
        off >= 0
            && off
                .checked_add(size)
                .is_some_and(|end| end <= i64::from(func.sized_stack_slots[ss].size))
    };
    let little = |func: &ir::Function, inst: ir::Inst| {
        func.dfg.insts[inst]
            .memflags_data(&func.dfg)
            .is_none_or(|f| f.explicit_endianness() != Some(ir::Endianness::Big))
    };
    let mut rewritten = 0;
    let mut known: FxHashMap<(StackSlot, i64), u8> = FxHashMap::default();
    let mut pos = FuncCursor::new(func);
    while pos.next_block().is_some() {
        known.clear();
        while let Some(inst) = pos.next_inst() {
            let data = pos.func.dfg.insts[inst];
            match data {
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    offset,
                    ..
                } => {
                    let val = args[0];
                    let size = pos.func.dfg.value_type(val).bytes() as i64;
                    let volatile = pos.func.dfg.insts[inst]
                        .memflags_data(&pos.func.dfg)
                        .is_some_and(|f| f.volatile());
                    match wide_slot_addr(pos.func, args[1], i64::from(i32::from(offset))) {
                        Some((ss, off))
                            if !volatile
                                && little(pos.func, inst)
                                && in_slot(pos.func, ss, off, size) =>
                        {
                            match wide_const_bytes(pos.func, val) {
                                Some(bs) => {
                                    for (k, &byte) in bs.iter().enumerate() {
                                        known.insert((ss, off + k as i64), byte);
                                    }
                                }
                                None => {
                                    for k in 0..size {
                                        known.remove(&(ss, off + k));
                                    }
                                }
                            }
                        }
                        Some((ss, off)) if !volatile => {
                            // A write through the same slot whose bytes or
                            // bounds we cannot model may overlap any tracked
                            // prefix of that slot. Other slots remain disjoint.
                            let end = off.saturating_add(size);
                            known.retain(|&(s, k), _| s != ss || k < off || k >= end);
                        }
                        _ => known.clear(),
                    }
                }
                InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    offset,
                    ..
                } => {
                    let result = pos.func.dfg.first_result(inst);
                    let ty = pos.func.dfg.value_type(result);
                    if !(ty.is_vector() && matches!(ty.bits(), 256 | 512)) {
                        continue;
                    }
                    let flags = pos.func.dfg.insts[inst].memflags_data(&pos.func.dfg);
                    if flags.is_none_or(|f| f.volatile() || !f.notrap()) || !little(pos.func, inst)
                    {
                        continue;
                    }
                    let Some((ss, off)) =
                        wide_slot_addr(pos.func, arg, i64::from(i32::from(offset)))
                    else {
                        continue;
                    };
                    if !in_slot(pos.func, ss, off, ty.bytes() as i64) {
                        continue;
                    }
                    let bytes: Option<Vec<u8>> = (0..ty.bytes() as i64)
                        .map(|k| known.get(&(ss, off + k)).copied())
                        .collect();
                    if let Some(bytes) = bytes {
                        let handle = pos.func.dfg.constants.insert(bytes.into());
                        pos.func.replace(inst).vconst(ty, handle);
                        rewritten += 1;
                    }
                }
                _ => {
                    let op = data.opcode();
                    if op.can_store() || op.is_call() || op.other_side_effects() {
                        known.clear();
                    }
                }
            }
        }
    }
    rewritten
}
