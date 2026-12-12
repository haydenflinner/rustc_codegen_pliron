//! PLIRON X64_TWOADDR: fold a register-allocation copy feeding a
//! two-address integer instruction into a three-address `lea`.
//!
//! The shapes handled here are post-regalloc forms such as
//! `movq %a, %d; addq %b, %d` where the `add`'s tied read/write operand is
//! `%d`. When the arithmetic flags are provably dead (the caller performs
//! that scan), this is exactly `leaq (%a,%b), %d` with one fewer copy.

use super::args::Gpr;
use super::external::PairedGpr;
use super::Inst;
use crate::machinst::{CondFlagEffect, Writable};
use crate::Reg;
use cranelift_assembler_x64 as asm;

const XF_CF: u8 = 1;
const XF_ZF: u8 = 2;
const XF_SF: u8 = 4;
const XF_OF: u8 = 8;
const XF_PF: u8 = 16;
const XF_ALL: u8 = XF_CF | XF_ZF | XF_SF | XF_OF | XF_PF;

fn pair_regs(p: &PairedGpr) -> (Reg, Reg) {
    (p.read.to_reg(), p.write.to_reg().to_reg())
}

fn rw_gpr(g: &asm::Gpr<PairedGpr>) -> (Reg, Reg) {
    pair_regs(g.as_ref())
}

fn rw_gprmem(g: &asm::GprMem<PairedGpr, Gpr>) -> Option<(Reg, Reg)> {
    match g {
        asm::GprMem::Gpr(g) => Some(pair_regs(g)),
        asm::GprMem::Mem(_) => None,
    }
}

fn read_gprmem(g: &asm::GprMem<Gpr, Gpr>) -> Option<Reg> {
    match g {
        asm::GprMem::Gpr(g) => Some(g.to_reg()),
        asm::GprMem::Mem(_) => None,
    }
}

/// `(source, destination, is_full_64_bit_copy)` for the register moves
/// `Inst::gen_move` emits for a regalloc2 edit.
fn move_parts(inst: &Inst) -> Option<(Reg, Reg, bool)> {
    use asm::inst::Inst as A;
    let Inst::External { inst } = inst else {
        return None;
    };
    match inst {
        A::movl_mr(m) => match &m.rm32 {
            asm::GprMem::Gpr(dst) => Some((
                m.r32.as_ref().to_reg(),
                dst.to_reg().to_reg(),
                false,
            )),
            asm::GprMem::Mem(_) => None,
        },
        A::movq_mr(m) => match &m.rm64 {
            asm::GprMem::Gpr(dst) => Some((
                m.r64.as_ref().to_reg(),
                dst.to_reg().to_reg(),
                true,
            )),
            asm::GprMem::Mem(_) => None,
        },
        _ => None,
    }
}

fn amode_disp(base: Reg, disp: i32) -> asm::Amode<Gpr> {
    asm::Amode::ImmReg {
        base: Gpr::unwrap_new(base),
        simm32: asm::AmodeOffsetPlusKnownOffset {
            simm32: disp.into(),
            offset: None,
        },
        trap: None,
    }
}

fn amode_base_index(base: Reg, index: Reg, disp: i32, shift: u8) -> Option<asm::Amode<Gpr>> {
    // SIB index encoding 100b means no index unless REX.X selects r12; rsp
    // itself can never be an index. regalloc does not normally assign rsp to
    // a vreg, but fixed/pinned cases make it cheap to be exact here.
    if index.to_real_reg()?.hw_enc() == 4 {
        return None;
    }
    let index = Gpr::unwrap_new(index);
    Some(asm::Amode::ImmRegRegShift {
        base: Gpr::unwrap_new(base),
        index: asm::NonRspGpr::new(index),
        scale: asm::Scale::new(shift),
        simm32: disp.into(),
        trap: None,
    })
}

