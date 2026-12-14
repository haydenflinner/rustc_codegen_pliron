//! PLIRON: post-register-allocation spill-reload folding.
//!
//! x86 ALU instructions can read one operand directly from memory. Regalloc
//! models every use as a register operand and materializes a spill reload as a
//! separate move; when that reload feeds exactly one read-only operand and the
//! reloaded register is provably dead after the instruction, `vcode` rewrites
//! the operand here to the spill slot and drops the reload.

use super::{Gpr, Inst, Xmm, external};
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

#[inline]
fn fold_xmm_rm(rm: &mut asm::XmmMem<Xmm, Gpr>, reg: Reg, mem: asm::Amode<Gpr>) -> bool {
    match rm {
        asm::XmmMem::Xmm(x) if x.to_reg() == reg => {
            *rm = asm::XmmMem::Mem(mem);
            true
        }
        _ => false,
    }
}

#[inline]
fn anymem_xmm_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X64_ANYMEM_XMM").as_deref() != Ok("0"))
}

#[inline]
fn reloadfold_cmp_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X64_RELOADFOLD_CMP").as_deref() != Ok("0"))
}

/// Fold `rm` in a binary compare (`cmp`/`ucomis*`) only when the other
/// register operand does not also read `reg`.
#[inline]
fn fold_cmp_rm(
    rm: &mut asm::GprMem<Gpr, Gpr>,
    other: Gpr,
    reg: Reg,
    mem: asm::Amode<Gpr>,
) -> bool {
    other.to_reg() != reg && fold_rm(rm, reg, mem)
}

