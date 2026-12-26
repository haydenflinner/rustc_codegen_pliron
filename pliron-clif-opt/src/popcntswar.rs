//! Hacker's Delight §5-1 (Fig. 5-2) SWAR population-count recognition
//! (`PLIRON_POPCNT_SWAR=1` enables, opt-in; `=0` disables once default-on).
//!
//! Matches the canonical parallel bit-count sequences for `i32` and `i64`:
//! ```text
//! // i64 (analogous constants truncated to 32 bits and shift 24 for i32):
//! t1  = x - ((x >>u 1) & 0x5555_5555_5555_5555)
//!       // or: (x & 0x5555_5555_5555_5555) + ((x >>u 1) & 0x5555_5555_5555_5555)
//! t2  = (t1 & 0x3333_3333_3333_3333) + ((t1 >>u 2) & 0x3333_3333_3333_3333)
//! t3  = (t2 + (t2 >>u 4)) & 0x0f0f_0f0f_0f0f_0f0f
//!       // or: (t2 & 0x0f0f_0f0f_0f0f_0f0f) + ((t2 >>u 4) & 0x0f0f_0f0f_0f0f_0f0f)
//! res = (t3 * 0x0101_0101_0101_0101) >>u 56
//! ```
//! and rewrites `res` to `popcnt(x)`.
//!
//! Target gating (`has_fast_popcnt`):
//! - AArch64: always enabled (NEON `cnt.8b; addv.8b` is 5 insns vs 13 SWAR).
//! - x86-64: enabled only when `has_popcnt && has_sse42` (matching Cranelift's
//!   `use_popcnt()` in `vendor/cranelift-codegen/src/isa/x64/lower/isle.rs`).
//!   Without `+popcnt`, Cranelift's software `popcnt` is 20 insns while
//!   `PLIRON_X64_CONSTRO` already lowers this SWAR to 16 insns, so rewriting
//!   on baseline x86-64 would regress by +4 static instructions.
//! - Other targets: left unchanged until measured.
//!
//! Complexity: linear `O(|insts|)` single scan with bounded O(1) def matching.

use cranelift_codegen::ir::{
    DataFlowGraph, Function, Inst, InstructionData, Opcode, Type, Value, ValueDef, types,
};
use cranelift_codegen::isa::TargetIsa;
use pliron_cfg::target::Target;

/// Exact constants for HD §5-1 Fig. 5-2 SWAR popcount at width `ty`.
struct SwarConsts {
    ty: Type,
    mask: u64,
    m5: u64,
    m3: u64,
    mf: u64,
    m1: u64,
    final_shift: u64,
}

fn swar_consts(ty: Type) -> Option<SwarConsts> {
    match ty {
        types::I64 => Some(SwarConsts {
            ty,
            mask: u64::MAX,
            m5: 0x5555_5555_5555_5555,
            m3: 0x3333_3333_3333_3333,
            mf: 0x0f0f_0f0f_0f0f_0f0f,
            m1: 0x0101_0101_0101_0101,
            final_shift: 56,
        }),
        types::I32 => Some(SwarConsts {
            ty,
            mask: u32::MAX as u64,
            m5: 0x5555_5555,
            m3: 0x3333_3333,
            mf: 0x0f0f_0f0f,
            m1: 0x0101_0101,
            final_shift: 24,
        }),
        _ => None,
    }
}