fn lea(bits: u8, dst: Reg, amode: asm::Amode<Gpr>) -> Inst {
    let dst = Writable::from_reg(dst);
    let inst = if bits == 32 {
        asm::inst::leal_rm::new(dst, amode).into()
    } else {
        asm::inst::leaq_rm::new(dst, amode).into()
    };
    Inst::External { inst }
}

fn lea_add_reg(bits: u8, dst: Reg, lhs: Reg, rhs: Reg) -> Option<Inst> {
    Some(lea(bits, dst, amode_base_index(lhs, rhs, 0, 0)?))
}

fn lea_add_imm(bits: u8, dst: Reg, base: Reg, imm: i32) -> Inst {
    lea(bits, dst, amode_disp(base, imm))
}

/// Rewrite a copy's destination register in an existing `lea` address to
/// the copy source. `lea` writes no flags, so unlike the ALU forms below
/// this substitution needs no dead-flags proof. It is exact because the
/// instruction overwrites the copy destination.
fn forward_copy_in_lea(
    bits: u8,
    dst: Reg,
    amode: &asm::Amode<Gpr>,
    msrc: Reg,
    mdst: Reg,
    mov64: bool,
) -> Option<Inst> {
    if bits == 64 && !mov64 {
        return None;
    }
    let mut amode = amode.clone();
    let mut used = false;
    match &mut amode {
        asm::Amode::ImmReg { base, .. } => {
            if base.to_reg() == mdst {
                *base.as_mut() = msrc;
                used = true;
            }
        }
        asm::Amode::ImmRegRegShift { base, index, .. } => {
            if base.to_reg() == mdst {
                *base.as_mut() = msrc;
                used = true;
            }
            if index.as_ref().to_reg() == mdst {
                // The SIB index field cannot encode rsp; a valid original
                // index does not imply the replacement is encodable.
                if msrc.to_real_reg()?.hw_enc() == 4 {
                    return None;
                }
                *index.as_mut() = Gpr::unwrap_new(msrc);
                used = true;
            }
        }
        asm::Amode::RipRelative { .. } => {}
    }
    used.then(|| lea(bits, dst, amode))
}

