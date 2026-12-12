//! PLIRON: post-register-allocation spill-reload folding.
//!
//! x86 ALU instructions can read one operand directly from memory. Regalloc
//! models every use as a register operand and materializes a spill reload as a
//! separate move; when that reload feeds exactly one read-only operand and the
//! reloaded register is provably dead after the instruction, `vcode` rewrites
//! the operand here to the spill slot and drops the reload.

use super::{external, Gpr, Inst};
use crate::machinst::Reg;
use cranelift_assembler_x64 as asm;

fn spill_amode(simm32: i32) -> asm::Amode<Gpr> {
    asm::Amode::ImmReg {
        base: Gpr::RSP,
        simm32: asm::AmodeOffsetPlusKnownOffset {
            simm32: simm32.into(),
            offset: Some(external::offsets::KEY_SPILL_OFFSET),
        },
        trap: None,
    }
}

#[inline]
fn fold_rm(rm: &mut asm::GprMem<Gpr, Gpr>, reg: Reg, mem: asm::Amode<Gpr>) -> bool {
    match rm {
        asm::GprMem::Gpr(g) if g.to_reg() == reg => {
            *rm = asm::GprMem::Mem(mem);
            true
        }
        _ => false,
    }
}

/// `test` is commutative, so a spilled register in the encoding's register
/// operand can move to the r/m operand by swapping the two register operands.
#[inline]
fn fold_test(
    rm: &mut asm::GprMem<Gpr, Gpr>,
    r: &mut asm::Gpr<Gpr>,
    reg: Reg,
    mem: asm::Amode<Gpr>,
) -> bool {
    if fold_rm(rm, reg, mem) {
        return true;
    }
    if r.as_ref().to_reg() != reg {
        return false;
    }
    let asm::GprMem::Gpr(other) = *rm else {
        return false;
    };
    *rm = asm::GprMem::Mem(mem);
    *r = asm::Gpr::new(other);
    true
}

/// Fold one source of a two-register `lea` by converting it to the
/// two-address `add` that x64 emission would have used when the destination
/// aliases the other source. This relies on Cranelift's flags discipline:
/// `emit_lea` already makes exactly this substitution whenever the
/// destination aliases either input, so the instruction never carries a
/// requirement to preserve flags.
#[inline]
fn fold_lea(
    dst: asm::Gpr<super::WritableGpr>,
    addr: asm::Amode<Gpr>,
    reg: Reg,
    _mem: asm::Amode<Gpr>,
) -> Option<super::WritableGpr> {
    let asm::Amode::ImmRegRegShift {
        base,
        index,
        scale: asm::Scale::One,
        simm32,
        trap: None,
    } = addr
    else {
        return None;
    };
    if simm32.value() != 0 {
        return None;
    }
    let dst_gpr = dst.as_ref().to_reg();
    let other = if base.to_reg() == reg && *index.as_ref() == dst_gpr {
        true
    } else if index.as_ref().to_reg() == reg && base == dst_gpr {
        true
    } else {
        false
    };
    other.then(|| *dst.as_ref())
}