/// True when the target lowers CLIF `popcnt` cheaper than inline SWAR.
pub fn has_fast_popcnt(target: Target, isa: &dyn TargetIsa) -> bool {
    if target.is_aarch64() {
        true
    } else if target.is_x64() {
        let flag = |n: &str| {
            isa.isa_flags()
                .iter()
                .find(|f| f.name == n)
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        flag("has_popcnt") && flag("has_sse42")
    } else {
        false
    }
}

fn resolve(dfg: &DataFlowGraph, v: Value) -> Value {
    dfg.resolve_aliases(v)
}

fn def_inst(dfg: &DataFlowGraph, v: Value) -> Option<(Inst, InstructionData)> {
    let v = resolve(dfg, v);
    let inst = match dfg.value_def(v) {
        ValueDef::Result(i, 0) => i,
        _ => return None,
    };
    Some((inst, dfg.insts[inst]))
}

fn match_iconst(dfg: &DataFlowGraph, v: Value, c: &SwarConsts) -> Option<u64> {
    let (_, data) = def_inst(dfg, v)?;
    if data.opcode() != Opcode::Iconst {
        return None;
    }
    match data {
        InstructionData::UnaryImm { imm, .. } => Some((imm.bits() as u64) & c.mask),
        _ => None,
    }
}

fn match_bin(dfg: &DataFlowGraph, v: Value, op: Opcode) -> Option<(Value, Value)> {
    let (_, data) = def_inst(dfg, v)?;
    if data.opcode() != op {
        return None;
    }
    match data {
        InstructionData::Binary { args, .. } => Some((resolve(dfg, args[0]), resolve(dfg, args[1]))),
        _ => None,
    }
}

/// Match `v == (base >>u shift)` with exact constant shift.
fn match_ushr_const(dfg: &DataFlowGraph, v: Value, shift: u64, c: &SwarConsts) -> Option<Value> {
    let (a, b) = match_bin(dfg, v, Opcode::Ushr)?;
    (match_iconst(dfg, b, c) == Some(shift)).then_some(a)
}

/// Match `v == (x & mask)` (either operand order).
fn match_band_const(dfg: &DataFlowGraph, v: Value, mask: u64, c: &SwarConsts) -> Option<Value> {
    let (a, b) = match_bin(dfg, v, Opcode::Band)?;
    if match_iconst(dfg, b, c) == Some(mask) {
        Some(a)
    } else if match_iconst(dfg, a, c) == Some(mask) {
        Some(b)
    } else {
        None
    }
}

/// Match `v == (t & mask) + ((t >>u shift) & mask)` in any operand order.
/// Returns the shared input `t`.
fn match_masked_add_pair(
    dfg: &DataFlowGraph,
    v: Value,
    mask: u64,
    shift: u64,
    c: &SwarConsts,
) -> Option<Value> {
    let (a, b) = match_bin(dfg, v, Opcode::Iadd)?;
    let try_order = |lhs: Value, rhs: Value| -> Option<Value> {
        let t = match_band_const(dfg, lhs, mask, c)?;
        let shifted = match_band_const(dfg, rhs, mask, c)?;
        let t2 = match_ushr_const(dfg, shifted, shift, c)?;
        (t == t2).then_some(t)
    };
    try_order(a, b).or_else(|| try_order(b, a))
}

/// Match step 1 (HD §5-1 Fig. 5-2):
/// - `x - ((x >>u 1) & 0x5555...)`, or
/// - `(x & 0x5555...) + ((x >>u 1) & 0x5555...)`.
fn match_step1(dfg: &DataFlowGraph, v: Value, c: &SwarConsts) -> Option<Value> {
    if let Some((a, b)) = match_bin(dfg, v, Opcode::Isub) {
        let shifted = match_band_const(dfg, b, c.m5, c)?;
        let x2 = match_ushr_const(dfg, shifted, 1, c)?;
        if a == x2 {
            return Some(a);
        }
    }
    match_masked_add_pair(dfg, v, c.m5, 1, c)
}

/// Match step 3 (HD §5-1 Fig. 5-2):
/// - `(t2 + (t2 >>u 4)) & 0x0f0f...`, or
/// - `(t2 & 0x0f0f...) + ((t2 >>u 4) & 0x0f0f...)`.
fn match_step3(dfg: &DataFlowGraph, v: Value, c: &SwarConsts) -> Option<Value> {
    if let Some(sum) = match_band_const(dfg, v, c.mf, c) {
        if let Some((a, b)) = match_bin(dfg, sum, Opcode::Iadd) {
            if match_ushr_const(dfg, b, 4, c) == Some(a) {
                return Some(a);
            }
            if match_ushr_const(dfg, a, 4, c) == Some(b) {
                return Some(b);
            }
        }
    }
    match_masked_add_pair(dfg, v, c.mf, 4, c)
}

/// If `inst` is the final `ushr` of a HD §5-1 Fig. 5-2 SWAR popcount tree,
/// return its input value `x`.
fn match_swar_popcnt(dfg: &DataFlowGraph, inst: Inst) -> Option<Value> {
    let data = dfg.insts[inst];
    if data.opcode() != Opcode::Ushr {
        return None;
    }
    let res = dfg.first_result(inst);
    let c = swar_consts(dfg.value_type(res))?;
    let (prod, sh) = match data {
        InstructionData::Binary { args, .. } => (resolve(dfg, args[0]), resolve(dfg, args[1])),
        _ => return None,
    };
    if match_iconst(dfg, sh, &c) != Some(c.final_shift) {
        return None;
    }
    let (ma, mb) = match_bin(dfg, prod, Opcode::Imul)?;
    let t3 = if match_iconst(dfg, mb, &c) == Some(c.m1) {
        ma
    } else if match_iconst(dfg, ma, &c) == Some(c.m1) {
        mb
    } else {
        return None;
    };
    let t2 = match_step3(dfg, t3, &c)?;
    let t1 = match_masked_add_pair(dfg, t2, c.m3, 2, &c)?;
    let x = match_step1(dfg, t1, &c)?;
    (dfg.value_type(x) == c.ty).then_some(x)
}

/// Rewrite every HD §5-1 Fig. 5-2 SWAR popcount tree in `func` to `popcnt(x)`.
/// Returns the number of rewrites performed. Does nothing when `fast_popcnt` is
/// false. Dead intermediate ops are left for downstream DCE/egraph.
pub fn run(func: &mut Function, fast_popcnt: bool) -> usize {
    if !fast_popcnt {
        return 0;
    }
    let mut hits: Vec<(Inst, Value)> = Vec::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            if let Some(x) = match_swar_popcnt(&func.dfg, inst) {
                hits.push((inst, x));
            }
        }
    }
    for (inst, x) in &hits {
        tracing::debug!(
            target: "pliron::popcntswar",
            "popcntswar {:?} -> popcnt({:?})",
            inst,
            x
        );
        func.dfg.insts[*inst] = InstructionData::Unary {
            opcode: Opcode::Popcnt,
            arg: *x,
        };
    }
    hits.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::InstBuilder;
    use cranelift_codegen::ir::types;
    use cranelift_codegen::isa::CallConv;
    use cranelift_codegen::verifier::verify_function;

    fn make_swar_i64(
        use_add_step1: bool,
        use_masked_step3: bool,
        m5_override: Option<i64>,
    ) -> Function {
        let mut func = Function::new();
        func.signature
            .params
            .push(cranelift_codegen::ir::AbiParam::new(types::I64));
        func.signature
            .returns
            .push(cranelift_codegen::ir::AbiParam::new(types::I32));
        func.signature.call_conv = CallConv::SystemV;
        let entry = func.dfg.make_block();
        let x = func.dfg.append_block_param(entry, types::I64);
        func.layout.append_block(entry);
        let mut b = FuncCursor::new(&mut func).at_bottom(entry);

        let m5 = b.ins().iconst(
            types::I64,
            m5_override.unwrap_or(0x5555_5555_5555_5555u64 as i64),
        );
        let m3 = b.ins().iconst(types::I64, 0x3333_3333_3333_3333u64 as i64);
        let mf = b.ins().iconst(types::I64, 0x0f0f_0f0f_0f0f_0f0fu64 as i64);
        let m1 = b.ins().iconst(types::I64, 0x0101_0101_0101_0101u64 as i64);
        let c1 = b.ins().iconst(types::I64, 1);
        let c2 = b.ins().iconst(types::I64, 2);
        let c4 = b.ins().iconst(types::I64, 4);
        let c56 = b.ins().iconst(types::I64, 56);

        let t1 = if use_add_step1 {
            let lo = b.ins().band(x, m5);
            let s1 = b.ins().ushr(x, c1);
            let hi = b.ins().band(s1, m5);
            b.ins().iadd(hi, lo)
        } else {
            let s1 = b.ins().ushr(x, c1);
            let hi = b.ins().band(s1, m5);
            b.ins().isub(x, hi)
        };
        let lo2 = b.ins().band(t1, m3);
        let s2 = b.ins().ushr(t1, c2);
        let hi2 = b.ins().band(s2, m3);
        let t2 = b.ins().iadd(lo2, hi2);
        let t3 = if use_masked_step3 {
            let lo3 = b.ins().band(t2, mf);
            let s4 = b.ins().ushr(t2, c4);
            let hi3 = b.ins().band(s4, mf);
            b.ins().iadd(lo3, hi3)
        } else {
            let s4 = b.ins().ushr(t2, c4);
            let sum3 = b.ins().iadd(s4, t2);
            b.ins().band(sum3, mf)
        };
        let prod = b.ins().imul(m1, t3);
        let cnt = b.ins().ushr(prod, c56);
        let out = b.ins().ireduce(types::I32, cnt);
        b.ins().return_(&[out]);
        func
    }

    fn make_swar_i32() -> Function {
        let mut func = Function::new();
        func.signature
            .params
            .push(cranelift_codegen::ir::AbiParam::new(types::I32));
        func.signature
            .returns
            .push(cranelift_codegen::ir::AbiParam::new(types::I32));
        func.signature.call_conv = CallConv::SystemV;
        let entry = func.dfg.make_block();
        let x = func.dfg.append_block_param(entry, types::I32);
        func.layout.append_block(entry);
        let mut b = FuncCursor::new(&mut func).at_bottom(entry);

        let m5 = b.ins().iconst(types::I32, 0x5555_5555);
        let m3 = b.ins().iconst(types::I32, 0x3333_3333);
        let mf = b.ins().iconst(types::I32, 0x0f0f_0f0f);
        let m1 = b.ins().iconst(types::I32, 0x0101_0101);
        let c1 = b.ins().iconst(types::I32, 1);
        let c2 = b.ins().iconst(types::I32, 2);
        let c4 = b.ins().iconst(types::I32, 4);
        let c24 = b.ins().iconst(types::I32, 24);

        let s1 = b.ins().ushr(x, c1);
        let hi1 = b.ins().band(s1, m5);
        let t1 = b.ins().isub(x, hi1);
        let lo2 = b.ins().band(t1, m3);
        let s2 = b.ins().ushr(t1, c2);
        let hi2 = b.ins().band(s2, m3);
        let t2 = b.ins().iadd(lo2, hi2);
        let s4 = b.ins().ushr(t2, c4);
        let sum3 = b.ins().iadd(t2, s4);
        let t3 = b.ins().band(sum3, mf);
        let prod = b.ins().imul(t3, m1);
        let cnt = b.ins().ushr(prod, c24);
        b.ins().return_(&[cnt]);
        func
    }

    fn count_op(func: &Function, op: Opcode) -> usize {
        func.layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|&i| func.dfg.insts[i].opcode() == op)
            .count()
    }

    fn eval_swar_i64(x: u64) -> u32 {
        let x = x.wrapping_sub((x >> 1) & 0x5555_5555_5555_5555);
        let x = (x & 0x3333_3333_3333_3333).wrapping_add((x >> 2) & 0x3333_3333_3333_3333);
        let x = x.wrapping_add(x >> 4) & 0x0f0f_0f0f_0f0f_0f0f;
        (x.wrapping_mul(0x0101_0101_0101_0101) >> 56) as u32
    }

    fn eval_swar_i64_variants(x: u64) -> (u32, u32) {
        let t1_add = (x & 0x5555_5555_5555_5555).wrapping_add((x >> 1) & 0x5555_5555_5555_5555);
        let t2 = (t1_add & 0x3333_3333_3333_3333).wrapping_add((t1_add >> 2) & 0x3333_3333_3333_3333);
        let t3_masked = (t2 & 0x0f0f_0f0f_0f0f_0f0f).wrapping_add((t2 >> 4) & 0x0f0f_0f0f_0f0f_0f0f);
        let a = (t3_masked.wrapping_mul(0x0101_0101_0101_0101) >> 56) as u32;
        let t3 = t2.wrapping_add(t2 >> 4) & 0x0f0f_0f0f_0f0f_0f0f;
        let b = (t3.wrapping_mul(0x0101_0101_0101_0101) >> 56) as u32;
        (a, b)
    }

    #[test]
    fn rewrites_canonical_swar_i64() {
        let mut func = make_swar_i64(false, false, None);
        assert_eq!(run(&mut func, true), 1);
        assert_eq!(count_op(&func, Opcode::Popcnt), 1);
        verify_function(&func, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();
    }

    #[test]
    fn rewrites_swar_i64_add_and_masked_variants() {
        let mut func = make_swar_i64(true, true, None);
        assert_eq!(run(&mut func, true), 1);
        assert_eq!(count_op(&func, Opcode::Popcnt), 1);
        verify_function(&func, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();
    }

    #[test]
    fn rewrites_canonical_swar_i32() {
        let mut func = make_swar_i32();
        assert_eq!(run(&mut func, true), 1);
        assert_eq!(count_op(&func, Opcode::Popcnt), 1);
        verify_function(&func, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();
    }

    #[test]
    fn skips_when_target_lacks_fast_popcnt() {
        let mut func = make_swar_i64(false, false, None);
        assert_eq!(run(&mut func, false), 0);
        assert_eq!(count_op(&func, Opcode::Popcnt), 0);
    }

    #[test]
    fn rejects_wrong_mask() {
        let mut func = make_swar_i64(false, false, Some(0x5555_5555_5555_5554u64 as i64));
        assert_eq!(run(&mut func, true), 0);
        assert_eq!(count_op(&func, Opcode::Popcnt), 0);
    }

    #[test]
    fn edge_cases_match_count_ones() {
        for &x in &[
            0u64,
            1,
            2,
            0x5555_5555_5555_5555,
            0xAAAA_AAAA_AAAA_AAAA,
            i64::MIN as u64,
            i64::MAX as u64,
            u64::MAX,
            0x8000_0000_0000_0001,
            0x0123_4567_89ab_cdef,
        ] {
            let want = x.count_ones();
            assert_eq!(eval_swar_i64(x), want, "x={x:#x}");
            assert_eq!(eval_swar_i64_variants(x), (want, want), "x={x:#x}");
        }
    }
}