/// Recognize `mov` + two-address ALU and return the equivalent `lea`.
/// This function is dataflow-only; the caller must independently prove
/// the ALU instruction's flags dead.
pub(crate) fn fuse_ra_move(mov: &Inst, next: &Inst) -> Option<Inst> {
    use asm::inst::Inst as A;
    let (msrc, mdst, mov64) = move_parts(mov)?;
    if msrc == mdst {
        return None;
    }
    let Inst::External { inst } = next else {
        return None;
    };

    // A 32-bit operation zero-extends its result, so either move width is
    // exact before it. A 64-bit operation must have had a full-width copy:
    // `movl` would have zero-extended the input before the `addq`.
    let width_ok = |bits: u8| bits == 32 || mov64;
    let tied = |read: Reg, write: Reg, bits: u8| {
        (width_ok(bits) && read == mdst && write == mdst).then_some(())
    };

    match inst {
        // A copy feeding the base or index of a `lea` whose destination is
        // the copy destination can be forwarded into the address directly.
        // This covers flagless address arithmetic that the tied-ALU forms
        // below never see.
        A::leal_rm(i) => {
            let dst = i.r32.as_ref().to_reg().to_reg();
            if dst == mdst {
                return forward_copy_in_lea(32, mdst, &i.m32, msrc, mdst, mov64);
            }
            None
        }
        A::leaq_rm(i) => {
            let dst = i.r64.as_ref().to_reg().to_reg();
            if dst == mdst {
                return forward_copy_in_lea(64, mdst, &i.m64, msrc, mdst, mov64);
            }
            None
        }

        // addl/addq reg,reg in RM form: tied dst in `r*`, source in `rm*`.
        A::addl_rm(i) => {
            let (read, write) = rw_gpr(&i.r32);
            tied(read, write, 32)?;
            let rhs = read_gprmem(&i.rm32)?;
            (rhs != mdst).then(|| lea_add_reg(32, mdst, msrc, rhs))?
        }
        A::addq_rm(i) => {
            let (read, write) = rw_gpr(&i.r64);
            tied(read, write, 64)?;
            let rhs = read_gprmem(&i.rm64)?;
            (rhs != mdst).then(|| lea_add_reg(64, mdst, msrc, rhs))?
        }
        // The MR encoding of the same register operation occasionally
        // appears through handcrafted sequences: tied dst in `rm*`.
        A::addl_mr(i) => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            let rhs = i.r32.as_ref().to_reg();
            (rhs != mdst).then(|| lea_add_reg(32, mdst, msrc, rhs))?
        }
        A::addq_mr(i) => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            let rhs = i.r64.as_ref().to_reg();
            (rhs != mdst).then(|| lea_add_reg(64, mdst, msrc, rhs))?
        }

        // add/sub by immediate. For sub, negate without overflow; in
        // particular `i32::MIN` has no positive displacement equivalent.
        A::addl_mi(i) => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            Some(lea_add_imm(32, mdst, msrc, i.imm32.value().cast_signed()))
        }
        A::addl_mi_sxb(i) => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            Some(lea_add_imm(32, mdst, msrc, i32::from(i.imm8.value())))
        }
        A::addq_mi_sxl(i) => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            Some(lea_add_imm(64, mdst, msrc, i.imm32.value()))
        }
        A::addq_mi_sxb(i) => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            Some(lea_add_imm(64, mdst, msrc, i32::from(i.imm8.value())))
        }
        A::subl_mi(i) => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            let disp = i.imm32.value().cast_signed().checked_neg()?;
            Some(lea_add_imm(32, mdst, msrc, disp))
        }
        A::subl_mi_sxb(i) => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            Some(lea_add_imm(32, mdst, msrc, -i32::from(i.imm8.value())))
        }
        A::subq_mi_sxl(i) => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            let disp = i.imm32.value().checked_neg()?;
            Some(lea_add_imm(64, mdst, msrc, disp))
        }
        A::subq_mi_sxb(i) => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            Some(lea_add_imm(64, mdst, msrc, -i32::from(i.imm8.value())))
        }

        // x*2 is base=x,index=x,scale=1 (the doubled index supplies the
        // factor of two). The current assembler Amode type always has a
        // base register, so it cannot represent the no-base x*4/x*8 forms;
        // do not attempt shifts by two or three here.
        A::shll_m1(i) => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            Some(lea(
                32,
                mdst,
                amode_base_index(msrc, msrc, 0, 0)?,
            ))
        }
        A::shlq_m1(i) => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            Some(lea(
                64,
                mdst,
                amode_base_index(msrc, msrc, 0, 0)?,
            ))
        }
        A::shll_mi(i) if i.imm8.value() == 1 => {
            let (read, write) = rw_gprmem(&i.rm32)?;
            tied(read, write, 32)?;
            Some(lea(
                32,
                mdst,
                amode_base_index(msrc, msrc, 0, 0)?,
            ))
        }
        A::shlq_mi(i) if i.imm8.value() == 1 => {
            let (read, write) = rw_gprmem(&i.rm64)?;
            tied(read, write, 64)?;
            Some(lea(
                64,
                mdst,
                amode_base_index(msrc, msrc, 0, 0)?,
            ))
        }
        _ => None,
    }
}

fn int_width_mnemonic<'a>(mn: &'a str, stem: &str) -> bool {
    mn.strip_prefix(stem)
        .is_some_and(|s| matches!(s, "b" | "w" | "l" | "q"))
}

fn effect(reads: u8, writes: u8) -> CondFlagEffect {
    CondFlagEffect::classified(XF_ALL, reads, writes)
}

fn unknown() -> CondFlagEffect {
    // Even when the effect is unknown, x64's valid-bit mask is known; the
    // scan uses it for the initial producer before consulting `unknown`.
    CondFlagEffect {
        valid: XF_ALL,
        reads: 0,
        writes: 0,
        unknown: true,
    }
}