#[inline]
fn fold_xmm_cmp_rm(
    rm: &mut asm::XmmMem<Xmm, Gpr>,
    other: Xmm,
    reg: Reg,
    mem: asm::Amode<Gpr>,
) -> bool {
    other.to_reg() != reg && fold_xmm_rm(rm, reg, mem)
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
    if reg.class() == regalloc2::RegClass::Float {
        if !anymem_xmm_enabled() {
            return false;
        }
        let mem = spill_amode(spill_offset);
        return match inst {
            I::addss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::addsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::subss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::subsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::mulss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::mulsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::divss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::divsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::minss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::minsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::maxss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::maxsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::sqrtss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::sqrtsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::ucomiss_a(i) => fold_xmm_cmp_rm(&mut i.xmm_m32, *i.xmm1.as_ref(), reg, mem),
            I::ucomisd_a(i) => fold_xmm_cmp_rm(&mut i.xmm_m64, *i.xmm1.as_ref(), reg, mem),
            I::cmpss_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::cmpsd_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::cvtss2sd_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::cvtsd2ss_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::cvtss2si_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::cvtss2si_aq(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::cvtsd2si_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::cvtsd2si_aq(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::cvttss2si_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::cvttss2si_aq(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::cvttsd2si_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::cvttsd2si_aq(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vaddss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vaddsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vsubss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vsubsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vmulss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vmulsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vdivss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vdivsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vminss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vminsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vmaxss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vmaxsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vsqrtss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vsqrtsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vucomiss_a(i) => fold_xmm_cmp_rm(&mut i.xmm_m32, *i.xmm2.as_ref(), reg, mem),
            I::vucomisd_a(i) => fold_xmm_cmp_rm(&mut i.xmm_m64, *i.xmm2.as_ref(), reg, mem),
            I::vcmpss_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vcmpsd_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vcvtss2sd_b(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vcvtsd2ss_b(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vcvtss2si_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vcvtss2si_aq(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vcvtsd2si_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vcvtsd2si_aq(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vcvttss2si_a(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vcvttss2si_aq(i) => fold_xmm_rm(&mut i.xmm_m32, reg, mem),
            I::vcvttsd2si_a(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vcvttsd2si_aq(i) => fold_xmm_rm(&mut i.xmm_m64, reg, mem),
            I::vaddps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vaddpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vsubps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vsubpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vmulps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vmulpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vdivps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vdivpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vminps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vminpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vmaxps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vmaxpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vsqrtps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vsqrtpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vcmpps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vcmppd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vandps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vandpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vandnps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vandnpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vorps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vorpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vxorps_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vxorpd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vaddps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vaddpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vsubps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vsubpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vmulps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vmulpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vdivps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vdivpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vminps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vminpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vmaxps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vmaxpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vsqrtps_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vsqrtpd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddq_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddsb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddsw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddusb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddusw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubq_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubsb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubsw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubusb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsubusw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpand_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpandn_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpor_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpxor_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpeqb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpeqw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpeqd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpeqq_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpgtb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpgtw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpgtd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpcmpgtq_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmullw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmulld_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmuldq_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmuludq_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmulhw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmulhuw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmulhrsw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpminsb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpminsw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpminsd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpminub_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpminuw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpminud_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmaxsb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmaxsw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmaxsd_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmaxub_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmaxuw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpmaxud_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpavgb_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpavgw_b(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpabsb_a(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpabsw_a(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpabsd_a(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsllw_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpslld_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsllq_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsrlw_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsrld_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsrlq_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsraw_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpsrad_c(i) => fold_xmm_rm(&mut i.xmm_m128, reg, mem),
            I::vpaddb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddq_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddsb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddsw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddusb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpaddusw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubq_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubsb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubsw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubusb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpsubusw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpand_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpandn_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpor_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpxor_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpeqb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpeqw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpeqd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpeqq_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpgtb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpgtw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpgtd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpcmpgtq_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmullw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmulld_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmuldq_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmuludq_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmulhw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmulhuw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpminsb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpminsw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpminsd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpminub_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpminuw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpminud_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmaxsb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmaxsw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmaxsd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmaxub_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmaxuw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpmaxud_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpavgb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpavgw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpabsb_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpabsw_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            I::vpabsd_y(i) => fold_xmm_rm(&mut i.xmm_m256, reg, mem),
            _ => false,
        };
    }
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
        // memory-capable operand is `rm` in either encoding. Guard against
        // `cmp reg, reg` so folding one side never leaves a read of `reg`.
        I::cmpb_rm(i) => fold_cmp_rm(&mut i.rm8, *i.r8.as_ref(), reg, mem),
        I::cmpw_rm(i) => fold_cmp_rm(&mut i.rm16, *i.r16.as_ref(), reg, mem),
        I::cmpl_rm(i) => fold_cmp_rm(&mut i.rm32, *i.r32.as_ref(), reg, mem),
        I::cmpq_rm(i) => fold_cmp_rm(&mut i.rm64, *i.r64.as_ref(), reg, mem),
        I::cmpb_mr(i) => fold_cmp_rm(&mut i.rm8, *i.r8.as_ref(), reg, mem),
        I::cmpw_mr(i) => fold_cmp_rm(&mut i.rm16, *i.r16.as_ref(), reg, mem),
        I::cmpl_mr(i) => fold_cmp_rm(&mut i.rm32, *i.r32.as_ref(), reg, mem),
        I::cmpq_mr(i) => fold_cmp_rm(&mut i.rm64, *i.r64.as_ref(), reg, mem),
        I::cmpb_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::cmpw_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::cmpw_mi_sxb(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::cmpl_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::cmpl_mi_sxb(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::cmpq_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::cmpq_mi_sxb(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::testb_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::testw_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::testl_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::testq_mi(i) if reloadfold_cmp_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::testb_mr(i) => {
            if i.r8.as_ref().to_reg() == reg
                && matches!(i.rm8, asm::GprMem::Gpr(g) if g.to_reg() == reg)
            {
                if reloadfold_cmp_enabled() {
                    *inst = asm::inst::cmpb_mi::new(asm::GprMem::Mem(mem), 0).into();
                    true
                } else {
                    false
                }
            } else {
                fold_test(&mut i.rm8, &mut i.r8, reg, mem)
            }
        }
        I::testw_mr(i) => {
            if i.r16.as_ref().to_reg() == reg
                && matches!(i.rm16, asm::GprMem::Gpr(g) if g.to_reg() == reg)
            {
                if reloadfold_cmp_enabled() {
                    *inst = asm::inst::cmpw_mi_sxb::new(asm::GprMem::Mem(mem), 0).into();
                    true
                } else {
                    false
                }
            } else {
                fold_test(&mut i.rm16, &mut i.r16, reg, mem)
            }
        }
        I::testl_mr(i) => {
            if i.r32.as_ref().to_reg() == reg
                && matches!(i.rm32, asm::GprMem::Gpr(g) if g.to_reg() == reg)
            {
                if reloadfold_cmp_enabled() {
                    *inst = asm::inst::cmpl_mi_sxb::new(asm::GprMem::Mem(mem), 0).into();
                    true
                } else {
                    false
                }
            } else {
                fold_test(&mut i.rm32, &mut i.r32, reg, mem)
            }
        }
        I::testq_mr(i) => {
            if i.r64.as_ref().to_reg() == reg
                && matches!(i.rm64, asm::GprMem::Gpr(g) if g.to_reg() == reg)
            {
                if reloadfold_cmp_enabled() {
                    *inst = asm::inst::cmpq_mi_sxb::new(asm::GprMem::Mem(mem), 0).into();
                    true
                } else {
                    false
                }
            } else {
                fold_test(&mut i.rm64, &mut i.r64, reg, mem)
            }
        }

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

        I::movsbw_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::movsbl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::movsbq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::movsww_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::movswl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::movswq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::movslq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::movzbw_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::movzbl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::movzbq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm8, reg, mem),
        I::movzww_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::movzwl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::movzwq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::bsfw_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::bsfl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::bsfq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::bsrw_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::bsrl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::bsrq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::tzcntw_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::tzcntl_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::tzcntq_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::lzcntw_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::lzcntl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::lzcntq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::popcntw_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm16, reg, mem),
        I::popcntl_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::popcntq_rm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::blsrl_vm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::blsrq_vm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::blsmskl_vm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::blsmskq_vm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::blsil_vm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::blsiq_vm(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::rorxl_rmi(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::rorxq_rmi(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::cvtsi2ssl_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::cvtsi2ssq_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::cvtsi2sdl_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::cvtsi2sdq_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::vcvtsi2ssl_b(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::vcvtsi2ssq_b(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::vcvtsi2sdl_b(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::vcvtsi2sdq_b(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::movd_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::movq_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),
        I::vmovd_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm32, reg, mem),
        I::vmovq_a(i) if anymem_xmm_enabled() => fold_rm(&mut i.rm64, reg, mem),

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