/// Rewrite `reg` to a spill-slot memory operand in one of the integer ALU
/// instructions whose r/m operand is read-only. Returns false without any
/// mutation when the instruction shape does not qualify.
pub(crate) fn fold_reload_operand(inst: &mut Inst, reg: Reg, spill_offset: i32) -> bool {
    use asm::inst::Inst as I;
    let Inst::External { inst } = inst else {
        return false;
    };
    if reg.class() != regalloc2::RegClass::Int {
        return false;
    }
    let mem = spill_amode(spill_offset);
    match inst {
        // Two-address integer ALU: the r/m operand is read-only.
        I::addb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::addw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::addl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::addq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::leal_rm(i) => {
            let rewrite = fold_lea(i.r32, i.m32, reg, mem);
            if let Some(dst) = rewrite {
                *inst = asm::inst::addl_rm::new(dst, asm::GprMem::Mem(mem)).into();
            }
            rewrite.is_some()
        }
        I::leaq_rm(i) => {
            let rewrite = fold_lea(i.r64, i.m64, reg, mem);
            if let Some(dst) = rewrite {
                *inst = asm::inst::addq_rm::new(dst, asm::GprMem::Mem(mem)).into();
            }
            rewrite.is_some()
        }
        I::adcb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::adcw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::adcl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::adcq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::andb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::andw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::andl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::andq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::orb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::orw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::orl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::orq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::sbbb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::sbbw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::sbbl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::sbbq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::subb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::subw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::subl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::subq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::xorb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::xorw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::xorl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::xorq_rm(i) => fold_rm(&mut i.rm64, reg, mem),

        // Comparisons read both operands. Both directions are covered: the
        // memory-capable operand is `rm` in either encoding.
        I::cmpb_rm(i) => fold_rm(&mut i.rm8, reg, mem),
        I::cmpw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmpl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmpq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmpb_mr(i) => fold_rm(&mut i.rm8, reg, mem),
        I::cmpw_mr(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmpl_mr(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmpq_mr(i) => fold_rm(&mut i.rm64, reg, mem),
        I::testb_mr(i) => fold_test(&mut i.rm8, &mut i.r8, reg, mem),
        I::testw_mr(i) => fold_test(&mut i.rm16, &mut i.r16, reg, mem),
        I::testl_mr(i) => fold_test(&mut i.rm32, &mut i.r32, reg, mem),
        I::testq_mr(i) => fold_test(&mut i.rm64, &mut i.r64, reg, mem),

        // Conditional moves read their r/m source (the destination is a
        // tied read/write operand and is checked separately by the caller).
        I::cmovaw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovaew_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovbw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovbew_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovew_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovgw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovgew_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovlw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovlew_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovnew_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovnow_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovnpw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovnsw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovow_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovpw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmovsw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::cmoval_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovael_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovbl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovbel_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovel_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovgl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovgel_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovll_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovlel_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovnel_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovnol_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovnpl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovnsl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovol_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovpl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovsl_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::cmovaq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovaeq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovbq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovbeq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmoveq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovgq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovgeq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovlq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovleq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovneq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovnoq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovnpq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovnsq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovoq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovpq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::cmovsq_rm(i) => fold_rm(&mut i.rm64, reg, mem),

        // Multiplies with a read-only r/m multiplicand.
        I::mulb_m(i) => fold_rm(&mut i.rm8, reg, mem),
        I::mulw_m(i) => fold_rm(&mut i.rm16, reg, mem),
        I::mull_m(i) => fold_rm(&mut i.rm32, reg, mem),
        I::mulq_m(i) => fold_rm(&mut i.rm64, reg, mem),
        I::imulb_m(i) => fold_rm(&mut i.rm8, reg, mem),
        I::imulw_m(i) => fold_rm(&mut i.rm16, reg, mem),
        I::imull_m(i) => fold_rm(&mut i.rm32, reg, mem),
        I::imulq_m(i) => fold_rm(&mut i.rm64, reg, mem),
        I::imulw_rm(i) => fold_rm(&mut i.rm16, reg, mem),
        I::imull_rm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::imulq_rm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::imulw_rmi(i) => fold_rm(&mut i.rm16, reg, mem),
        I::imull_rmi(i) => fold_rm(&mut i.rm32, reg, mem),
        I::imulq_rmi_sxl(i) => fold_rm(&mut i.rm64, reg, mem),
        I::imulw_rmi_sxb(i) => fold_rm(&mut i.rm16, reg, mem),
        I::imull_rmi_sxb(i) => fold_rm(&mut i.rm32, reg, mem),
        I::imulq_rmi_sxb(i) => fold_rm(&mut i.rm64, reg, mem),
        I::mulxl_rvm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::mulxq_rvm(i) => fold_rm(&mut i.rm64, reg, mem),

        // BMI/BMI2 three-register forms with a read-only r/m operand.
        I::andnl_rvm(i) => fold_rm(&mut i.rm32, reg, mem),
        I::andnq_rvm(i) => fold_rm(&mut i.rm64, reg, mem),
        I::bzhil_rmv(i) => fold_rm(&mut i.rm32, reg, mem),
        I::bzhiq_rmv(i) => fold_rm(&mut i.rm64, reg, mem),
        I::shlxl_rmv(i) => fold_rm(&mut i.rm32, reg, mem),
        I::shlxq_rmv(i) => fold_rm(&mut i.rm64, reg, mem),
        I::shrxl_rmv(i) => fold_rm(&mut i.rm32, reg, mem),
        I::shrxq_rmv(i) => fold_rm(&mut i.rm64, reg, mem),
        I::sarxl_rmv(i) => fold_rm(&mut i.rm32, reg, mem),
        I::sarxq_rmv(i) => fold_rm(&mut i.rm64, reg, mem),
        _ => false,
    }
}