/// Conservative EFLAGS effect used by the dead-flag scan. This is not a
/// complete x86 decoder: anything doubtful returns `unknown`, which only
/// loses the optimization. In particular, flag readers are always unsafe
/// to cross, while partial writers are tracked by bit.
pub(crate) fn cond_flag_effect(inst: &Inst) -> CondFlagEffect {
    match inst {
        // Direct unconditional control flow ends any in-block implicit flag
        // chain and does not itself read flags.
        Inst::JmpKnown { .. } | Inst::Rets { .. } => effect(0, 0),
        Inst::External { inst } => {
            let mn = inst.mnemonic();
            let mn = mn.as_ref();

            // Flag readers first: `cmov`/`set` preserve flags but consume
            // them, and `adc`/`sbb` rotate-in carries. Overapproximate the
            // exact bits they read; rejecting a fold is always safe.
            if mn.starts_with("cmov")
                || mn.starts_with("set")
                || int_width_mnemonic(mn, "adc")
                || int_width_mnemonic(mn, "sbb")
                || int_width_mnemonic(mn, "rcl")
                || int_width_mnemonic(mn, "rcr")
                || mn.starts_with("pushf")
                || mn == "lahf"
            {
                return effect(XF_ALL, 0);
            }

            // Conditional branches are readers. Plain `jmp` is neutral, but
            // the block scan also handles terminators explicitly.
            if mn.starts_with('j') && mn != "jmp" && mn != "jmpq" {
                return effect(XF_ALL, 0);
            }

            // Instructions that overwrite all status bits relevant to x64
            // condition codes. Use exact integer-width suffixes so SSE names
            // such as `addss`/`xorps` are not mistaken for EFLAGS writers.
            for stem in ["add", "sub", "cmp", "test", "and", "or", "xor", "neg"] {
                if int_width_mnemonic(mn, stem) {
                    return effect(0, XF_ALL);
                }
            }

            // inc/dec preserve CF but overwrite the other arithmetic flags.
            if int_width_mnemonic(mn, "inc") || int_width_mnemonic(mn, "dec") {
                return effect(0, XF_ZF | XF_SF | XF_OF | XF_PF);
            }
            // CF-only mutations do not make the other candidate bits dead.
            if mn == "clc" || mn == "stc" {
                return effect(0, XF_CF);
            }
            // `cmc` both consumes and replaces CF.
            if mn == "cmc" {
                return effect(XF_CF, XF_CF);
            }
            if mn == "sahf" || mn == "popf" || mn.starts_with("popf") {
                return effect(0, XF_CF | XF_ZF | XF_SF | XF_PF);
            }

            // Common instructions that neither read nor write EFLAGS. All
            // x86 `mov*` forms are flag-neutral (including movs/movsx/movzx);
            // `cmov` was handled above. `not` is the one integer unary op
            // that leaves flags untouched.
            if mn.starts_with("mov")
                || int_width_mnemonic(mn, "lea")
                || mn.starts_with("nop")
                || mn.starts_with("prefetch")
                || int_width_mnemonic(mn, "not")
                || int_width_mnemonic(mn, "xchg")
                || int_width_mnemonic(mn, "bswap")
                || matches!(mn, "pause" | "mfence" | "lfence" | "sfence" | "jmp" | "jmpq")
            {
                return effect(0, 0);
            }

            // AVX/VEX instructions generally do not affect the integer
            // EFLAGS bits. The exceptions relevant here are the explicit
            // flag-writing comparisons/tests.
            if mn.starts_with('v')
                && !mn.contains("test")
                && !mn.starts_with("vcomis")
                && !mn.starts_with("vucomis")
            {
                return effect(0, 0);
            }

            // Lock-prefixed arithmetic and bit operations, shifts, scans,
            // popcnt, multiplication/division, calls and all pseudoinst
            // sequences remain unknown: stop the scan rather than risk a
            // live flag consumer.
            unknown()
        }
        _ => unknown(),
    }
}

