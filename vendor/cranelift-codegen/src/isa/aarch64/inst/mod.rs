//! This module defines aarch64-specific machine instruction types.

use crate::binemit::{Addend, CodeOffset, Reloc};
use crate::ir::types::{F16, F32, F64, F128, I8, I8X16, I16, I32, I64, I128};
use crate::ir::{MemFlagsData, Type, types};
use crate::isa::{CallConv, FunctionAlignment};
use crate::machinst::*;
use crate::{CodegenError, CodegenResult, settings};

use crate::machinst::{PrettyPrint, Reg, RegClass, Writable};

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;
use core::slice;
use smallvec::{SmallVec, smallvec};

pub(crate) mod regs;
pub use self::regs::*;
pub mod imms;
pub use self::imms::*;
pub mod args;
pub use self::args::*;
pub mod emit;
pub(crate) use self::emit::*;
use crate::isa::aarch64::abi::AArch64MachineDeps;

pub(crate) mod unwind;

#[cfg(test)]
mod emit_tests;

//=============================================================================
// Instructions (top level): definition

pub use crate::isa::aarch64::lower::isle::generated_code::{
    ALUOp, ALUOp3, AMode, APIKey, AtomicRMWLoopOp, AtomicRMWOp, BfmOp, BitOp, BranchTargetType,
    FPUOp1, FPUOp2, FPUOp3, FpuRoundMode, FpuToIntOp, IntToFpuOp, LoadPostOp, MInst as Inst, MoveWideOp, StorePostOp,
    VecALUModOp, VecALUOp, VecCryptoOp, VecExtendOp, VecLanesOp, VecMisc2, VecPairOp, VecRRLongOp,
    VecRRNarrowOp, VecRRPairLongOp, VecRRRLongModOp, VecRRRLongOp, VecShiftImmModOp, VecShiftImmOp,
};

/// A floating-point unit (FPU) operation with two args, a register and an immediate.
#[derive(Copy, Clone, Debug)]
pub enum FPUOpRI {
    /// Unsigned right shift. Rd = Rn << #imm
    UShr32(FPURightShiftImm),
    /// Unsigned right shift. Rd = Rn << #imm
    UShr64(FPURightShiftImm),
}

/// A floating-point unit (FPU) operation with two args, a register and
/// an immediate that modifies its dest (so takes that input value as a
/// separate virtual register).
#[derive(Copy, Clone, Debug)]
pub enum FPUOpRIMod {
    /// Shift left and insert. Rd |= Rn << #imm
    Sli32(FPULeftShiftImm),
    /// Shift left and insert. Rd |= Rn << #imm
    Sli64(FPULeftShiftImm),
}

impl BfmOp {
    /// Get the assembly mnemonic for this opcode.
    pub fn op_str(&self) -> &'static str {
        match self {
            BfmOp::UBfm => "ubfm",
            BfmOp::SBfm => "sbfm",
        }
    }
}

impl BitOp {
    /// Get the assembly mnemonic for this opcode.
    pub fn op_str(&self) -> &'static str {
        match self {
            BitOp::RBit => "rbit",
            BitOp::Clz => "clz",
            BitOp::Cls => "cls",
            BitOp::Rev16 => "rev16",
            BitOp::Rev32 => "rev32",
            BitOp::Rev64 => "rev64",
        }
    }
}

/// Additional information for `return_call[_ind]` instructions, left out of
/// line to lower the size of the `Inst` enum.
#[derive(Clone, Debug)]
pub struct ReturnCallInfo<T> {
    /// Where this call is going to
    pub dest: T,
    /// Arguments to the call instruction.
    pub uses: CallArgList,
    /// The size of the new stack frame's stack arguments. This is necessary
    /// for copying the frame over our current frame. It must already be
    /// allocated on the stack.
    pub new_stack_arg_size: u32,
    /// API key to use to restore the return address, if any.
    pub key: Option<APIKey>,
    /// Whether pointer-auth return addresses are signed even without frame setup.
    pub sign_return_address_all: bool,
    /// PLIRON: FASTCC (`machinst/abi.rs`) — the registers the callee may
    /// write before it returns, when it is a direct call to a function
    /// compiled earlier in this object whose set was recorded; `None`
    /// otherwise. The callee returns to this function's caller, so its
    /// writes belong to this function's own set.
    pub pliron_clobbers: Option<regalloc2::PRegSet>,
    /// PLIRON: the call's calling convention (`PLIRON_SIBCALL_IND`) —
    /// `collect_operands` picks the indirect target's pinned register
    /// from it.
    pub call_conv: CallConv,
}

// PLIRON: whether a spilled GOT-load vreg is re-materialized
// (`adrp`+GOT-`ldr`) at its reloads. Default off (exclusion flipped
// default-on in 8d1d4a80 — the reload is then a single spill `ldr`,
// strictly cheaper than the two-instruction memory-loading remat it
// replaces); `PLIRON_REMATGOT=1` restores upstream remat.
fn remat_got() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_REMATGOT").as_deref() == Ok("1"))
}

fn count_zero_half_words(mut value: u64, num_half_words: u8) -> usize {
    let mut count = 0;
    for _ in 0..num_half_words {
        if value & 0xffff == 0 {
            count += 1;
        }
        value >>= 16;
    }

    count
}

impl Inst {
    /// Create an instruction that loads a constant, using one of several options (MOVZ, MOVN,
    /// logical immediate, or constant pool).
    pub fn load_constant(rd: Writable<Reg>, value: u64) -> SmallVec<[Inst; 4]> {
        // NB: this is duplicated in `lower/isle.rs` and `inst.isle` right now,
        // if modifications are made here before this is deleted after moving to
        // ISLE then those locations should be updated as well.

        if let Some(imm) = MoveWideConst::maybe_from_u64(value) {
            // 16-bit immediate (shifted by 0, 16, 32 or 48 bits) in MOVZ
            smallvec![Inst::MovWide {
                op: MoveWideOp::MovZ,
                rd,
                imm,
                size: OperandSize::Size64
            }]
        } else if let Some(imm) = MoveWideConst::maybe_from_u64(!value) {
            // 16-bit immediate (shifted by 0, 16, 32 or 48 bits) in MOVN
            smallvec![Inst::MovWide {
                op: MoveWideOp::MovN,
                rd,
                imm,
                size: OperandSize::Size64
            }]
        } else if let Some(imml) = ImmLogic::maybe_from_u64(value, I64) {
            // Weird logical-instruction immediate in ORI using zero register
            smallvec![Inst::AluRRImmLogic {
                alu_op: ALUOp::Orr,
                size: OperandSize::Size64,
                rd,
                rn: zero_reg(),
                imml,
            }]
        } else {
            let mut insts = smallvec![];

            // If the top 32 bits are zero, use 32-bit `mov` operations.
            let (num_half_words, size, negated) = if value >> 32 == 0 {
                (2, OperandSize::Size32, (!value << 32) >> 32)
            } else {
                (4, OperandSize::Size64, !value)
            };

            // If the number of 0xffff half words is greater than the number of 0x0000 half words
            // it is more efficient to use `movn` for the first instruction.
            let first_is_inverted = count_zero_half_words(negated, num_half_words)
                > count_zero_half_words(value, num_half_words);

            // Either 0xffff or 0x0000 half words can be skipped, depending on the first
            // instruction used.
            let ignored_halfword = if first_is_inverted { 0xffff } else { 0 };

            let halfwords: SmallVec<[_; 4]> = (0..num_half_words)
                .filter_map(|i| {
                    let imm16 = (value >> (16 * i)) & 0xffff;
                    if imm16 == ignored_halfword {
                        None
                    } else {
                        Some((i, imm16))
                    }
                })
                .collect();

            let mut prev_result = None;
            for (i, imm16) in halfwords {
                let shift = i * 16;

                if let Some(rn) = prev_result {
                    let imm = MoveWideConst::maybe_with_shift(imm16 as u16, shift).unwrap();
                    insts.push(Inst::MovK { rd, rn, imm, size });
                } else {
                    if first_is_inverted {
                        let imm =
                            MoveWideConst::maybe_with_shift(((!imm16) & 0xffff) as u16, shift)
                                .unwrap();
                        insts.push(Inst::MovWide {
                            op: MoveWideOp::MovN,
                            rd,
                            imm,
                            size,
                        });
                    } else {
                        let imm = MoveWideConst::maybe_with_shift(imm16 as u16, shift).unwrap();
                        insts.push(Inst::MovWide {
                            op: MoveWideOp::MovZ,
                            rd,
                            imm,
                            size,
                        });
                    }
                }

                prev_result = Some(rd.to_reg());
            }

            assert!(prev_result.is_some());

            insts
        }
    }

    /// Generic constructor for a load (zero-extending where appropriate).
    pub fn gen_load(into_reg: Writable<Reg>, mem: AMode, ty: Type, flags: MemFlagsData) -> Inst {
        match ty {
            I8 => Inst::ULoad8 {
                rd: into_reg,
                mem,
                flags,
            },
            I16 => Inst::ULoad16 {
                rd: into_reg,
                mem,
                flags,
            },
            I32 => Inst::ULoad32 {
                rd: into_reg,
                mem,
                flags,
            },
            I64 => Inst::ULoad64 {
                rd: into_reg,
                mem,
                flags,
            },
            _ => {
                if ty.is_vector() || ty.is_float() {
                    let bits = ty_bits(ty);
                    let rd = into_reg;

                    match bits {
                        128 => Inst::FpuLoad128 { rd, mem, flags },
                        64 => Inst::FpuLoad64 { rd, mem, flags },
                        32 => Inst::FpuLoad32 { rd, mem, flags },
                        16 => Inst::FpuLoad16 { rd, mem, flags },
                        _ => unimplemented!("gen_load({})", ty),
                    }
                } else {
                    unimplemented!("gen_load({})", ty);
                }
            }
        }
    }

    /// Generic constructor for a store.
    pub fn gen_store(mem: AMode, from_reg: Reg, ty: Type, flags: MemFlagsData) -> Inst {
        match ty {
            I8 => Inst::Store8 {
                rd: from_reg,
                mem,
                flags,
            },
            I16 => Inst::Store16 {
                rd: from_reg,
                mem,
                flags,
            },
            I32 => Inst::Store32 {
                rd: from_reg,
                mem,
                flags,
            },
            I64 => Inst::Store64 {
                rd: from_reg,
                mem,
                flags,
            },
            _ => {
                if ty.is_vector() || ty.is_float() {
                    let bits = ty_bits(ty);
                    let rd = from_reg;

                    match bits {
                        128 => Inst::FpuStore128 { rd, mem, flags },
                        64 => Inst::FpuStore64 { rd, mem, flags },
                        32 => Inst::FpuStore32 { rd, mem, flags },
                        16 => Inst::FpuStore16 { rd, mem, flags },
                        _ => unimplemented!("gen_store({})", ty),
                    }
                } else {
                    unimplemented!("gen_store({})", ty);
                }
            }
        }
    }

    /// Zero- or sign-extend `from_reg` as described by `op` into a `to`-sized result.
    pub fn gen_extend(to_reg: Writable<Reg>, from_reg: Reg, op: ExtendOp, to: OperandSize) -> Inst {
        assert!(op.from_bits() < to.bits());

        let bfm = |size, bfm_op| Inst::BitfieldMove {
            size,
            bfm_op,
            rd: to_reg,
            rn: from_reg,
            immr: UImm6::maybe_from_u8(0).unwrap(),
            imms: UImm6::maybe_from_u8(op.from_bits() - 1).unwrap(),
        };

        match op {
            // A 32-bit move zeroes the upper half of the destination.
            ExtendOp::UXTW => Inst::Mov {
                size: OperandSize::Size32,
                rd: to_reg,
                rm: from_reg,
            },
            // 32-bit UBFM already zeroes the upper half, so it's equivalent to the
            // 64-bit form; using it preserves the encoding emitted previously.
            ExtendOp::UXTB | ExtendOp::UXTH => bfm(OperandSize::Size32, BfmOp::UBfm),
            // SBFM must run at the destination width to sign-fill it.
            ExtendOp::SXTB | ExtendOp::SXTH | ExtendOp::SXTW => bfm(to, BfmOp::SBfm),
            // These cases are excluded by the assertion above.
            ExtendOp::UXTX | ExtendOp::SXTX => unreachable!(),
        }
    }

    /// What type does this load or store instruction access in memory? When
    /// uimm12 encoding is used, the size of this type is the amount that
    /// immediate offsets are scaled by.
    pub fn mem_type(&self) -> Option<Type> {
        match self {
            Inst::ULoad8 { .. } => Some(I8),
            Inst::SLoad8 { .. } => Some(I8),
            Inst::ULoad16 { .. } => Some(I16),
            Inst::SLoad16 { .. } => Some(I16),
            Inst::ULoad32 { .. } => Some(I32),
            Inst::SLoad32 { .. } => Some(I32),
            Inst::ULoad64 { .. } => Some(I64),
            Inst::FpuLoad16 { .. } => Some(F16),
            Inst::FpuLoad32 { .. } => Some(F32),
            Inst::FpuLoad64 { .. } => Some(F64),
            Inst::FpuLoad128 { .. } => Some(I8X16),
            Inst::Store8 { .. } => Some(I8),
            Inst::Store16 { .. } => Some(I16),
            Inst::Store32 { .. } => Some(I32),
            Inst::Store64 { .. } => Some(I64),
            Inst::FpuStore16 { .. } => Some(F16),
            Inst::FpuStore32 { .. } => Some(F32),
            Inst::FpuStore64 { .. } => Some(F64),
            Inst::FpuStore128 { .. } => Some(I8X16),
            Inst::LoadPost { op, .. } => Some(match op {
                LoadPostOp::ULoad8 | LoadPostOp::SLoad8 => I8,
                LoadPostOp::ULoad16 | LoadPostOp::SLoad16 => I16,
                LoadPostOp::ULoad32 | LoadPostOp::SLoad32 => I32,
                LoadPostOp::ULoad64 => I64,
                LoadPostOp::FpuLoad16 => F16,
                LoadPostOp::FpuLoad32 => F32,
                LoadPostOp::FpuLoad64 => F64,
                LoadPostOp::FpuLoad128 => I8X16,
            }),
            Inst::StorePost { op, .. } => Some(match op {
                StorePostOp::Store8 => I8,
                StorePostOp::Store16 => I16,
                StorePostOp::Store32 => I32,
                StorePostOp::Store64 => I64,
                StorePostOp::FpuStore16 => F16,
                StorePostOp::FpuStore32 => F32,
                StorePostOp::FpuStore64 => F64,
                StorePostOp::FpuStore128 => I8X16,
            }),
            _ => None,
        }
    }
}

//=============================================================================
// Instructions: get_regs

fn memarg_operands(memarg: &mut AMode, collector: &mut impl OperandVisitor) {
    match memarg {
        AMode::Unscaled { rn, .. } | AMode::UnsignedOffset { rn, .. } => {
            collector.reg_use(rn);
        }
        AMode::RegReg { rn, rm, .. }
        | AMode::RegScaled { rn, rm, .. }
        | AMode::RegScaledExtended { rn, rm, .. }
        | AMode::RegExtended { rn, rm, .. } => {
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        AMode::Label { .. } => {}
        AMode::SPPreIndexed { .. } | AMode::SPPostIndexed { .. } => {}
        AMode::FPOffset { .. } | AMode::IncomingArg { .. } => {}
        AMode::SPOffset { .. } | AMode::SlotOffset { .. } => {}
        AMode::RegOffset { rn, .. } => {
            collector.reg_use(rn);
        }
        // Created post-allocation: the writeback def is implied to be
        // `rn` itself, so only the use is declared.
        AMode::PostIndex { rn, .. } => {
            collector.reg_use(rn);
        }
        AMode::Const { .. } => {}
    }
}

fn pairmemarg_operands(pairmemarg: &mut PairAMode, collector: &mut impl OperandVisitor) {
    match pairmemarg {
        PairAMode::SignedOffset { reg, .. } => {
            collector.reg_use(reg);
        }
        PairAMode::PostIndex { reg, .. } => {
            collector.reg_use(reg);
        }
        PairAMode::SPPreIndexed { .. } | PairAMode::SPPostIndexed { .. } => {}
    }
}

/// PLIRON: `PLIRON_A64_ATOMFREE` (default on, `=0` off): the LL/SC loop
/// pseudo-instructions `AtomicRMWLoop` and `AtomicCASLoop` take allocated
/// registers instead of the fixed callee-saved x24-x28.
pub(crate) fn pliron_a64_atomfree() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_A64_ATOMFREE").as_deref() != Ok("0"))
}

fn aarch64_get_operands(inst: &mut Inst, collector: &mut impl OperandVisitor) {
    match inst {
        Inst::AluRRR { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::AluRRRR { rd, rn, rm, ra, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
            collector.reg_use(ra);
        }
        Inst::AluRRImm12 { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::AluRRImmLogic { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::AluRRImmShift { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::AluRRRShift { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::AluRRRExtend { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::BitRR { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::ULoad8 { rd, mem, .. }
        | Inst::SLoad8 { rd, mem, .. }
        | Inst::ULoad16 { rd, mem, .. }
        | Inst::SLoad16 { rd, mem, .. }
        | Inst::ULoad32 { rd, mem, .. }
        | Inst::SLoad32 { rd, mem, .. }
        | Inst::ULoad64 { rd, mem, .. } => {
            collector.reg_def(rd);
            memarg_operands(mem, collector);
        }
        Inst::Store8 { rd, mem, .. }
        | Inst::Store16 { rd, mem, .. }
        | Inst::Store32 { rd, mem, .. }
        | Inst::Store64 { rd, mem, .. } => {
            collector.reg_use(rd);
            memarg_operands(mem, collector);
        }
        Inst::LoadPost {
            rd, rwb, rn, ..
        } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_reuse_def(rwb, 1); // `rwb` == `rn` (operand 1).
        }
        Inst::StorePost {
            rt, rwb, rn, ..
        } => {
            collector.reg_use(rt);
            collector.reg_use(rn);
            collector.reg_reuse_def(rwb, 1); // `rwb` == `rn` (operand 1).
        }
        Inst::StoreP64 { rt, rt2, mem, .. } => {
            collector.reg_use(rt);
            collector.reg_use(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::LoadP64 { rt, rt2, mem, .. } => {
            collector.reg_def(rt);
            collector.reg_def(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::StoreP32 { rt, rt2, mem, .. } => {
            collector.reg_use(rt);
            collector.reg_use(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::LoadP32 { rt, rt2, mem, .. } => {
            collector.reg_def(rt);
            collector.reg_def(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::Mov { rd, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rm);
        }
        Inst::MovFromPReg { rd, rm } => {
            debug_assert!(rd.to_reg().is_virtual());
            collector.reg_def(rd);
            collector.reg_fixed_nonallocatable(*rm);
        }
        Inst::MovToPReg { rd, rm } => {
            debug_assert!(rm.is_virtual());
            collector.reg_fixed_nonallocatable(*rd);
            collector.reg_use(rm);
        }
        Inst::MovK { rd, rn, .. } => {
            collector.reg_use(rn);
            collector.reg_reuse_def(rd, 0); // `rn` == `rd`.
        }
        Inst::MovWide { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::CSel { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::CSNeg { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        // PLIRON:
        Inst::CSInc { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::CSet { rd, .. } | Inst::CSetm { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::CCmp { rn, rm, .. } => {
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::CCmpImm { rn, .. } => {
            collector.reg_use(rn);
        }
        Inst::AtomicRMWLoop {
            op,
            addr,
            operand,
            oldval,
            scratch1,
            scratch2,
            ..
        } => {
            // PLIRON: `PLIRON_A64_ATOMFREE`: plain uses and early defs (every
            // def differs from every use and from the others, which is all
            // the loop needs: `stlxr`'s status register must not be its
            // data or address register). The fixed x24-x28 are callee-saved:
            // a leaf with one `fetch_sub` saved five registers and built a
            // frame. Emission reads the allocated fields either way.
            if pliron_a64_atomfree() {
                collector.reg_use(addr);
                collector.reg_use(operand);
                collector.reg_early_def(oldval);
                collector.reg_early_def(scratch1);
                if *op != AtomicRMWLoopOp::Xchg {
                    collector.reg_early_def(scratch2);
                }
            } else {
                collector.reg_fixed_use(addr, xreg(25));
                collector.reg_fixed_use(operand, xreg(26));
                collector.reg_fixed_def(oldval, xreg(27));
                collector.reg_fixed_def(scratch1, xreg(24));
                if *op != AtomicRMWLoopOp::Xchg {
                    collector.reg_fixed_def(scratch2, xreg(28));
                }
            }
        }
        Inst::AtomicRMW128Loop {
            op,
            addr,
            operand_lo,
            operand_hi,
            oldval_lo,
            oldval_hi,
            scratch1,
            scratch2,
            scratch3,
            ..
        } => {
            collector.reg_fixed_use(addr, xreg(25));
            collector.reg_fixed_use(operand_lo, xreg(26));
            collector.reg_fixed_use(operand_hi, xreg(22));
            collector.reg_fixed_def(oldval_lo, xreg(27));
            collector.reg_fixed_def(oldval_hi, xreg(23));
            collector.reg_fixed_def(scratch1, xreg(24));
            if *op != AtomicRMWLoopOp::Xchg {
                collector.reg_fixed_def(scratch2, xreg(28));
                collector.reg_fixed_def(scratch3, xreg(21));
            }
        }
        Inst::AtomicRMW { rs, rt, rn, .. } => {
            collector.reg_use(rs);
            collector.reg_def(rt);
            collector.reg_use(rn);
        }
        Inst::AtomicCAS { rd, rs, rt, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // reuse `rs`.
            collector.reg_use(rs);
            collector.reg_use(rt);
            collector.reg_use(rn);
        }
        Inst::AtomicCAS128 { args } => {
            let AtomicCAS128Args {
                rd_lo,
                rd_hi,
                rs_lo,
                rs_hi,
                rt_lo,
                rt_hi,
                rn,
                flags: _,
            } = &mut **args;
            // `casp` requires two consecutive even-aligned register pairs,
            // which regalloc2 cannot express, so pin everything down.
            collector.reg_fixed_use(rs_lo, xreg(24));
            collector.reg_fixed_use(rs_hi, xreg(25));
            collector.reg_fixed_def(rd_lo, xreg(24));
            collector.reg_fixed_def(rd_hi, xreg(25));
            collector.reg_fixed_use(rt_lo, xreg(26));
            collector.reg_fixed_use(rt_hi, xreg(27));
            collector.reg_fixed_use(rn, xreg(28));
        }
        Inst::AtomicCASLoop {
            addr,
            expected,
            replacement,
            oldval,
            scratch,
            ..
        } => {
            // PLIRON: `PLIRON_A64_ATOMFREE`, as `AtomicRMWLoop`.
            if pliron_a64_atomfree() {
                collector.reg_use(addr);
                collector.reg_use(expected);
                collector.reg_use(replacement);
                collector.reg_early_def(oldval);
                collector.reg_early_def(scratch);
            } else {
                collector.reg_fixed_use(addr, xreg(25));
                collector.reg_fixed_use(expected, xreg(26));
                collector.reg_fixed_use(replacement, xreg(28));
                collector.reg_fixed_def(oldval, xreg(27));
                collector.reg_fixed_def(scratch, xreg(24));
            }
        }
        Inst::AtomicCAS128Loop {
            addr,
            expected_lo,
            expected_hi,
            replacement_lo,
            replacement_hi,
            oldval_lo,
            oldval_hi,
            scratch,
            ..
        } => {
            collector.reg_fixed_use(addr, xreg(25));
            collector.reg_fixed_use(expected_lo, xreg(26));
            collector.reg_fixed_use(expected_hi, xreg(23));
            collector.reg_fixed_use(replacement_lo, xreg(28));
            collector.reg_fixed_use(replacement_hi, xreg(22));
            collector.reg_fixed_def(oldval_lo, xreg(27));
            collector.reg_fixed_def(oldval_hi, xreg(21));
            collector.reg_fixed_def(scratch, xreg(24));
        }
        Inst::LoadAcquire { rt, rn, .. } => {
            collector.reg_use(rn);
            collector.reg_def(rt);
        }
        Inst::LoadAcquire128 {
            rt1,
            rt2,
            rn,
            scratch,
            ..
        } => {
            collector.reg_use(rn);
            // These registers are written to in a retry loop so their register
            // assignment can't reuse `rn`, thus they are early-defs.
            collector.reg_early_def(rt1);
            collector.reg_early_def(rt2);
            collector.reg_early_def(scratch);
        }
        Inst::StoreRelease { rt, rn, .. } => {
            collector.reg_use(rn);
            collector.reg_use(rt);
        }
        Inst::StoreRelease128 {
            rt1,
            rt2,
            rn,
            scratch,
            ..
        } => {
            collector.reg_use(rn);
            collector.reg_use(rt1);
            collector.reg_use(rt2);
            collector.reg_early_def(scratch);
        }
        Inst::Fence {} | Inst::Csdb {} | Inst::Isb {} => {}
        Inst::FpuMove32 { rd, rn } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuMove64 { rd, rn } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuMove128 { rd, rn } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuMoveFromVec { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuExtend { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuRR { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuRRR { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::FpuRRI { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuRRIMod { rd, ri, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // reuse `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
        }
        Inst::FpuRRRR { rd, rn, rm, ra, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
            collector.reg_use(ra);
        }
        Inst::VecMisc { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }

        Inst::VecLanes { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecShiftImm { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecShiftImmMod { rd, ri, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
        }
        Inst::VecExtract { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::VecTbl { rd, rn, rm } => {
            collector.reg_use(rn);
            collector.reg_use(rm);
            collector.reg_def(rd);
        }
        // PLIRON: cryptographic extension ops.
        Inst::VecCrypto3 { rd, ri, rn, rm, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::VecCrypto2 { rd, ri, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
        }
        Inst::VecCryptoPure { op, rd, rn, rm } => {
            collector.reg_use(rn);
            if op.is_pmull() {
                collector.reg_use(rm);
            }
            collector.reg_def(rd);
        }
        Inst::VecTblExt { rd, ri, rn, rm } => {
            collector.reg_use(rn);
            collector.reg_use(rm);
            collector.reg_reuse_def(rd, 3); // `rd` == `ri`.
            collector.reg_use(ri);
        }

        Inst::VecTbl2 { rd, rn, rn2, rm } => {
            // Constrain to v30 / v31 so that we satisfy the "adjacent
            // registers" constraint without use of pinned vregs in
            // lowering.
            collector.reg_fixed_use(rn, vreg(30));
            collector.reg_fixed_use(rn2, vreg(31));
            collector.reg_use(rm);
            collector.reg_def(rd);
        }
        Inst::VecTbl2Ext {
            rd,
            ri,
            rn,
            rn2,
            rm,
        } => {
            // Constrain to v30 / v31 so that we satisfy the "adjacent
            // registers" constraint without use of pinned vregs in
            // lowering.
            collector.reg_fixed_use(rn, vreg(30));
            collector.reg_fixed_use(rn2, vreg(31));
            collector.reg_use(rm);
            collector.reg_reuse_def(rd, 4); // `rd` == `ri`.
            collector.reg_use(ri);
        }
        Inst::VecLoadReplicate { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecLd3 { rd1, rd2, rd3, rn, base, .. } => {
            let b = *base;
            collector.reg_use(rn);
            collector.reg_fixed_def(rd1, vreg(b));
            collector.reg_fixed_def(rd2, vreg(b + 1));
            collector.reg_fixed_def(rd3, vreg(b + 2));
        }
        Inst::VecLd4 { rd1, rd2, rd3, rd4, rn, base, .. } => {
            let b = *base;
            collector.reg_use(rn);
            collector.reg_fixed_def(rd1, vreg(b));
            collector.reg_fixed_def(rd2, vreg(b + 1));
            collector.reg_fixed_def(rd3, vreg(b + 2));
            collector.reg_fixed_def(rd4, vreg(b + 3));
        }
        Inst::VecSt3 { rt1, rt2, rt3, rn, base, .. } => {
            let b = *base;
            collector.reg_use(rn);
            collector.reg_fixed_use(rt1, vreg(b));
            collector.reg_fixed_use(rt2, vreg(b + 1));
            collector.reg_fixed_use(rt3, vreg(b + 2));
        }
        Inst::VecSt4 { rt1, rt2, rt3, rt4, rn, base, .. } => {
            let b = *base;
            collector.reg_use(rn);
            collector.reg_fixed_use(rt1, vreg(b));
            collector.reg_fixed_use(rt2, vreg(b + 1));
            collector.reg_fixed_use(rt3, vreg(b + 2));
            collector.reg_fixed_use(rt4, vreg(b + 3));
        }
        Inst::VecCSel { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::FpuCmp { rn, rm, .. } => {
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::FpuLoad16 { rd, mem, .. } => {
            collector.reg_def(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuLoad32 { rd, mem, .. } => {
            collector.reg_def(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuLoad64 { rd, mem, .. } => {
            collector.reg_def(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuLoad128 { rd, mem, .. } => {
            collector.reg_def(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuStore16 { rd, mem, .. } => {
            collector.reg_use(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuStore32 { rd, mem, .. } => {
            collector.reg_use(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuStore64 { rd, mem, .. } => {
            collector.reg_use(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuStore128 { rd, mem, .. } => {
            collector.reg_use(rd);
            memarg_operands(mem, collector);
        }
        Inst::FpuLoadP64 { rt, rt2, mem, .. } => {
            collector.reg_def(rt);
            collector.reg_def(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::FpuStoreP64 { rt, rt2, mem, .. } => {
            collector.reg_use(rt);
            collector.reg_use(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::FpuLoadP128 { rt, rt2, mem, .. } => {
            collector.reg_def(rt);
            collector.reg_def(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::FpuStoreP128 { rt, rt2, mem, .. } => {
            collector.reg_use(rt);
            collector.reg_use(rt2);
            pairmemarg_operands(mem, collector);
        }
        Inst::FpuToInt { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::IntToFpu { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuCSel16 { rd, rn, rm, .. }
        | Inst::FpuCSel32 { rd, rn, rm, .. }
        | Inst::FpuCSel64 { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::FpuRound { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::MovToFpu { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::FpuMoveFPImm { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::MovToVec { rd, ri, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
        }
        Inst::MovFromVec { rd, rn, .. } | Inst::MovFromVecSigned { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecDup { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecDupFromFpu { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecDupFPImm { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::VecDupImm { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::VecExtend { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecMovElement { rd, ri, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
        }
        Inst::VecRRLong { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecRRNarrowLow { rd, rn, .. } => {
            collector.reg_use(rn);
            collector.reg_def(rd);
        }
        Inst::VecRRNarrowHigh { rd, ri, rn, .. } => {
            collector.reg_use(rn);
            collector.reg_reuse_def(rd, 2); // `rd` == `ri`.
            collector.reg_use(ri);
        }
        Inst::VecRRPair { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecRRRLong { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::VecRRRLongMod { rd, ri, rn, rm, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::VecRRPairLong { rd, rn, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::VecRRR { rd, rn, rm, .. } | Inst::VecFmulElem { rd, rn, rm, .. } => {
            collector.reg_def(rd);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::VecRRRMod { rd, ri, rn, rm, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
            collector.reg_use(rm);
        }
        Inst::VecFmlaElem {
            rd, ri, rn, rm, size, ..
        } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
            // ARMv8.2-A FP16 indexed FMLA/FMLS uses bit 20 (Rm[4]) for idx[0]
            // (M), so `rm` must stay in v0..v15.
            if matches!(size, VectorSize::Size16x4 | VectorSize::Size16x8) {
                collector.reg_limit_use(rm, 16);
            } else {
                collector.reg_use(rm);
            }
        }
        Inst::MovToNZCV { rn } => {
            collector.reg_use(rn);
        }
        Inst::MovFromNZCV { rd } => {
            collector.reg_def(rd);
        }
        Inst::BitfieldMove { rd, rn, .. } => {
            // The UBFM and SBFM instructions overwrite all bits in `rd`,
            // unlike BFM which is represented as `BitfieldMoveMod` instead.
            collector.reg_def(rd);
            collector.reg_use(rn);
        }
        Inst::BitfieldMoveMod { rd, ri, rn, .. } => {
            collector.reg_reuse_def(rd, 1); // `rd` == `ri`.
            collector.reg_use(ri);
            collector.reg_use(rn);
        }
        Inst::Args { args } => {
            for ArgPair { vreg, preg } in args {
                collector.reg_fixed_def(vreg, *preg);
            }
        }
        Inst::Rets { rets } => {
            for RetPair { vreg, preg } in rets {
                collector.reg_fixed_use(vreg, *preg);
            }
        }
        Inst::Ret { .. } | Inst::AuthenticatedRet { .. } => {}
        Inst::Jump { .. } => {}
        Inst::Call { info, .. } => {
            let CallInfo { uses, defs, .. } = &mut **info;
            for CallArgPair { vreg, preg } in uses {
                collector.reg_fixed_use(vreg, *preg);
            }
            for CallRetPair { vreg, location } in defs {
                match location {
                    RetLocation::Reg(preg, ..) => collector.reg_fixed_def(vreg, *preg),
                    RetLocation::Stack(..) => collector.any_def(vreg),
                }
            }
            collector.reg_clobbers(info.clobbers);
            if let Some(try_call_info) = &mut info.try_call_info {
                try_call_info.collect_operands(collector);
            }
        }
        Inst::CallInd { info, .. } => {
            let CallInfo {
                dest, uses, defs, ..
            } = &mut **info;
            collector.reg_use(dest);
            for CallArgPair { vreg, preg } in uses {
                collector.reg_fixed_use(vreg, *preg);
            }
            for CallRetPair { vreg, location } in defs {
                match location {
                    RetLocation::Reg(preg, ..) => collector.reg_fixed_def(vreg, *preg),
                    RetLocation::Stack(..) => collector.any_def(vreg),
                }
            }
            collector.reg_clobbers(info.clobbers);
            if let Some(try_call_info) = &mut info.try_call_info {
                try_call_info.collect_operands(collector);
            }
        }
        Inst::ReturnCall { info } => {
            for CallArgPair { vreg, preg } in &mut info.uses {
                collector.reg_fixed_use(vreg, *preg);
            }
        }
        Inst::ReturnCallInd { info } => {
            // TODO(https://github.com/bytecodealliance/regalloc2/issues/145):
            // This shouldn't be a fixed register constraint, but it's not clear how to pick a
            // register that won't be clobbered by the callee-save restore code emitted with a
            // return_call_indirect.
            // PLIRON (`PLIRON_SIBCALL_IND`): `x1` is only free under the
            // `tail` convention — it is an argument register on the
            // platform conventions. `x17` (`tmp2`) is never an argument
            // register and the restore sequence above does not write it
            // (`gen_sp_reg_adjust` uses `x16`/`spilltmp` only).
            let preg = if info.call_conv == CallConv::Tail {
                xreg(1)
            } else {
                xreg(17)
            };
            collector.reg_fixed_use(&mut info.dest, preg);
            for CallArgPair { vreg, preg } in &mut info.uses {
                collector.reg_fixed_use(vreg, *preg);
            }
        }
        Inst::CondBr { kind, .. } => match kind {
            CondBrKind::Zero(rt, _) | CondBrKind::NotZero(rt, _) => collector.reg_use(rt),
            CondBrKind::Cond(_) => {}
        },
        Inst::TestBitAndBranch { rn, .. } => {
            collector.reg_use(rn);
        }
        Inst::IndirectBr { rn, .. } => {
            collector.reg_use(rn);
        }
        Inst::Nop0 | Inst::Nop4 => {}
        Inst::Brk => {}
        Inst::Udf { .. } => {}
        Inst::TrapIf { kind, .. } => match kind {
            CondBrKind::Zero(rt, _) | CondBrKind::NotZero(rt, _) => collector.reg_use(rt),
            CondBrKind::Cond(_) => {}
        },
        Inst::Adr { rd, .. } | Inst::Adrp { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::Word4 { .. } | Inst::Word8 { .. } => {}
        Inst::JTSequence {
            ridx, rtmp1, rtmp2, ..
        } => {
            collector.reg_use(ridx);
            collector.reg_early_def(rtmp1);
            collector.reg_early_def(rtmp2);
        }
        Inst::LoadExtNameGot { rd, .. }
        | Inst::LoadExtNameNear { rd, .. }
        | Inst::LoadExtNameFar { rd, .. } => {
            collector.reg_def(rd);
        }
        Inst::LoadAddr { rd, mem } => {
            collector.reg_def(rd);
            memarg_operands(mem, collector);
        }
        Inst::Paci { .. } | Inst::Xpaclri => {
            // Neither LR nor SP is an allocatable register, so there is no need
            // to do anything.
        }
        Inst::Bti { .. } => {}

        Inst::ElfTlsGetAddr { rd, tmp, .. } => {
            // TLSDESC has a very neat calling convention. It is required to preserve
            // all registers except x0 and x30. X30 is non allocatable in cranelift since
            // its the link register.
            //
            // Additionally we need a second register as a temporary register for the
            // TLSDESC sequence. This register can be any register other than x0 (and x30).
            collector.reg_fixed_def(rd, regs::xreg(0));
            collector.reg_early_def(tmp);
        }
        Inst::ElfTlsGetAddrOut { rd, tmp, out, .. } => {
            // As `ElfTlsGetAddr`, plus `out`: a late def, so never x0 (the
            // fixed def) or `tmp` (an early def).
            collector.reg_fixed_def(rd, regs::xreg(0));
            collector.reg_early_def(tmp);
            collector.reg_def(out);
        }
        Inst::MachOTlsGetAddr { rd, .. } => {
            collector.reg_fixed_def(rd, regs::xreg(0));
            let mut clobbers =
                AArch64MachineDeps::get_regs_clobbered_by_call(CallConv::AppleAarch64, false);
            clobbers.remove(regs::xreg_preg(0));
            collector.reg_clobbers(clobbers);
        }
        Inst::Unwind { .. } => {}
        Inst::EmitIsland { .. } => {}
        Inst::DummyUse { reg } => {
            collector.reg_use(reg);
        }
        Inst::LabelAddress { dst, .. } => {
            collector.reg_def(dst);
        }
        Inst::SequencePoint { .. } => {}
        Inst::StackProbeLoop { start, end, .. } => {
            collector.reg_early_def(start);
            collector.reg_use(end);
        }
        Inst::InterruptPoll {
            dst,
            load_ptr,
            context,
            trap_code: _,
            next_load_ptr,
        } => {
            // `load_ptr` is an input param. It is pinned to x10 so an update of
            // `next_load_ptr` updates this as well. x10 is chosen because it is
            // a caller-saved scratch reg with no special role.
            collector.reg_fixed_use(load_ptr, regs::xreg(10));
            // Demand `context` (the vmctx) go into x0.
            collector.reg_fixed_use(context, regs::xreg(0));
            // Reserve x9 as scratch space. x9 is caller saved and has no
            // special role.
            //
            // Define it, so we can use it as the destination of the dead load
            // rather than consuming another arbitrary reg.
            collector.reg_fixed_def(dst, regs::xreg(9));
            // `next_load_ptr` is pinned so embedders know where to write to
            // fill it. It takes on the value of `load_ptr` unless a signal
            // handler invoked at the load overwrites it. We constrain
            // `next_load_ptr` and `load_ptr` to the same register so this
            // dataflow happens without a move.
            collector.reg_fixed_def(next_load_ptr, regs::xreg(10));
        }
    }
}

//=============================================================================
// Instructions: misc functions and external interface

impl MachInst for Inst {
    type ABIMachineSpec = AArch64MachineDeps;
    type LabelUse = LabelUse;

    // "CLIF" in hex, to make the trap recognizable during
    // debugging.
    const TRAP_OPCODE: &'static [u8] = &0xc11f_u32.to_le_bytes();

    fn get_operands(&mut self, collector: &mut impl OperandVisitor) {
        aarch64_get_operands(self, collector);
    }

    fn is_move(&self) -> Option<(Writable<Reg>, Reg)> {
        match self {
            &Inst::Mov {
                size: OperandSize::Size64,
                rd,
                rm,
            } => Some((rd, rm)),
            &Inst::FpuMove64 { rd, rn } => Some((rd, rn)),
            &Inst::FpuMove128 { rd, rn } => Some((rd, rn)),
            _ => None,
        }
    }

    // PLIRON (`PLIRON_A64_FLAGDUP`, default on since 2026-12-25, `=0` off): classify flag effects for
    // the emit-time FLAGDUP elision (`vcode.rs`), which was x64-only. A
    // select or a materialized compare (`cset`) and a `csel` on the same
    // `icmp` are lowered with a `cmp` each (`cmp; cset; cmp; csel`:
    // driftsort's `bidirectional_merge`, 6 compares a trip where LLVM
    // has 2). `Cmp`: the flag-only forms (`cmp`/`cmn`/`tst`, register
    // or immediate, and `fcmp`) whose destination is the zero register.
    // `Neutral`: what `nzcv_free` lists (no flag read or write) minus
    // the SP pre/post-indexed accesses (a writeback the stream's defs do
    // not show in prologues and epilogues), plus the flag readers that
    // write no flags (`csel`, `cset`, ...). Everything else `Other`.
    fn flag_kind(&self) -> FlagKind {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_A64_FLAGDUP").as_deref() != Ok("0")) {
            return FlagKind::Other;
        }
        // Operands are vregs in the TAILDUP pre-pass, which only needs
        // the discriminant (as on x64).
        use regalloc2::PReg;
        let preg = |r: Reg| -> PReg {
            r.to_real_reg()
                .map(PReg::from)
                .unwrap_or_else(|| PReg::new(PReg::MAX, RegClass::Int))
        };
        let zr = |rd: &Writable<Reg>| rd.to_reg() == zero_reg();
        let sz = |s: OperandSize| -> u64 {
            match s {
                OperandSize::Size32 => 0,
                OperandSize::Size64 => 1,
            }
        };
        let wb = |m: &AMode| matches!(m, AMode::SPPreIndexed { .. } | AMode::SPPostIndexed { .. });
        let pwb = |m: &PairAMode| {
            matches!(m, PairAMode::SPPreIndexed { .. } | PairAMode::SPPostIndexed { .. })
        };
        match self {
            // Reg-reg cmp (1-8), test (9-c), reg-imm cmp (0x11-0x17),
            // reg-imm test (0x19-0x1c): the low byte's form classes as
            // `PLIRON_FLAGDUP_FORMS` reads them.
            &Inst::AluRRR { alu_op, size, rd, rn, rm } if zr(&rd) => match alu_op {
                ALUOp::SubS => FlagKind::Cmp { key: 0x01 + sz(size), a: preg(rn), b: preg(rm) },
                ALUOp::AddS => FlagKind::Cmp { key: 0x03 + sz(size), a: preg(rn), b: preg(rm) },
                ALUOp::AndS => {
                    let (x, y) = (preg(rn), preg(rm));
                    let (x, y) = if x < y { (x, y) } else { (y, x) };
                    FlagKind::Cmp { key: 0x09 + sz(size), a: x, b: y }
                }
                _ => FlagKind::Other,
            },
            &Inst::AluRRImm12 { alu_op, size, rd, rn, imm12 } if zr(&rd) => {
                let tag = match alu_op {
                    ALUOp::SubS => 0x11,
                    ALUOp::AddS => 0x13,
                    _ => return FlagKind::Other,
                };
                let imm = u64::from(imm12.bits) | (u64::from(imm12.shift12) << 12);
                let p = preg(rn);
                FlagKind::Cmp { key: (tag + sz(size)) | (imm << 8), a: p, b: p }
            }
            &Inst::AluRRImmLogic { alu_op: ALUOp::AndS, size, rd, rn, ref imml } if zr(&rd) => {
                let enc = u64::from(imml.n) << 12 | u64::from(imml.r) << 6 | u64::from(imml.s);
                let p = preg(rn);
                FlagKind::Cmp { key: (0x19 + sz(size)) | (enc << 8), a: p, b: p }
            }
            &Inst::FpuCmp { size, rn, rm } => {
                let k = match size {
                    ScalarSize::Size16 => 0x05,
                    ScalarSize::Size32 => 0x06,
                    ScalarSize::Size64 => 0x07,
                    _ => return FlagKind::Other,
                };
                FlagKind::Cmp { key: k, a: preg(rn), b: preg(rm) }
            }
            // PLIRON (`PLIRON_A64_CAS_FLAGS=0` off, default on): `AtomicCASLoop` for
            // I32/I64 exits with NZCV equal to `cmp oldval, expected` on both
            // paths (`b.ne out` directly; `stlxr` + `cbnz` leave NZCV untouched).
            &Inst::AtomicCASLoop { ty, expected, oldval, .. }
                if matches!(ty, types::I32 | types::I64) =>
            {
                static CAS_FLAGS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                if *CAS_FLAGS.get_or_init(|| std::env::var("PLIRON_A64_CAS_FLAGS").as_deref() != Ok("0")) {
                    let s = if ty == types::I64 { 1 } else { 0 };
                    FlagKind::SetsCmp {
                        key: 0x01 + s,
                        a: preg(oldval.to_reg()),
                        b: preg(expected),
                    }
                } else {
                    FlagKind::Other
                }
            }
            Inst::ULoad8 { mem, .. }
            | Inst::SLoad8 { mem, .. }
            | Inst::ULoad16 { mem, .. }
            | Inst::SLoad16 { mem, .. }
            | Inst::ULoad32 { mem, .. }
            | Inst::SLoad32 { mem, .. }
            | Inst::ULoad64 { mem, .. }
            | Inst::Store8 { mem, .. }
            | Inst::Store16 { mem, .. }
            | Inst::Store32 { mem, .. }
            | Inst::Store64 { mem, .. }
            | Inst::FpuLoad32 { mem, .. }
            | Inst::FpuLoad64 { mem, .. }
            | Inst::FpuLoad128 { mem, .. }
            | Inst::FpuStore32 { mem, .. }
            | Inst::FpuStore64 { mem, .. }
            | Inst::FpuStore128 { mem, .. } => {
                if wb(mem) { FlagKind::Other } else { FlagKind::Neutral }
            }
            Inst::StoreP64 { mem, .. } | Inst::LoadP64 { mem, .. } => {
                if pwb(mem) { FlagKind::Other } else { FlagKind::Neutral }
            }
            Inst::CSel { .. }
            | Inst::CSNeg { .. }
            | Inst::CSInc { .. }
            | Inst::CSet { .. }
            | Inst::CSetm { .. }
            | Inst::FpuCSel16 { .. }
            | Inst::FpuCSel32 { .. }
            | Inst::FpuCSel64 { .. } => FlagKind::Neutral,
            _ => {
                if MachInstEmit::nzcv_free(self) {
                    FlagKind::Neutral
                } else {
                    FlagKind::Other
                }
            }
        }
    }

    fn is_included_in_clobbers(&self) -> bool {
        let (caller, callee, is_exception) = match self {
            Inst::Args { .. } => return false,
            Inst::Call { info } => (
                info.caller_conv,
                info.callee_conv,
                info.try_call_info.is_some(),
            ),
            Inst::CallInd { info } => (
                info.caller_conv,
                info.callee_conv,
                info.try_call_info.is_some(),
            ),
            _ => return true,
        };

        // We exclude call instructions from the clobber-set when they are calls
        // from caller to callee that both clobber the same register (such as
        // using the same or similar ABIs). Such calls cannot possibly force any
        // new registers to be saved in the prologue, because anything that the
        // callee clobbers, the caller is also allowed to clobber. This both
        // saves work and enables us to more precisely follow the
        // half-caller-save, half-callee-save SysV ABI for some vector
        // registers.
        //
        // See the note in [crate::isa::aarch64::abi::is_caller_save_reg] for
        // more information on this ABI-implementation hack.
        let caller_clobbers = AArch64MachineDeps::get_regs_clobbered_by_call(caller, false);
        let callee_clobbers = AArch64MachineDeps::get_regs_clobbered_by_call(callee, is_exception);

        let mut all_clobbers = caller_clobbers;
        all_clobbers.union_from(callee_clobbers);
        all_clobbers != caller_clobbers
    }

    fn is_trap(&self) -> bool {
        match self {
            Self::Udf { .. } => true,
            _ => false,
        }
    }

    fn is_args(&self) -> bool {
        match self {
            Self::Args { .. } => true,
            _ => false,
        }
    }

    fn trap_code(&self) -> Option<crate::ir::TrapCode> {
        match self {
            Inst::Udf { trap_code } => Some(*trap_code),
            _ => None,
        }
    }

    fn noreturn_continuation(&self) -> Option<MachLabel> {
        let tci = match self {
            Inst::Call { info, .. } => info.try_call_info.as_ref(),
            Inst::CallInd { info, .. } => info.try_call_info.as_ref(),
            _ => None,
        }?;
        (tci.continuation_trap == Some(crate::ir::TrapCode::NORETURN_CALL))
            .then_some(tci.continuation)
    }

    fn elide_noreturn_continuation(&mut self) -> bool {
        let tci = match self {
            Inst::Call { info, .. } => info.try_call_info.as_mut(),
            Inst::CallInd { info, .. } => info.try_call_info.as_mut(),
            _ => None,
        };
        match tci {
            Some(t) if t.continuation_trap == Some(crate::ir::TrapCode::NORETURN_CALL) => {
                t.continuation_elide = true;
                true
            }
            _ => false,
        }
    }

    fn pliron_call_half_clobbered() -> regalloc2::PRegSet {
        let mut s = regalloc2::PRegSet::empty();
        for r in 8..=15u8 {
            s.add(crate::isa::aarch64::inst::regs::vreg_preg(r));
        }
        s
    }

    fn pliron_tail_clobbers(&self) -> Option<regalloc2::PRegSet> {
        match self {
            Inst::ReturnCall { info } => info.pliron_clobbers,
            _ => None,
        }
    }

    fn call_type(&self) -> CallType {
        match self {
            Inst::Call { .. }
            | Inst::CallInd { .. }
            | Inst::ElfTlsGetAddr { .. }
            | Inst::ElfTlsGetAddrOut { .. }
            | Inst::MachOTlsGetAddr { .. } => CallType::Regular,

            Inst::ReturnCall { .. } | Inst::ReturnCallInd { .. } => CallType::TailCall,

            _ => CallType::None,
        }
    }

    fn cond_br_targets(&self) -> Option<(MachLabel, MachLabel)> {
        match self {
            Inst::CondBr {
                taken, not_taken, ..
            } => Some((taken.as_label()?, not_taken.as_label()?)),
            _ => None,
        }
    }

    fn set_cond_br_taken(&mut self, l: MachLabel) {
        if let Inst::CondBr { taken, .. } = self {
            *taken = BranchTarget::Label(l);
        }
    }

    fn invert_cond_br(&mut self) {
        if let Inst::CondBr {
            taken,
            not_taken,
            kind,
        } = self
        {
            *kind = kind.invert();
            core::mem::swap(taken, not_taken);
        }
    }

    fn uncond_br_target(&self) -> Option<MachLabel> {
        match self {
            Inst::Jump { dest } => dest.as_label(),
            _ => None,
        }
    }

    fn is_term(&self) -> MachTerminator {
        match self {
            &Inst::Rets { .. } => MachTerminator::Ret,
            &Inst::ReturnCall { .. } | &Inst::ReturnCallInd { .. } => MachTerminator::RetCall,
            &Inst::Jump { .. } => MachTerminator::Branch,
            &Inst::CondBr { .. } => MachTerminator::Branch,
            &Inst::TestBitAndBranch { .. } => MachTerminator::Branch,
            &Inst::IndirectBr { .. } => MachTerminator::Branch,
            &Inst::JTSequence { .. } => MachTerminator::Branch,
            &Inst::Call { ref info } if info.try_call_info.is_some() => MachTerminator::Branch,
            &Inst::CallInd { ref info } if info.try_call_info.is_some() => MachTerminator::Branch,
            _ => MachTerminator::None,
        }
    }

    fn is_mem_access(&self) -> bool {
        match self {
            &Inst::ULoad8 { .. }
            | &Inst::SLoad8 { .. }
            | &Inst::ULoad16 { .. }
            | &Inst::SLoad16 { .. }
            | &Inst::ULoad32 { .. }
            | &Inst::SLoad32 { .. }
            | &Inst::ULoad64 { .. }
            | &Inst::LoadP64 { .. }
            | &Inst::LoadP32 { .. }
            | &Inst::FpuLoad16 { .. }
            | &Inst::FpuLoad32 { .. }
            | &Inst::FpuLoad64 { .. }
            | &Inst::FpuLoad128 { .. }
            | &Inst::FpuLoadP64 { .. }
            | &Inst::FpuLoadP128 { .. }
            | &Inst::Store8 { .. }
            | &Inst::Store16 { .. }
            | &Inst::Store32 { .. }
            | &Inst::Store64 { .. }
            | &Inst::StoreP64 { .. }
            | &Inst::StoreP32 { .. }
            | &Inst::FpuStore16 { .. }
            | &Inst::FpuStore32 { .. }
            | &Inst::FpuStore64 { .. }
            | &Inst::FpuStore128 { .. }
            | &Inst::LoadPost { .. }
            | &Inst::StorePost { .. } => true,
            // TODO: verify this carefully
            _ => false,
        }
    }

    fn gen_move(to_reg: Writable<Reg>, from_reg: Reg, ty: Type) -> Inst {
        let bits = ty.bits();

        assert!(bits <= 128);
        assert!(to_reg.to_reg().class() == from_reg.class());
        match from_reg.class() {
            RegClass::Int => Inst::Mov {
                size: OperandSize::Size64,
                rd: to_reg,
                rm: from_reg,
            },
            RegClass::Float => {
                if bits > 64 {
                    Inst::FpuMove128 {
                        rd: to_reg,
                        rn: from_reg,
                    }
                } else {
                    Inst::FpuMove64 {
                        rd: to_reg,
                        rn: from_reg,
                    }
                }
            }
            RegClass::Vector => unreachable!(),
        }
    }

    fn is_safepoint(&self) -> bool {
        match self {
            Inst::Call { .. } | Inst::CallInd { .. } => true,
            _ => false,
        }
    }

    fn gen_dummy_use(reg: Reg) -> Inst {
        Inst::DummyUse { reg }
    }

    fn gen_nop(preferred_size: usize) -> Inst {
        if preferred_size == 0 {
            return Inst::Nop0;
        }
        // We can't give a NOP (or any insn) < 4 bytes.
        assert!(preferred_size >= 4);
        Inst::Nop4
    }

    fn gen_nop_units() -> Vec<Vec<u8>> {
        vec![vec![0x1f, 0x20, 0x03, 0xd5]]
    }

    fn rc_for_type(ty: &Type) -> CodegenResult<(&[RegClass], &[Type])> {
        match *ty {
            I8 | I16 | I32 | I64 => Ok((&[RegClass::Int], slice::from_ref(ty))),
            F16 | F32 | F64 | F128 => Ok((&[RegClass::Float], slice::from_ref(ty))),
            I128 => Ok((&[RegClass::Int, RegClass::Int], &[I64, I64])),
            _ if ty.is_vector() && ty.bits() <= 128 => {
                let types = &[types::I8X2, types::I8X4, types::I8X8, types::I8X16];
                Ok((
                    &[RegClass::Float],
                    slice::from_ref(&types[ty.bytes().ilog2() as usize - 1]),
                ))
            }
            _ if ty.is_dynamic_vector() => Ok((&[RegClass::Float], &[I8X16])),
            _ => Err(CodegenError::Unsupported(format!(
                "Unexpected SSA-value type: {ty}"
            ))),
        }
    }

    fn canonical_type_for_rc(rc: RegClass) -> Type {
        match rc {
            RegClass::Float => types::I8X16,
            RegClass::Int => types::I64,
            RegClass::Vector => unreachable!(),
        }
    }

    fn gen_jump(target: MachLabel) -> Inst {
        Inst::Jump {
            dest: BranchTarget::Label(target),
        }
    }

    fn gen_zero(ty: Type, dst: Writable<Reg>) -> Option<Inst> {
        // PLIRON: use ORR of the architectural zero register with
        // itself. This encodes as the usual `mov rd, xzr` alias but,
        // unlike the canonical move pseudo-inst, is legal in vcode: a
        // real register may not be the source of a coalescable move.
        if !ty.is_int() || ty.bits() > 64 {
            return None;
        }
        Some(Inst::AluRRR {
            alu_op: ALUOp::Orr,
            size: OperandSize::from_bits(ty.bits() as usize),
            rd: dst,
            rn: zero_reg(),
            rm: zero_reg(),
        })
    }

    fn fixed_inst_size() -> Option<CodeOffset> {
        Some(4)
    }

    fn pliron_edge_inst_key(
        &self,
        allocs: &[regalloc2::Allocation],
    ) -> Option<crate::machinst::PlironEdgeInst> {
        use crate::machinst::PlironEdgeInst as E;
        let sz_tag = |s: OperandSize| match s {
            OperandSize::Size32 => 0u8,
            OperandSize::Size64 => 1u8,
        };
        match self {
            Inst::LoadExtNameGot { name, .. } if allocs.len() <= 2 => {
                Some(E::A64LoadGot((**name).clone(), allocs.into()))
            }
            Inst::LoadExtNameNear { name, offset, .. } if allocs.len() <= 2 => {
                Some(E::A64LoadNear((**name).clone(), *offset, allocs.into()))
            }
            Inst::MovWide { op, imm, size, .. } if allocs.len() <= 2 => {
                let op_tag = match op {
                    MoveWideOp::MovZ => 0u8,
                    MoveWideOp::MovN => 1u8,
                };
                Some(E::A64MovWide(op_tag, imm.bits, imm.shift, sz_tag(*size), allocs.into()))
            }
            Inst::MovK { imm, size, .. } if allocs.len() <= 2 => {
                Some(E::A64MovK(imm.bits, imm.shift, sz_tag(*size), allocs.into()))
            }
            Inst::AluRRR { alu_op: ALUOp::Orr, size, rn, rm, .. }
                if *rn == zero_reg() && allocs.len() <= 3 =>
            {
                Some(E::A64Orr(sz_tag(*size), *rn == zero_reg(), *rm == zero_reg(), allocs.into()))
            }
            Inst::Nop0 | Inst::Nop4 => Some(E::A64Nop),
            _ => None,
        }
    }

    // PLIRON XZRFOLD: the two zero-materialization idioms. `movz` of a
    // zero immediate is zero at any shift; `orr` of the zero register
    // with itself is zero at either width (a 32-bit def zero-extends).
    fn pliron_zero_def(&self) -> bool {
        match self {
            Inst::AluRRR {
                alu_op: ALUOp::Orr,
                rn,
                rm,
                ..
            } if *rn == zero_reg() && *rm == zero_reg() => true,
            Inst::MovWide {
                op: MoveWideOp::MovZ,
                imm,
                ..
            } if imm.bits == 0 => true,
            _ => false,
        }
    }

    // PLIRON XZRFOLD: xzr — reg 31 reads as zero in the data operand of
    // any integer load/store (and wzr for the narrow forms).
    fn pliron_zero_reg() -> Option<regalloc2::PReg> {
        Some(regalloc2::PReg::new(31, RegClass::Int))
    }

    // PLIRON XZRFOLD: plain integer stores. Excluded on purpose: the
    // pre/post-indexed writeback forms (`StorePre`/`StorePost` — the
    // data position is not a plain read), the load-store pair's FP
    // variants, and every atomic form (`stlr`, atomic RMW sequences)
    // is a different inst variant, so none of them can match here.
    fn pliron_int_store_data(&self) -> Option<(Reg, Option<Reg>)> {
        match self {
            Inst::Store8 { rd, .. }
            | Inst::Store16 { rd, .. }
            | Inst::Store32 { rd, .. }
            | Inst::Store64 { rd, .. } => Some((*rd, None)),
            Inst::StoreP64 { rt, rt2, .. } | Inst::StoreP32 { rt, rt2, .. } => {
                Some((*rt, Some(*rt2)))
            }
            _ => None,
        }
    }

    fn rematerialize(&self, dst: Writable<Reg>) -> Option<Inst> {
        match self {
            Inst::MovWide { op, imm, size, .. } => Some(Inst::MovWide { op: *op, rd: dst, imm: *imm, size: *size }),
            Inst::LoadExtNameNear { name, offset, .. } => {
                Some(Inst::LoadExtNameNear { rd: dst, name: name.clone(), offset: *offset })
            }
            // PLIRON: unlike a constant or a near-symbol address
            // (`adrp`+`add`, no memory), re-materializing a GOT load
            // re-executes `adrp`+GOT-`ldr` — two instructions, the second
            // a memory load depending on the first — where the spill
            // reload it replaces is a single `ldr` (one memory access,
            // no dependency chain). The remat is strictly worse per
            // reload; its only upside is dropping the dead spill store
            // (once per activation, cold) when every read is a remat
            // reload. `PLIRON_REMATGOT=0` excludes the form: reloads
            // become plain spill loads and the store is kept.
            // `LoadExtNameNear` stays: it is register-free ALU work like
            // a constant. The spill-weight discount never covered either
            // symbol form (`rematerialize_cheap` below), so the allocator
            // does not preferentially spill these — the exclusion only
            // changes what a reload costs when one happens.
            Inst::LoadExtNameGot { name, .. } if remat_got() => {
                Some(Inst::LoadExtNameGot { rd: dst, name: name.clone() })
            }
            // Vector and FP immediates (`movi`/`mvni`/`fmov #imm`): the
            // escape-scan splats serde_json and memchr spill across calls
            // (every q register is caller-saved).
            Inst::VecDupImm { imm, invert, size, .. } => {
                Some(Inst::VecDupImm { rd: dst, imm: *imm, invert: *invert, size: *size })
            }
            Inst::VecDupFPImm { imm, size, .. } => Some(Inst::VecDupFPImm { rd: dst, imm: *imm, size: *size }),
            Inst::FpuMoveFPImm { imm, size, .. } => Some(Inst::FpuMoveFPImm { rd: dst, imm: *imm, size: *size }),
            // A bitmask immediate: `orr rd, xzr, #imm`.
            Inst::AluRRImmLogic { alu_op: ALUOp::Orr, size, rn, imml, .. } if *rn == zero_reg() => {
                Some(Inst::AluRRImmLogic { alu_op: ALUOp::Orr, size: *size, rd: dst, rn: *rn, imml: *imml })
            }
            // A fixed stack-slot/arg address (`add xd, sp|fp, #off` after
            // `mem_finalize`): LLVM remats frame-index forms the same
            // way; the reg/label modes read a register and can't remat.
            Inst::LoadAddr { mem, .. }
                if matches!(
                    mem,
                    AMode::SPOffset { .. }
                        | AMode::FPOffset { .. }
                        | AMode::SlotOffset { .. }
                        | AMode::IncomingArg { .. }
                ) =>
            {
                Some(Inst::LoadAddr { rd: dst, mem: mem.clone() })
            }
            _ => None,
        }
    }

    // Spill-weight remat only (LLVM/Go/GCC): immediates, not symbol loads.
    // `LoadExtNameNear`/`Got` stay rematerializable on reload.
    fn rematerialize_cheap(&self) -> bool {
        match self {
            Inst::MovWide { .. }
            | Inst::VecDupImm { .. }
            | Inst::VecDupFPImm { .. }
            | Inst::FpuMoveFPImm { .. } => true,
            Inst::AluRRImmLogic {
                alu_op: ALUOp::Orr,
                rn,
                ..
            } if *rn == zero_reg() => true,
            Inst::LoadAddr {
                mem:
                    AMode::SPOffset { .. }
                    | AMode::FPOffset { .. }
                    | AMode::SlotOffset { .. }
                    | AMode::IncomingArg { .. },
                ..
            } => true,
            _ => false,
        }
    }

    fn pliron_supports_sw_retcall() -> bool {
        true
    }

    fn pliron_frame_free(&self) -> bool {
        let ok = |r: &Reg| *r != stack_reg() && *r != fp_reg() && *r != link_reg();
        let am = |m: &AMode| match m {
            AMode::RegReg { rn, .. }
            | AMode::RegScaled { rn, .. }
            | AMode::RegScaledExtended { rn, .. }
            | AMode::RegExtended { rn, .. }
            | AMode::Unscaled { rn, .. }
            | AMode::UnsignedOffset { rn, .. } => ok(rn),
            _ => false,
        };
        match self {
            Inst::Nop0 | Inst::Nop4 | Inst::Jump { .. } | Inst::CondBr { .. } | Inst::TestBitAndBranch { .. } => true,
            Inst::TrapIf { .. } | Inst::Udf { .. } | Inst::Csdb | Inst::JTSequence { .. } => true,
            // Pseudo-instructions with no code of their own (argument
            // definitions are fixed-register operands, checked by the
            // allocation scan).
            Inst::Args { .. } | Inst::DummyUse { .. } | Inst::SequencePoint { .. } => true,
            Inst::AluRRR { rn, rm, .. } | Inst::AluRRRShift { rn, rm, .. } | Inst::AluRRRExtend { rn, rm, .. } => {
                ok(rn) && ok(rm)
            }
            Inst::AluRRRR { rn, rm, ra, .. } => ok(rn) && ok(rm) && ok(ra),
            Inst::AluRRImm12 { rn, .. } | Inst::AluRRImmLogic { rn, .. } | Inst::AluRRImmShift { rn, .. } => ok(rn),
            Inst::BitRR { rn, .. } | Inst::BitfieldMove { rn, .. } => ok(rn),
            Inst::BitfieldMoveMod { rn, ri, .. } => ok(rn) && ok(ri),
            Inst::Mov { rm, .. } => ok(rm),
            Inst::MovWide { .. } | Inst::MovK { .. } | Inst::CSet { .. } | Inst::CSetm { .. } => true,
            Inst::CSel { rn, rm, .. } | Inst::CSNeg { rn, rm, .. } | Inst::CSInc { rn, rm, .. } => ok(rn) && ok(rm),
            Inst::CCmp { rn, rm, .. } => ok(rn) && ok(rm),
            Inst::CCmpImm { rn, .. } => ok(rn),
            Inst::LoadExtNameGot { .. } | Inst::LoadExtNameNear { .. } => true,
            Inst::VecDupImm { .. } | Inst::VecDupFPImm { .. } | Inst::FpuMoveFPImm { .. } => true,
            Inst::ULoad8 { mem, .. }
            | Inst::SLoad8 { mem, .. }
            | Inst::ULoad16 { mem, .. }
            | Inst::SLoad16 { mem, .. }
            | Inst::ULoad32 { mem, .. }
            | Inst::SLoad32 { mem, .. }
            | Inst::ULoad64 { mem, .. }
            | Inst::Store8 { mem, .. }
            | Inst::Store16 { mem, .. }
            | Inst::Store32 { mem, .. }
            | Inst::Store64 { mem, .. }
            | Inst::FpuLoad64 { mem, .. }
            | Inst::FpuStore64 { mem, .. }
            | Inst::FpuLoad128 { mem, .. }
            | Inst::FpuStore128 { mem, .. } => am(mem),
            Inst::LoadP64 { mem, .. } | Inst::StoreP64 { mem, .. } => {
                matches!(mem, PairAMode::SignedOffset { reg, .. } if ok(reg))
            }
            Inst::LoadP32 { mem, .. } | Inst::StoreP32 { mem, .. } => {
                matches!(mem, PairAMode::SignedOffset { reg, .. } if ok(reg))
            }
            _ => false,
        }
    }

    fn worst_case_size() -> CodeOffset {
        // The maximum size, in bytes, of any `Inst`'s emitted code. We have at least one case of
        // an 8-instruction sequence (saturating int-to-float conversions) with three embedded
        // 64-bit f64 constants.
        //
        // Note that inline jump-tables handle island/pool insertion separately, so we do not need
        // to account for them here (otherwise the worst case would be 2^31 * 4, clearly not
        // feasible for other reasons).
        44
    }

    fn worst_case_island_growth() -> CodeOffset {
        // A single `Inst` may add to the buffer's pending-island state:
        //
        // - Up to three 8-byte constants (the saturating int-to-float sequence
        //   noted above); count alignment padding into each.
        // - Up to one deferred trap (TrapIf and similar), 4 bytes.
        // - Up to one fixup per emitted instruction word, each contributing at
        //   most `worst_case_veneer_size()` (= 20) bytes of veneer.
        //
        // We pick a conservative bound that comfortably covers these.
        128
    }

    fn gen_block_start(
        is_indirect_branch_target: bool,
        is_forward_edge_cfi_enabled: bool,
    ) -> Option<Self> {
        if is_indirect_branch_target && is_forward_edge_cfi_enabled {
            Some(Inst::Bti {
                targets: BranchTargetType::J,
            })
        } else {
            None
        }
    }

    fn function_alignment() -> FunctionAlignment {
        // Correctness needs only 4-byte alignment. Prefer 16: pliron's
        // loop-head padding is buffer-relative, so the function alignment
        // must be at least the 16-byte loop alignment for those pads to
        // mean anything. 32-byte entry alignment cost regex-syntax about
        // 9.7 KB of inter-function padding with no measured runtime win.
        // `PLIRON_FNALIGN=<bytes>` overrides the preferred alignment.
        // `PLIRON_FNALIGN_LOOPONLY=1` (opt-in): prefer 4 (no entry pad, as
        // LLVM's aarch64 code); a function that pads a loop head asks for
        // the loop alignment through `min_alignment` (`vcode.rs`,
        // `crate::pliron_fnalign_looponly`), so its pads still hold.
        static FA: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        let preferred = *FA.get_or_init(|| {
            std::env::var("PLIRON_FNALIGN")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|v: &u32| v.is_power_of_two())
                .unwrap_or(if crate::pliron_fnalign_looponly() { 4 } else { 16 })
        });
        FunctionAlignment {
            minimum: 4,
            preferred,
        }
    }
}

//=============================================================================
// Pretty-printing of instructions.

fn mem_finalize_for_show(
    mem: &AMode,
    access_ty: Type,
    state: &EmitState,
    avoid: &[Reg],
) -> (String, String) {
    let (mem_insts, mem, mem_post) = mem_finalize(None, mem, access_ty, state, avoid);
    let mut mem_str = mem_insts
        .into_iter()
        .map(|inst| inst.print_with_state(&mut EmitState::default()))
        .collect::<Vec<_>>()
        .join(" ; ");
    if !mem_str.is_empty() {
        mem_str += " ; ";
    }

    let mut mem = mem.pretty_print(access_ty.bytes() as u8);
    if !mem_post.is_empty() {
        mem += " ; ";
        mem += &mem_post
            .into_iter()
            .map(|inst| inst.print_with_state(&mut EmitState::default()))
            .collect::<Vec<_>>()
            .join(" ; ");
    }
    (mem_str, mem)
}

fn pretty_print_try_call(info: &TryCallInfo) -> String {
    format!(
        "; b {:?}; catch [{}]",
        info.continuation,
        info.pretty_print_dests()
    )
}

impl Inst {
    #[expect(
        missing_docs,
        reason = "exposed for cranelift-isle/veri pretty-printing"
    )]
    pub fn print_with_state(&self, state: &mut EmitState) -> String {
        fn op_name(alu_op: ALUOp) -> &'static str {
            match alu_op {
                ALUOp::Add => "add",
                ALUOp::Sub => "sub",
                ALUOp::Orr => "orr",
                ALUOp::And => "and",
                ALUOp::AndS => "ands",
                ALUOp::Eor => "eor",
                ALUOp::AddS => "adds",
                ALUOp::SubS => "subs",
                ALUOp::SMulH => "smulh",
                ALUOp::UMulH => "umulh",
                ALUOp::SDiv => "sdiv",
                ALUOp::UDiv => "udiv",
                ALUOp::AndNot => "bic",
                ALUOp::OrrNot => "orn",
                ALUOp::EorNot => "eon",
                ALUOp::Extr => "extr",
                ALUOp::Lsr => "lsr",
                ALUOp::Asr => "asr",
                ALUOp::Lsl => "lsl",
                ALUOp::Adc => "adc",
                ALUOp::AdcS => "adcs",
                ALUOp::Sbc => "sbc",
                ALUOp::SbcS => "sbcs",
            }
        }

        match self {
            &Inst::Nop0 => "nop-zero-len".to_string(),
            &Inst::Nop4 => "nop".to_string(),
            &Inst::AluRRR {
                alu_op,
                size,
                rd,
                rn,
                rm,
            } => {
                let op = op_name(alu_op);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                let rm = pretty_print_ireg(rm, size);
                format!("{op} {rd}, {rn}, {rm}")
            }
            &Inst::AluRRRR {
                alu_op,
                size,
                rd,
                rn,
                rm,
                ra,
            } => {
                let (op, da_size) = match alu_op {
                    ALUOp3::MAdd => ("madd", size),
                    ALUOp3::MSub => ("msub", size),
                    ALUOp3::UMAddL => ("umaddl", OperandSize::Size64),
                    ALUOp3::SMAddL => ("smaddl", OperandSize::Size64),
                };
                let rd = pretty_print_ireg(rd.to_reg(), da_size);
                let rn = pretty_print_ireg(rn, size);
                let rm = pretty_print_ireg(rm, size);
                let ra = pretty_print_ireg(ra, da_size);

                format!("{op} {rd}, {rn}, {rm}, {ra}")
            }
            &Inst::AluRRImm12 {
                alu_op,
                size,
                rd,
                rn,
                ref imm12,
            } => {
                let op = op_name(alu_op);
                let rd_reg = rd.to_reg();
                let rn = pretty_print_ireg(rn, size);

                if imm12.bits == 0 && alu_op == ALUOp::Add && size.is64() {
                    // special-case MOV (used for moving into SP).
                    let rd = pretty_print_ireg(rd_reg, size);
                    format!("mov {rd}, {rn}")
                } else if rd_reg == zero_reg() {
                    // PLIRON: flag-setting ops into the zero register are
                    // `cmp`/`cmn`/`tst`-class aliases; keep the mnemonic
                    // readable instead of `adds xzr, ...`.
                    let imm12 = imm12.pretty_print(0);
                    let alias = match alu_op {
                        ALUOp::AddS => "cmn",
                        ALUOp::SubS => "cmp",
                        _ => op,
                    };
                    format!("{alias} {rn}, {imm12}")
                } else {
                    let rd = pretty_print_ireg(rd_reg, size);
                    let imm12 = imm12.pretty_print(0);
                    format!("{op} {rd}, {rn}, {imm12}")
                }
            }
            &Inst::AluRRImmLogic {
                alu_op,
                size,
                rd,
                rn,
                ref imml,
            } => {
                let op = op_name(alu_op);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                let imml = imml.pretty_print(0);
                format!("{op} {rd}, {rn}, {imml}")
            }
            &Inst::AluRRImmShift {
                alu_op,
                size,
                rd,
                rn,
                ref immshift,
            } => {
                let op = op_name(alu_op);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                let immshift = immshift.pretty_print(0);
                format!("{op} {rd}, {rn}, {immshift}")
            }
            &Inst::AluRRRShift {
                alu_op,
                size,
                rd,
                rn,
                rm,
                ref shiftop,
            } => {
                let op = op_name(alu_op);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                let rm = pretty_print_ireg(rm, size);
                let shiftop = shiftop.pretty_print(0);
                format!("{op} {rd}, {rn}, {rm}, {shiftop}")
            }
            &Inst::AluRRRExtend {
                alu_op,
                size,
                rd,
                rn,
                rm,
                ref extendop,
            } => {
                let op = op_name(alu_op);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                let rm = pretty_print_ireg(rm, size);
                let extendop = extendop.pretty_print(0);
                format!("{op} {rd}, {rn}, {rm}, {extendop}")
            }
            &Inst::BitRR { op, size, rd, rn } => {
                let op = op.op_str();
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                format!("{op} {rd}, {rn}")
            }
            &Inst::ULoad8 { rd, ref mem, .. }
            | &Inst::SLoad8 { rd, ref mem, .. }
            | &Inst::ULoad16 { rd, ref mem, .. }
            | &Inst::SLoad16 { rd, ref mem, .. }
            | &Inst::ULoad32 { rd, ref mem, .. }
            | &Inst::SLoad32 { rd, ref mem, .. }
            | &Inst::ULoad64 { rd, ref mem, .. } => {
                let is_unscaled = match &mem {
                    &AMode::Unscaled { .. } => true,
                    _ => false,
                };
                let (op, size) = match (self, is_unscaled) {
                    (&Inst::ULoad8 { .. }, false) => ("ldrb", OperandSize::Size32),
                    (&Inst::ULoad8 { .. }, true) => ("ldurb", OperandSize::Size32),
                    (&Inst::SLoad8 { .. }, false) => ("ldrsb", OperandSize::Size64),
                    (&Inst::SLoad8 { .. }, true) => ("ldursb", OperandSize::Size64),
                    (&Inst::ULoad16 { .. }, false) => ("ldrh", OperandSize::Size32),
                    (&Inst::ULoad16 { .. }, true) => ("ldurh", OperandSize::Size32),
                    (&Inst::SLoad16 { .. }, false) => ("ldrsh", OperandSize::Size64),
                    (&Inst::SLoad16 { .. }, true) => ("ldursh", OperandSize::Size64),
                    (&Inst::ULoad32 { .. }, false) => ("ldr", OperandSize::Size32),
                    (&Inst::ULoad32 { .. }, true) => ("ldur", OperandSize::Size32),
                    (&Inst::SLoad32 { .. }, false) => ("ldrsw", OperandSize::Size64),
                    (&Inst::SLoad32 { .. }, true) => ("ldursw", OperandSize::Size64),
                    (&Inst::ULoad64 { .. }, false) => ("ldr", OperandSize::Size64),
                    (&Inst::ULoad64 { .. }, true) => ("ldur", OperandSize::Size64),
                    _ => unreachable!(),
                };

                let rd_reg = rd.to_reg();
                let rd = pretty_print_ireg(rd_reg, size);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[rd_reg]);

                format!("{mem_str}{op} {rd}, {mem}")
            }
            &Inst::Store8 { rd, ref mem, .. }
            | &Inst::Store16 { rd, ref mem, .. }
            | &Inst::Store32 { rd, ref mem, .. }
            | &Inst::Store64 { rd, ref mem, .. } => {
                let is_unscaled = match &mem {
                    &AMode::Unscaled { .. } => true,
                    _ => false,
                };
                let (op, size) = match (self, is_unscaled) {
                    (&Inst::Store8 { .. }, false) => ("strb", OperandSize::Size32),
                    (&Inst::Store8 { .. }, true) => ("sturb", OperandSize::Size32),
                    (&Inst::Store16 { .. }, false) => ("strh", OperandSize::Size32),
                    (&Inst::Store16 { .. }, true) => ("sturh", OperandSize::Size32),
                    (&Inst::Store32 { .. }, false) => ("str", OperandSize::Size32),
                    (&Inst::Store32 { .. }, true) => ("stur", OperandSize::Size32),
                    (&Inst::Store64 { .. }, false) => ("str", OperandSize::Size64),
                    (&Inst::Store64 { .. }, true) => ("stur", OperandSize::Size64),
                    _ => unreachable!(),
                };

                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[rd]);
                let rd = pretty_print_ireg(rd, size);

                format!("{mem_str}{op} {rd}, {mem}")
            }
            &Inst::LoadPost {
                op,
                rd,
                rwb,
                rn,
                simm9,
                pre,
                ..
            } => {
                let (op_str, size) = match op {
                    LoadPostOp::ULoad8 => ("ldrb", OperandSize::Size32),
                    LoadPostOp::SLoad8 => ("ldrsb", OperandSize::Size64),
                    LoadPostOp::ULoad16 => ("ldrh", OperandSize::Size32),
                    LoadPostOp::SLoad16 => ("ldrsh", OperandSize::Size64),
                    LoadPostOp::ULoad32 => ("ldr", OperandSize::Size32),
                    LoadPostOp::SLoad32 => ("ldrsw", OperandSize::Size64),
                    LoadPostOp::ULoad64 => ("ldr", OperandSize::Size64),
                    LoadPostOp::FpuLoad16 => ("ldr", OperandSize::Size64),
                    LoadPostOp::FpuLoad32 => ("ldr", OperandSize::Size64),
                    LoadPostOp::FpuLoad64 => ("ldr", OperandSize::Size64),
                    LoadPostOp::FpuLoad128 => ("ldr", OperandSize::Size64),
                };
                let rd = match op {
                    LoadPostOp::FpuLoad16 | LoadPostOp::FpuLoad32
                    | LoadPostOp::FpuLoad64 | LoadPostOp::FpuLoad128 => {
                        pretty_print_reg(rd.to_reg())
                    }
                    _ => pretty_print_ireg(rd.to_reg(), size),
                };
                let rn = pretty_print_reg(rn);
                let wb = pretty_print_reg(rwb.to_reg());
                let simm9 = simm9.pretty_print(8);
                if pre {
                    format!("{op_str} {rd}, [{rn}, {simm9}]! ; wb={wb}")
                } else {
                    format!("{op_str} {rd}, [{rn}], {simm9} ; wb={wb}")
                }
            }
            &Inst::StorePost {
                op,
                rt,
                rwb,
                rn,
                simm9,
                pre,
                ..
            } => {
                let (op_str, size) = match op {
                    StorePostOp::Store8 => ("strb", OperandSize::Size32),
                    StorePostOp::Store16 => ("strh", OperandSize::Size32),
                    StorePostOp::Store32 => ("str", OperandSize::Size32),
                    StorePostOp::Store64 => ("str", OperandSize::Size64),
                    StorePostOp::FpuStore16 => ("str", OperandSize::Size64),
                    StorePostOp::FpuStore32 => ("str", OperandSize::Size64),
                    StorePostOp::FpuStore64 => ("str", OperandSize::Size64),
                    StorePostOp::FpuStore128 => ("str", OperandSize::Size64),
                };
                let rt = match op {
                    StorePostOp::FpuStore16 | StorePostOp::FpuStore32
                    | StorePostOp::FpuStore64 | StorePostOp::FpuStore128 => {
                        pretty_print_reg(rt)
                    }
                    _ => pretty_print_ireg(rt, size),
                };
                let rn = pretty_print_reg(rn);
                let wb = pretty_print_reg(rwb.to_reg());
                let simm9 = simm9.pretty_print(8);
                if pre {
                    format!("{op_str} {rt}, [{rn}, {simm9}]! ; wb={wb}")
                } else {
                    format!("{op_str} {rt}, [{rn}], {simm9} ; wb={wb}")
                }
            }
            &Inst::StoreP64 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_ireg(rt, OperandSize::Size64);
                let rt2 = pretty_print_ireg(rt2, OperandSize::Size64);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();
                format!("stp {rt}, {rt2}, {mem}")
            }
            &Inst::LoadP64 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_ireg(rt.to_reg(), OperandSize::Size64);
                let rt2 = pretty_print_ireg(rt2.to_reg(), OperandSize::Size64);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();
                format!("ldp {rt}, {rt2}, {mem}")
            }
            &Inst::StoreP32 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_ireg(rt, OperandSize::Size32);
                let rt2 = pretty_print_ireg(rt2, OperandSize::Size32);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();
                format!("stp {rt}, {rt2}, {mem}")
            }
            &Inst::LoadP32 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_ireg(rt.to_reg(), OperandSize::Size32);
                let rt2 = pretty_print_ireg(rt2.to_reg(), OperandSize::Size32);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();
                format!("ldp {rt}, {rt2}, {mem}")
            }
            &Inst::Mov { size, rd, rm } => {
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rm = pretty_print_ireg(rm, size);
                format!("mov {rd}, {rm}")
            }
            &Inst::MovFromPReg { rd, rm } => {
                let rd = pretty_print_ireg(rd.to_reg(), OperandSize::Size64);
                let rm = show_ireg_sized(rm.into(), OperandSize::Size64);
                format!("mov {rd}, {rm}")
            }
            &Inst::MovToPReg { rd, rm } => {
                let rd = show_ireg_sized(rd.into(), OperandSize::Size64);
                let rm = pretty_print_ireg(rm, OperandSize::Size64);
                format!("mov {rd}, {rm}")
            }
            &Inst::MovWide {
                op,
                rd,
                ref imm,
                size,
            } => {
                let op_str = match op {
                    MoveWideOp::MovZ => "movz",
                    MoveWideOp::MovN => "movn",
                };
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let imm = imm.pretty_print(0);
                format!("{op_str} {rd}, {imm}")
            }
            &Inst::MovK {
                rd,
                rn,
                ref imm,
                size,
            } => {
                let rn = pretty_print_ireg(rn, size);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let imm = imm.pretty_print(0);
                format!("movk {rd}, {rn}, {imm}")
            }
            &Inst::CSel { rd, rn, rm, cond } => {
                let rd = pretty_print_ireg(rd.to_reg(), OperandSize::Size64);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let rm = pretty_print_ireg(rm, OperandSize::Size64);
                let cond = cond.pretty_print(0);
                format!("csel {rd}, {rn}, {rm}, {cond}")
            }
            &Inst::CSNeg { rd, rn, rm, cond } => {
                let rd = pretty_print_ireg(rd.to_reg(), OperandSize::Size64);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let rm = pretty_print_ireg(rm, OperandSize::Size64);
                let cond = cond.pretty_print(0);
                format!("csneg {rd}, {rn}, {rm}, {cond}")
            }
            // PLIRON:
            &Inst::CSInc { rd, rn, rm, cond } => {
                let rd = pretty_print_ireg(rd.to_reg(), OperandSize::Size64);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let rm = pretty_print_ireg(rm, OperandSize::Size64);
                let cond = cond.pretty_print(0);
                format!("csinc {rd}, {rn}, {rm}, {cond}")
            }
            &Inst::CSet { rd, cond } => {
                let rd = pretty_print_ireg(rd.to_reg(), OperandSize::Size64);
                let cond = cond.pretty_print(0);
                format!("cset {rd}, {cond}")
            }
            &Inst::CSetm { rd, cond } => {
                let rd = pretty_print_ireg(rd.to_reg(), OperandSize::Size64);
                let cond = cond.pretty_print(0);
                format!("csetm {rd}, {cond}")
            }
            &Inst::CCmp {
                size,
                rn,
                rm,
                nzcv,
                cond,
            } => {
                let rn = pretty_print_ireg(rn, size);
                let rm = pretty_print_ireg(rm, size);
                let nzcv = nzcv.pretty_print(0);
                let cond = cond.pretty_print(0);
                format!("ccmp {rn}, {rm}, {nzcv}, {cond}")
            }
            &Inst::CCmpImm {
                size,
                rn,
                imm,
                nzcv,
                cond,
            } => {
                let rn = pretty_print_ireg(rn, size);
                let imm = imm.pretty_print(0);
                let nzcv = nzcv.pretty_print(0);
                let cond = cond.pretty_print(0);
                format!("ccmp {rn}, {imm}, {nzcv}, {cond}")
            }
            &Inst::AtomicRMW {
                rs, rt, rn, ty, op, ..
            } => {
                let op = match op {
                    AtomicRMWOp::Add => "ldaddal",
                    AtomicRMWOp::Clr => "ldclral",
                    AtomicRMWOp::Eor => "ldeoral",
                    AtomicRMWOp::Set => "ldsetal",
                    AtomicRMWOp::Smax => "ldsmaxal",
                    AtomicRMWOp::Umax => "ldumaxal",
                    AtomicRMWOp::Smin => "ldsminal",
                    AtomicRMWOp::Umin => "lduminal",
                    AtomicRMWOp::Swp => "swpal",
                };

                let size = OperandSize::from_ty(ty);
                let rs = pretty_print_ireg(rs, size);
                let rt = pretty_print_ireg(rt.to_reg(), size);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);

                let ty_suffix = match ty {
                    I8 => "b",
                    I16 => "h",
                    _ => "",
                };
                format!("{op}{ty_suffix} {rs}, {rt}, [{rn}]")
            }
            &Inst::AtomicRMWLoop {
                ty,
                op,
                addr,
                operand,
                oldval,
                scratch1,
                scratch2,
                ..
            } => {
                let op = match op {
                    AtomicRMWLoopOp::Add => "add",
                    AtomicRMWLoopOp::Sub => "sub",
                    AtomicRMWLoopOp::Eor => "eor",
                    AtomicRMWLoopOp::Orr => "orr",
                    AtomicRMWLoopOp::And => "and",
                    AtomicRMWLoopOp::Nand => "nand",
                    AtomicRMWLoopOp::Smin => "smin",
                    AtomicRMWLoopOp::Smax => "smax",
                    AtomicRMWLoopOp::Umin => "umin",
                    AtomicRMWLoopOp::Umax => "umax",
                    AtomicRMWLoopOp::Xchg => "xchg",
                };
                let addr = pretty_print_ireg(addr, OperandSize::Size64);
                let operand = pretty_print_ireg(operand, OperandSize::Size64);
                let oldval = pretty_print_ireg(oldval.to_reg(), OperandSize::Size64);
                let scratch1 = pretty_print_ireg(scratch1.to_reg(), OperandSize::Size64);
                let scratch2 = pretty_print_ireg(scratch2.to_reg(), OperandSize::Size64);
                format!(
                    "atomic_rmw_loop_{}_{} addr={} operand={} oldval={} scratch1={} scratch2={}",
                    op,
                    ty.bits(),
                    addr,
                    operand,
                    oldval,
                    scratch1,
                    scratch2,
                )
            }
            &Inst::AtomicRMW128Loop {
                op,
                addr,
                operand_lo,
                operand_hi,
                oldval_lo,
                oldval_hi,
                scratch1,
                scratch2,
                scratch3,
                ..
            } => {
                let op = match op {
                    AtomicRMWLoopOp::Add => "add",
                    AtomicRMWLoopOp::Sub => "sub",
                    AtomicRMWLoopOp::Eor => "eor",
                    AtomicRMWLoopOp::Orr => "orr",
                    AtomicRMWLoopOp::And => "and",
                    AtomicRMWLoopOp::Nand => "nand",
                    AtomicRMWLoopOp::Smin => "smin",
                    AtomicRMWLoopOp::Smax => "smax",
                    AtomicRMWLoopOp::Umin => "umin",
                    AtomicRMWLoopOp::Umax => "umax",
                    AtomicRMWLoopOp::Xchg => "xchg",
                };
                let addr = pretty_print_ireg(addr, OperandSize::Size64);
                let operand_lo = pretty_print_ireg(operand_lo, OperandSize::Size64);
                let operand_hi = pretty_print_ireg(operand_hi, OperandSize::Size64);
                let oldval_lo = pretty_print_ireg(oldval_lo.to_reg(), OperandSize::Size64);
                let oldval_hi = pretty_print_ireg(oldval_hi.to_reg(), OperandSize::Size64);
                let scratch1 = pretty_print_ireg(scratch1.to_reg(), OperandSize::Size64);
                let scratch2 = pretty_print_ireg(scratch2.to_reg(), OperandSize::Size64);
                let scratch3 = pretty_print_ireg(scratch3.to_reg(), OperandSize::Size64);
                format!(
                    "atomic_rmw_128_loop_{op} addr={addr} operand_lo={operand_lo} operand_hi={operand_hi} oldval_lo={oldval_lo} oldval_hi={oldval_hi} scratch1={scratch1} scratch2={scratch2} scratch3={scratch3}",
                )
            }
            &Inst::AtomicCAS {
                rd, rs, rt, rn, ty, ..
            } => {
                let op = match ty {
                    I8 => "casalb",
                    I16 => "casalh",
                    I32 | I64 => "casal",
                    _ => panic!("Unsupported type: {ty}"),
                };
                let size = OperandSize::from_ty(ty);
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rs = pretty_print_ireg(rs, size);
                let rt = pretty_print_ireg(rt, size);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);

                format!("{op} {rd}, {rs}, {rt}, [{rn}]")
            }
            Inst::AtomicCAS128 { args } => {
                let &AtomicCAS128Args {
                    rd_lo,
                    rd_hi,
                    rs_lo,
                    rs_hi,
                    rt_lo,
                    rt_hi,
                    rn,
                    flags: _,
                } = &**args;
                let size = OperandSize::Size64;
                let rd_lo = pretty_print_ireg(rd_lo.to_reg(), size);
                let rd_hi = pretty_print_ireg(rd_hi.to_reg(), size);
                let rs_lo = pretty_print_ireg(rs_lo, size);
                let rs_hi = pretty_print_ireg(rs_hi, size);
                let rt_lo = pretty_print_ireg(rt_lo, size);
                let rt_hi = pretty_print_ireg(rt_hi, size);
                let rn = pretty_print_ireg(rn, size);

                format!("caspal {rd_lo}, {rd_hi}, {rs_lo}, {rs_hi}, {rt_lo}, {rt_hi}, [{rn}]")
            }
            &Inst::AtomicCASLoop {
                ty,
                addr,
                expected,
                replacement,
                oldval,
                scratch,
                ..
            } => {
                let addr = pretty_print_ireg(addr, OperandSize::Size64);
                let expected = pretty_print_ireg(expected, OperandSize::Size64);
                let replacement = pretty_print_ireg(replacement, OperandSize::Size64);
                let oldval = pretty_print_ireg(oldval.to_reg(), OperandSize::Size64);
                let scratch = pretty_print_ireg(scratch.to_reg(), OperandSize::Size64);
                format!(
                    "atomic_cas_loop_{} addr={}, expect={}, replacement={}, oldval={}, scratch={}",
                    ty.bits(),
                    addr,
                    expected,
                    replacement,
                    oldval,
                    scratch,
                )
            }
            &Inst::AtomicCAS128Loop {
                addr,
                expected_lo,
                expected_hi,
                replacement_lo,
                replacement_hi,
                oldval_lo,
                oldval_hi,
                scratch,
                ..
            } => {
                let addr = pretty_print_ireg(addr, OperandSize::Size64);
                let expected_lo = pretty_print_ireg(expected_lo, OperandSize::Size64);
                let expected_hi = pretty_print_ireg(expected_hi, OperandSize::Size64);
                let replacement_lo = pretty_print_ireg(replacement_lo, OperandSize::Size64);
                let replacement_hi = pretty_print_ireg(replacement_hi, OperandSize::Size64);
                let oldval_lo = pretty_print_ireg(oldval_lo.to_reg(), OperandSize::Size64);
                let oldval_hi = pretty_print_ireg(oldval_hi.to_reg(), OperandSize::Size64);
                let scratch = pretty_print_ireg(scratch.to_reg(), OperandSize::Size64);
                format!(
                    "atomic_cas_128_loop addr={addr}, expected_lo={expected_lo}, expected_hi={expected_hi}, replacement_lo={replacement_lo}, replacement_hi={replacement_hi}, oldval_lo={oldval_lo}, oldval_hi={oldval_hi}, scratch={scratch}",
                )
            }
            &Inst::LoadAcquire {
                access_ty, rt, rn, ..
            } => {
                let (op, ty) = match access_ty {
                    I8 => ("ldarb", I32),
                    I16 => ("ldarh", I32),
                    I32 => ("ldar", I32),
                    I64 => ("ldar", I64),
                    _ => panic!("Unsupported type: {access_ty}"),
                };
                let size = OperandSize::from_ty(ty);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let rt = pretty_print_ireg(rt.to_reg(), size);
                format!("{op} {rt}, [{rn}]")
            }
            &Inst::LoadAcquire128 {
                rt1,
                rt2,
                rn,
                scratch,
                ..
            } => {
                let rt1 = pretty_print_ireg(rt1.to_reg(), OperandSize::Size64);
                let rt2 = pretty_print_ireg(rt2.to_reg(), OperandSize::Size64);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let scratch = pretty_print_ireg(scratch.to_reg(), OperandSize::Size64);
                format!("load_acquire_128 {rt1}, {rt2}, [{rn}], scratch={scratch}")
            }
            &Inst::StoreRelease {
                access_ty, rt, rn, ..
            } => {
                let (op, ty) = match access_ty {
                    I8 => ("stlrb", I32),
                    I16 => ("stlrh", I32),
                    I32 => ("stlr", I32),
                    I64 => ("stlr", I64),
                    _ => panic!("Unsupported type: {access_ty}"),
                };
                let size = OperandSize::from_ty(ty);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let rt = pretty_print_ireg(rt, size);
                format!("{op} {rt}, [{rn}]")
            }
            &Inst::StoreRelease128 {
                rt1,
                rt2,
                rn,
                scratch,
                ..
            } => {
                let rt1 = pretty_print_ireg(rt1, OperandSize::Size64);
                let rt2 = pretty_print_ireg(rt2, OperandSize::Size64);
                let rn = pretty_print_ireg(rn, OperandSize::Size64);
                let scratch = pretty_print_ireg(scratch.to_reg(), OperandSize::Size64);
                format!("store_release_128 {rt1}, {rt2}, [{rn}], scratch={scratch}")
            }
            &Inst::Fence {} => {
                format!("dmb ish")
            }
            &Inst::Csdb {} => {
                format!("csdb")
            }
            &Inst::Isb {} => {
                format!("isb")
            }
            &Inst::FpuMove32 { rd, rn } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size32);
                let rn = pretty_print_vreg_scalar(rn, ScalarSize::Size32);
                format!("fmov {rd}, {rn}")
            }
            &Inst::FpuMove64 { rd, rn } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size64);
                let rn = pretty_print_vreg_scalar(rn, ScalarSize::Size64);
                format!("fmov {rd}, {rn}")
            }
            &Inst::FpuMove128 { rd, rn } => {
                let rd = pretty_print_reg(rd.to_reg());
                let rn = pretty_print_reg(rn);
                format!("mov {rd}.16b, {rn}.16b")
            }
            &Inst::FpuMoveFromVec { rd, rn, idx, size } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size.lane_size());
                let rn = pretty_print_vreg_element(rn, idx as usize, size.lane_size());
                format!("mov {rd}, {rn}")
            }
            &Inst::FpuExtend { rd, rn, size } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size);
                let rn = pretty_print_vreg_scalar(rn, size);
                format!("fmov {rd}, {rn}")
            }
            &Inst::FpuRR {
                fpu_op,
                size,
                rd,
                rn,
            } => {
                let op = match fpu_op {
                    FPUOp1::Abs => "fabs",
                    FPUOp1::Neg => "fneg",
                    FPUOp1::Sqrt => "fsqrt",
                    FPUOp1::Cvt16To32 | FPUOp1::Cvt32To64 | FPUOp1::Cvt64To32 => "fcvt",
                    // PLIRON
                    FPUOp1::Cvt32To16 => "fcvt",
                    FPUOp1::Bfcvt32To16 => "bfcvt",
                };
                let dst_size = match fpu_op {
                    FPUOp1::Cvt32To64 => ScalarSize::Size64,
                    FPUOp1::Cvt16To32 | FPUOp1::Cvt64To32 => ScalarSize::Size32,
                    // PLIRON
                    FPUOp1::Cvt32To16 | FPUOp1::Bfcvt32To16 => ScalarSize::Size16,
                    _ => size,
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), dst_size);
                let rn = pretty_print_vreg_scalar(rn, size);
                format!("{op} {rd}, {rn}")
            }
            &Inst::FpuRRR {
                fpu_op,
                size,
                rd,
                rn,
                rm,
            } => {
                let op = match fpu_op {
                    FPUOp2::Add => "fadd",
                    FPUOp2::Sub => "fsub",
                    FPUOp2::Mul => "fmul",
                    FPUOp2::Div => "fdiv",
                    FPUOp2::Max => "fmax",
                    FPUOp2::Min => "fmin",
                    FPUOp2::MaxNm => "fmaxnm",
                    FPUOp2::MinNm => "fminnm",
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size);
                let rn = pretty_print_vreg_scalar(rn, size);
                let rm = pretty_print_vreg_scalar(rm, size);
                format!("{op} {rd}, {rn}, {rm}")
            }
            &Inst::FpuRRI { fpu_op, rd, rn } => {
                let (op, imm, vector) = match fpu_op {
                    FPUOpRI::UShr32(imm) => ("ushr", imm.pretty_print(0), true),
                    FPUOpRI::UShr64(imm) => ("ushr", imm.pretty_print(0), false),
                };

                let (rd, rn) = if vector {
                    (
                        pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size32x2),
                        pretty_print_vreg_vector(rn, VectorSize::Size32x2),
                    )
                } else {
                    (
                        pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size64),
                        pretty_print_vreg_scalar(rn, ScalarSize::Size64),
                    )
                };
                format!("{op} {rd}, {rn}, {imm}")
            }
            &Inst::FpuRRIMod { fpu_op, rd, ri, rn } => {
                let (op, imm, vector) = match fpu_op {
                    FPUOpRIMod::Sli32(imm) => ("sli", imm.pretty_print(0), true),
                    FPUOpRIMod::Sli64(imm) => ("sli", imm.pretty_print(0), false),
                };

                let (rd, ri, rn) = if vector {
                    (
                        pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size32x2),
                        pretty_print_vreg_vector(ri, VectorSize::Size32x2),
                        pretty_print_vreg_vector(rn, VectorSize::Size32x2),
                    )
                } else {
                    (
                        pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size64),
                        pretty_print_vreg_scalar(ri, ScalarSize::Size64),
                        pretty_print_vreg_scalar(rn, ScalarSize::Size64),
                    )
                };
                format!("{op} {rd}, {ri}, {rn}, {imm}")
            }
            &Inst::FpuRRRR {
                fpu_op,
                size,
                rd,
                rn,
                rm,
                ra,
            } => {
                let op = match fpu_op {
                    FPUOp3::MAdd => "fmadd",
                    FPUOp3::MSub => "fmsub",
                    FPUOp3::NMAdd => "fnmadd",
                    FPUOp3::NMSub => "fnmsub",
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size);
                let rn = pretty_print_vreg_scalar(rn, size);
                let rm = pretty_print_vreg_scalar(rm, size);
                let ra = pretty_print_vreg_scalar(ra, size);
                format!("{op} {rd}, {rn}, {rm}, {ra}")
            }
            &Inst::FpuCmp { size, rn, rm } => {
                let rn = pretty_print_vreg_scalar(rn, size);
                let rm = pretty_print_vreg_scalar(rm, size);
                format!("fcmp {rn}, {rm}")
            }
            &Inst::FpuLoad16 { rd, ref mem, .. } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size16);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}ldr {rd}, {mem}")
            }
            &Inst::FpuLoad32 { rd, ref mem, .. } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size32);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}ldr {rd}, {mem}")
            }
            &Inst::FpuLoad64 { rd, ref mem, .. } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size64);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}ldr {rd}, {mem}")
            }
            &Inst::FpuLoad128 { rd, ref mem, .. } => {
                let rd = pretty_print_reg(rd.to_reg());
                let rd = "q".to_string() + &rd[1..];
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}ldr {rd}, {mem}")
            }
            &Inst::FpuStore16 { rd, ref mem, .. } => {
                let rd = pretty_print_vreg_scalar(rd, ScalarSize::Size16);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}str {rd}, {mem}")
            }
            &Inst::FpuStore32 { rd, ref mem, .. } => {
                let rd = pretty_print_vreg_scalar(rd, ScalarSize::Size32);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}str {rd}, {mem}")
            }
            &Inst::FpuStore64 { rd, ref mem, .. } => {
                let rd = pretty_print_vreg_scalar(rd, ScalarSize::Size64);
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}str {rd}, {mem}")
            }
            &Inst::FpuStore128 { rd, ref mem, .. } => {
                let rd = pretty_print_reg(rd);
                let rd = "q".to_string() + &rd[1..];
                let mem = mem.clone();
                let access_ty = self.mem_type().unwrap();
                let (mem_str, mem) = mem_finalize_for_show(&mem, access_ty, state, &[]);
                format!("{mem_str}str {rd}, {mem}")
            }
            &Inst::FpuLoadP64 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_vreg_scalar(rt.to_reg(), ScalarSize::Size64);
                let rt2 = pretty_print_vreg_scalar(rt2.to_reg(), ScalarSize::Size64);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();

                format!("ldp {rt}, {rt2}, {mem}")
            }
            &Inst::FpuStoreP64 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_vreg_scalar(rt, ScalarSize::Size64);
                let rt2 = pretty_print_vreg_scalar(rt2, ScalarSize::Size64);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();

                format!("stp {rt}, {rt2}, {mem}")
            }
            &Inst::FpuLoadP128 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_vreg_scalar(rt.to_reg(), ScalarSize::Size128);
                let rt2 = pretty_print_vreg_scalar(rt2.to_reg(), ScalarSize::Size128);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();

                format!("ldp {rt}, {rt2}, {mem}")
            }
            &Inst::FpuStoreP128 {
                rt, rt2, ref mem, ..
            } => {
                let rt = pretty_print_vreg_scalar(rt, ScalarSize::Size128);
                let rt2 = pretty_print_vreg_scalar(rt2, ScalarSize::Size128);
                let mem = mem.clone();
                let mem = mem.pretty_print_default();

                format!("stp {rt}, {rt2}, {mem}")
            }
            &Inst::FpuToInt { op, rd, rn } => {
                let (op, sizesrc, sizedest) = match op {
                    FpuToIntOp::F32ToI32 => ("fcvtzs", ScalarSize::Size32, OperandSize::Size32),
                    FpuToIntOp::F32ToU32 => ("fcvtzu", ScalarSize::Size32, OperandSize::Size32),
                    FpuToIntOp::F32ToI64 => ("fcvtzs", ScalarSize::Size32, OperandSize::Size64),
                    FpuToIntOp::F32ToU64 => ("fcvtzu", ScalarSize::Size32, OperandSize::Size64),
                    FpuToIntOp::F64ToI32 => ("fcvtzs", ScalarSize::Size64, OperandSize::Size32),
                    FpuToIntOp::F64ToU32 => ("fcvtzu", ScalarSize::Size64, OperandSize::Size32),
                    FpuToIntOp::F64ToI64 => ("fcvtzs", ScalarSize::Size64, OperandSize::Size64),
                    FpuToIntOp::F64ToU64 => ("fcvtzu", ScalarSize::Size64, OperandSize::Size64),
                };
                let rd = pretty_print_ireg(rd.to_reg(), sizedest);
                let rn = pretty_print_vreg_scalar(rn, sizesrc);
                format!("{op} {rd}, {rn}")
            }
            &Inst::IntToFpu { op, rd, rn } => {
                let (op, sizesrc, sizedest) = match op {
                    IntToFpuOp::I32ToF32 => ("scvtf", OperandSize::Size32, ScalarSize::Size32),
                    IntToFpuOp::U32ToF32 => ("ucvtf", OperandSize::Size32, ScalarSize::Size32),
                    IntToFpuOp::I64ToF32 => ("scvtf", OperandSize::Size64, ScalarSize::Size32),
                    IntToFpuOp::U64ToF32 => ("ucvtf", OperandSize::Size64, ScalarSize::Size32),
                    IntToFpuOp::I32ToF64 => ("scvtf", OperandSize::Size32, ScalarSize::Size64),
                    IntToFpuOp::U32ToF64 => ("ucvtf", OperandSize::Size32, ScalarSize::Size64),
                    IntToFpuOp::I64ToF64 => ("scvtf", OperandSize::Size64, ScalarSize::Size64),
                    IntToFpuOp::U64ToF64 => ("ucvtf", OperandSize::Size64, ScalarSize::Size64),
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), sizedest);
                let rn = pretty_print_ireg(rn, sizesrc);
                format!("{op} {rd}, {rn}")
            }
            &Inst::FpuCSel16 { rd, rn, rm, cond } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size16);
                let rn = pretty_print_vreg_scalar(rn, ScalarSize::Size16);
                let rm = pretty_print_vreg_scalar(rm, ScalarSize::Size16);
                let cond = cond.pretty_print(0);
                format!("fcsel {rd}, {rn}, {rm}, {cond}")
            }
            &Inst::FpuCSel32 { rd, rn, rm, cond } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size32);
                let rn = pretty_print_vreg_scalar(rn, ScalarSize::Size32);
                let rm = pretty_print_vreg_scalar(rm, ScalarSize::Size32);
                let cond = cond.pretty_print(0);
                format!("fcsel {rd}, {rn}, {rm}, {cond}")
            }
            &Inst::FpuCSel64 { rd, rn, rm, cond } => {
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size64);
                let rn = pretty_print_vreg_scalar(rn, ScalarSize::Size64);
                let rm = pretty_print_vreg_scalar(rm, ScalarSize::Size64);
                let cond = cond.pretty_print(0);
                format!("fcsel {rd}, {rn}, {rm}, {cond}")
            }
            &Inst::FpuRound { op, rd, rn } => {
                let (inst, size) = match op {
                    FpuRoundMode::Minus32 => ("frintm", ScalarSize::Size32),
                    FpuRoundMode::Minus64 => ("frintm", ScalarSize::Size64),
                    FpuRoundMode::Plus32 => ("frintp", ScalarSize::Size32),
                    FpuRoundMode::Plus64 => ("frintp", ScalarSize::Size64),
                    FpuRoundMode::Zero32 => ("frintz", ScalarSize::Size32),
                    FpuRoundMode::Zero64 => ("frintz", ScalarSize::Size64),
                    FpuRoundMode::Nearest32 => ("frintn", ScalarSize::Size32),
                    FpuRoundMode::Nearest64 => ("frintn", ScalarSize::Size64),
                    FpuRoundMode::TiesAway32 => ("frinta", ScalarSize::Size32),
                    FpuRoundMode::TiesAway64 => ("frinta", ScalarSize::Size64),
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size);
                let rn = pretty_print_vreg_scalar(rn, size);
                format!("{inst} {rd}, {rn}")
            }
            &Inst::MovToFpu { rd, rn, size } => {
                let operand_size = size.operand_size();
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, operand_size);
                format!("fmov {rd}, {rn}")
            }
            &Inst::FpuMoveFPImm { rd, imm, size } => {
                let imm = imm.pretty_print(0);
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size);

                format!("fmov {rd}, {imm}")
            }
            &Inst::MovToVec {
                rd,
                ri,
                rn,
                idx,
                size,
            } => {
                let rd = pretty_print_vreg_element(rd.to_reg(), idx as usize, size.lane_size());
                let ri = pretty_print_vreg_element(ri, idx as usize, size.lane_size());
                let rn = pretty_print_ireg(rn, size.operand_size());
                format!("mov {rd}, {ri}, {rn}")
            }
            &Inst::MovFromVec { rd, rn, idx, size } => {
                let op = match size {
                    ScalarSize::Size8 => "umov",
                    ScalarSize::Size16 => "umov",
                    ScalarSize::Size32 => "mov",
                    ScalarSize::Size64 => "mov",
                    _ => unimplemented!(),
                };
                let rd = pretty_print_ireg(rd.to_reg(), size.operand_size());
                let rn = pretty_print_vreg_element(rn, idx as usize, size);
                format!("{op} {rd}, {rn}")
            }
            &Inst::MovFromVecSigned {
                rd,
                rn,
                idx,
                size,
                scalar_size,
            } => {
                let rd = pretty_print_ireg(rd.to_reg(), scalar_size);
                let rn = pretty_print_vreg_element(rn, idx as usize, size.lane_size());
                format!("smov {rd}, {rn}")
            }
            &Inst::VecDup { rd, rn, size } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size.operand_size());
                format!("dup {rd}, {rn}")
            }
            &Inst::VecDupFromFpu { rd, rn, size, lane } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_vreg_element(rn, lane.into(), size.lane_size());
                format!("dup {rd}, {rn}")
            }
            &Inst::VecDupFPImm { rd, imm, size } => {
                let imm = imm.pretty_print(0);
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);

                format!("fmov {rd}, {imm}")
            }
            &Inst::VecDupImm {
                rd,
                imm,
                invert,
                size,
            } => {
                let imm = imm.pretty_print(0);
                let op = if invert { "mvni" } else { "movi" };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);

                format!("{op} {rd}, {imm}")
            }
            &Inst::VecExtend {
                t,
                rd,
                rn,
                high_half,
                lane_size,
            } => {
                let vec64 = VectorSize::from_lane_size(lane_size.narrow(), false);
                let vec128 = VectorSize::from_lane_size(lane_size.narrow(), true);
                let rd_size = VectorSize::from_lane_size(lane_size, true);
                let (op, rn_size) = match (t, high_half) {
                    (VecExtendOp::Sxtl, false) => ("sxtl", vec64),
                    (VecExtendOp::Sxtl, true) => ("sxtl2", vec128),
                    (VecExtendOp::Uxtl, false) => ("uxtl", vec64),
                    (VecExtendOp::Uxtl, true) => ("uxtl2", vec128),
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), rd_size);
                let rn = pretty_print_vreg_vector(rn, rn_size);
                format!("{op} {rd}, {rn}")
            }
            &Inst::VecMovElement {
                rd,
                ri,
                rn,
                dest_idx,
                src_idx,
                size,
            } => {
                let rd =
                    pretty_print_vreg_element(rd.to_reg(), dest_idx as usize, size.lane_size());
                let ri = pretty_print_vreg_element(ri, dest_idx as usize, size.lane_size());
                let rn = pretty_print_vreg_element(rn, src_idx as usize, size.lane_size());
                format!("mov {rd}, {ri}, {rn}")
            }
            &Inst::VecRRLong {
                op,
                rd,
                rn,
                high_half,
            } => {
                let (op, rd_size, size, suffix) = match (op, high_half) {
                    (VecRRLongOp::Fcvtl16, false) => {
                        ("fcvtl", VectorSize::Size32x4, VectorSize::Size16x4, "")
                    }
                    (VecRRLongOp::Fcvtl16, true) => {
                        ("fcvtl2", VectorSize::Size32x4, VectorSize::Size16x8, "")
                    }
                    (VecRRLongOp::Fcvtl32, false) => {
                        ("fcvtl", VectorSize::Size64x2, VectorSize::Size32x2, "")
                    }
                    (VecRRLongOp::Fcvtl32, true) => {
                        ("fcvtl2", VectorSize::Size64x2, VectorSize::Size32x4, "")
                    }
                    (VecRRLongOp::Shll8, false) => {
                        ("shll", VectorSize::Size16x8, VectorSize::Size8x8, ", #8")
                    }
                    (VecRRLongOp::Shll8, true) => {
                        ("shll2", VectorSize::Size16x8, VectorSize::Size8x16, ", #8")
                    }
                    (VecRRLongOp::Shll16, false) => {
                        ("shll", VectorSize::Size32x4, VectorSize::Size16x4, ", #16")
                    }
                    (VecRRLongOp::Shll16, true) => {
                        ("shll2", VectorSize::Size32x4, VectorSize::Size16x8, ", #16")
                    }
                    (VecRRLongOp::Shll32, false) => {
                        ("shll", VectorSize::Size64x2, VectorSize::Size32x2, ", #32")
                    }
                    (VecRRLongOp::Shll32, true) => {
                        ("shll2", VectorSize::Size64x2, VectorSize::Size32x4, ", #32")
                    }
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), rd_size);
                let rn = pretty_print_vreg_vector(rn, size);

                format!("{op} {rd}, {rn}{suffix}")
            }
            &Inst::VecRRNarrowLow {
                op,
                rd,
                rn,
                lane_size,
                ..
            }
            | &Inst::VecRRNarrowHigh {
                op,
                rd,
                rn,
                lane_size,
                ..
            } => {
                let vec64 = VectorSize::from_lane_size(lane_size, false);
                let vec128 = VectorSize::from_lane_size(lane_size, true);
                let rn_size = VectorSize::from_lane_size(lane_size.widen(), true);
                let high_half = match self {
                    &Inst::VecRRNarrowLow { .. } => false,
                    &Inst::VecRRNarrowHigh { .. } => true,
                    _ => unreachable!(),
                };
                let (op, rd_size) = match (op, high_half) {
                    (VecRRNarrowOp::Xtn, false) => ("xtn", vec64),
                    (VecRRNarrowOp::Xtn, true) => ("xtn2", vec128),
                    (VecRRNarrowOp::Sqxtn, false) => ("sqxtn", vec64),
                    (VecRRNarrowOp::Sqxtn, true) => ("sqxtn2", vec128),
                    (VecRRNarrowOp::Sqxtun, false) => ("sqxtun", vec64),
                    (VecRRNarrowOp::Sqxtun, true) => ("sqxtun2", vec128),
                    (VecRRNarrowOp::Uqxtn, false) => ("uqxtn", vec64),
                    (VecRRNarrowOp::Uqxtn, true) => ("uqxtn2", vec128),
                    (VecRRNarrowOp::Fcvtn, false) => ("fcvtn", vec64),
                    (VecRRNarrowOp::Fcvtn, true) => ("fcvtn2", vec128),
                    (VecRRNarrowOp::Bfcvtn, false) => ("bfcvtn", vec64),
                    (VecRRNarrowOp::Bfcvtn, true) => ("bfcvtn2", vec128),
                };
                let rn = pretty_print_vreg_vector(rn, rn_size);
                let rd = pretty_print_vreg_vector(rd.to_reg(), rd_size);
                let ri = match self {
                    &Inst::VecRRNarrowLow { .. } => "".to_string(),
                    &Inst::VecRRNarrowHigh { ri, .. } => {
                        format!("{}, ", pretty_print_vreg_vector(ri, rd_size))
                    }
                    _ => unreachable!(),
                };

                format!("{op} {rd}, {ri}{rn}")
            }
            &Inst::VecRRPair { op, rd, rn } => {
                let op = match op {
                    VecPairOp::Addp => "addp",
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), ScalarSize::Size64);
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size64x2);

                format!("{op} {rd}, {rn}")
            }
            &Inst::VecRRPairLong { op, rd, rn } => {
                let (op, dest, src) = match op {
                    VecRRPairLongOp::Saddlp8 => {
                        ("saddlp", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    VecRRPairLongOp::Saddlp16 => {
                        ("saddlp", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    VecRRPairLongOp::Uaddlp8 => {
                        ("uaddlp", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    VecRRPairLongOp::Uaddlp16 => {
                        ("uaddlp", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), dest);
                let rn = pretty_print_vreg_vector(rn, src);

                format!("{op} {rd}, {rn}")
            }
            &Inst::VecRRR {
                rd,
                rn,
                rm,
                alu_op,
                size,
            } => {
                let (op, size) = match alu_op {
                    VecALUOp::Sqadd => ("sqadd", size),
                    VecALUOp::Uqadd => ("uqadd", size),
                    VecALUOp::Sqsub => ("sqsub", size),
                    VecALUOp::Uqsub => ("uqsub", size),
                    VecALUOp::Cmeq => ("cmeq", size),
                    VecALUOp::Cmge => ("cmge", size),
                    VecALUOp::Cmgt => ("cmgt", size),
                    VecALUOp::Cmhs => ("cmhs", size),
                    VecALUOp::Cmhi => ("cmhi", size),
                    VecALUOp::Fcmeq => ("fcmeq", size),
                    VecALUOp::Fcmgt => ("fcmgt", size),
                    VecALUOp::Fcmge => ("fcmge", size),
                    VecALUOp::Umaxp => ("umaxp", size),
                    VecALUOp::Add => ("add", size),
                    VecALUOp::Sub => ("sub", size),
                    VecALUOp::Mul => ("mul", size),
                    VecALUOp::Sshl => ("sshl", size),
                    VecALUOp::Ushl => ("ushl", size),
                    VecALUOp::Umin => ("umin", size),
                    VecALUOp::Smin => ("smin", size),
                    VecALUOp::Umax => ("umax", size),
                    VecALUOp::Smax => ("smax", size),
                    VecALUOp::Urhadd => ("urhadd", size),
                    VecALUOp::Uhadd => ("uhadd", size),
                    VecALUOp::Uabd => ("uabd", size),
                    VecALUOp::Sabd => ("sabd", size),
                    VecALUOp::Fadd => ("fadd", size),
                    VecALUOp::Fsub => ("fsub", size),
                    VecALUOp::Fdiv => ("fdiv", size),
                    VecALUOp::Fmax => ("fmax", size),
                    VecALUOp::Fmin => ("fmin", size),
                    VecALUOp::Fmaxnm => ("fmaxnm", size),
                    VecALUOp::Fminnm => ("fminnm", size),
                    VecALUOp::Fmul => ("fmul", size),
                    VecALUOp::Addp => ("addp", size),
                    VecALUOp::Zip1 => ("zip1", size),
                    VecALUOp::Zip2 => ("zip2", size),
                    VecALUOp::Sqrdmulh => ("sqrdmulh", size),
                    VecALUOp::Uzp1 => ("uzp1", size),
                    VecALUOp::Uzp2 => ("uzp2", size),
                    VecALUOp::Trn1 => ("trn1", size),
                    VecALUOp::Trn2 => ("trn2", size),

                    // Lane division does not affect bitwise operations.
                    // However, when printing, use 8-bit lane division to conform to ARM formatting.
                    VecALUOp::And => ("and", size.as_scalar8_vector()),
                    VecALUOp::Bic => ("bic", size.as_scalar8_vector()),
                    VecALUOp::Orr => ("orr", size.as_scalar8_vector()),
                    VecALUOp::Orn => ("orn", size.as_scalar8_vector()),
                    VecALUOp::Eor => ("eor", size.as_scalar8_vector()),
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_vreg_vector(rn, size);
                let rm = pretty_print_vreg_vector(rm, size);
                format!("{op} {rd}, {rn}, {rm}")
            }
            &Inst::VecRRRMod {
                rd,
                ri,
                rn,
                rm,
                alu_op,
                size,
            } => {
                let (op, size) = match alu_op {
                    VecALUModOp::Bsl => ("bsl", VectorSize::Size8x16),
                    // PLIRON (`PLIRON_A64_BITBIF`).
                    VecALUModOp::Bit => ("bit", VectorSize::Size8x16),
                    VecALUModOp::Bif => ("bif", VectorSize::Size8x16),
                    VecALUModOp::Fmla => ("fmla", size),
                    VecALUModOp::Fmls => ("fmls", size),
                    // Note: the real operand arrangement is .4s, .16b, .16b;
                    // this debug print renders all lanes as .4s.
                    VecALUModOp::Mla => ("mla", size),
                    VecALUModOp::Mls => ("mls", size),
                    VecALUModOp::Sdot => ("sdot", VectorSize::Size32x4),
                    VecALUModOp::Udot => ("udot", VectorSize::Size32x4),
                    VecALUModOp::Usdot => ("usdot", VectorSize::Size32x4),
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let ri = pretty_print_vreg_vector(ri, size);
                let rn = pretty_print_vreg_vector(rn, size);
                let rm = pretty_print_vreg_vector(rm, size);
                format!("{op} {rd}, {ri}, {rn}, {rm}")
            }
            &Inst::VecFmlaElem {
                rd,
                ri,
                rn,
                rm,
                alu_op,
                size,
                idx,
            } => {
                let (op, size) = match alu_op {
                    VecALUModOp::Fmla => ("fmla", size),
                    VecALUModOp::Fmls => ("fmls", size),
                    _ => unreachable!(),
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let ri = pretty_print_vreg_vector(ri, size);
                let rn = pretty_print_vreg_vector(rn, size);
                let rm = pretty_print_vreg_element(rm, idx.into(), size.lane_size());
                format!("{op} {rd}, {ri}, {rn}, {rm}")
            }
            &Inst::VecFmulElem {
                rd,
                rn,
                rm,
                size,
                idx,
            } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_vreg_vector(rn, size);
                let rm = pretty_print_vreg_element(rm, idx.into(), size.lane_size());
                format!("fmul {rd}, {rn}, {rm}")
            }
            &Inst::VecRRRLong {
                rd,
                rn,
                rm,
                alu_op,
                high_half,
            } => {
                let (op, dest_size, src_size) = match (alu_op, high_half) {
                    (VecRRRLongOp::Smull8, false) => {
                        ("smull", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Smull8, true) => {
                        ("smull2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Smull16, false) => {
                        ("smull", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Smull16, true) => {
                        ("smull2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Smull32, false) => {
                        ("smull", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Smull32, true) => {
                        ("smull2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongOp::Umull8, false) => {
                        ("umull", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Umull8, true) => {
                        ("umull2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Umull16, false) => {
                        ("umull", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Umull16, true) => {
                        ("umull2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Umull32, false) => {
                        ("umull", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Umull32, true) => {
                        ("umull2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongOp::Saddw8, false) => {
                        ("saddw", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Saddw8, true) => {
                        ("saddw2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Saddw16, false) => {
                        ("saddw", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Saddw16, true) => {
                        ("saddw2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Saddw32, false) => {
                        ("saddw", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Saddw32, true) => {
                        ("saddw2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongOp::Uaddw8, false) => {
                        ("uaddw", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Uaddw8, true) => {
                        ("uaddw2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Uaddw16, false) => {
                        ("uaddw", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Uaddw16, true) => {
                        ("uaddw2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Uaddw32, false) => {
                        ("uaddw", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Uaddw32, true) => {
                        ("uaddw2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongOp::Saddl8, false) => {
                        ("saddl", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Saddl8, true) => {
                        ("saddl2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Saddl16, false) => {
                        ("saddl", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Saddl16, true) => {
                        ("saddl2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Saddl32, false) => {
                        ("saddl", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Saddl32, true) => {
                        ("saddl2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongOp::Uaddl8, false) => {
                        ("uaddl", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Uaddl8, true) => {
                        ("uaddl2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Uaddl16, false) => {
                        ("uaddl", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Uaddl16, true) => {
                        ("uaddl2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Uaddl32, false) => {
                        ("uaddl", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Uaddl32, true) => {
                        ("uaddl2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongOp::Uabdl8, false) => {
                        ("uabdl", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongOp::Uabdl8, true) => {
                        ("uabdl2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongOp::Uabdl16, false) => {
                        ("uabdl", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongOp::Uabdl16, true) => {
                        ("uabdl2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongOp::Uabdl32, false) => {
                        ("uabdl", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongOp::Uabdl32, true) => {
                        ("uabdl2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                };
                // Widening adds (`saddw`/`uaddw`) take the wide accumulator
                // as `Vn`; the multiplies' `Vn` is narrow like `Vm`.
                let rn_size = match alu_op {
                    VecRRRLongOp::Saddw8
                    | VecRRRLongOp::Saddw16
                    | VecRRRLongOp::Saddw32
                    | VecRRRLongOp::Uaddw8
                    | VecRRRLongOp::Uaddw16
                    | VecRRRLongOp::Uaddw32 => dest_size,
                    _ => src_size,
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), dest_size);
                let rn = pretty_print_vreg_vector(rn, rn_size);
                let rm = pretty_print_vreg_vector(rm, src_size);
                format!("{op} {rd}, {rn}, {rm}")
            }
            &Inst::VecRRRLongMod {
                rd,
                ri,
                rn,
                rm,
                alu_op,
                high_half,
            } => {
                let (op, dest_size, src_size) = match (alu_op, high_half) {
                    (VecRRRLongModOp::Umlal8, false) => {
                        ("umlal", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongModOp::Umlal8, true) => {
                        ("umlal2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongModOp::Umlal16, false) => {
                        ("umlal", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongModOp::Umlal16, true) => {
                        ("umlal2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongModOp::Umlal32, false) => {
                        ("umlal", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongModOp::Umlal32, true) => {
                        ("umlal2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                    (VecRRRLongModOp::Smlal8, false) => {
                        ("smlal", VectorSize::Size16x8, VectorSize::Size8x8)
                    }
                    (VecRRRLongModOp::Smlal8, true) => {
                        ("smlal2", VectorSize::Size16x8, VectorSize::Size8x16)
                    }
                    (VecRRRLongModOp::Smlal16, false) => {
                        ("smlal", VectorSize::Size32x4, VectorSize::Size16x4)
                    }
                    (VecRRRLongModOp::Smlal16, true) => {
                        ("smlal2", VectorSize::Size32x4, VectorSize::Size16x8)
                    }
                    (VecRRRLongModOp::Smlal32, false) => {
                        ("smlal", VectorSize::Size64x2, VectorSize::Size32x2)
                    }
                    (VecRRRLongModOp::Smlal32, true) => {
                        ("smlal2", VectorSize::Size64x2, VectorSize::Size32x4)
                    }
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), dest_size);
                let ri = pretty_print_vreg_vector(ri, dest_size);
                let rn = pretty_print_vreg_vector(rn, src_size);
                let rm = pretty_print_vreg_vector(rm, src_size);
                format!("{op} {rd}, {ri}, {rn}, {rm}")
            }
            &Inst::VecMisc { op, rd, rn, size } => {
                let (op, size, suffix) = match op {
                    VecMisc2::Neg => ("neg", size, ""),
                    VecMisc2::Abs => ("abs", size, ""),
                    VecMisc2::Fabs => ("fabs", size, ""),
                    VecMisc2::Fneg => ("fneg", size, ""),
                    VecMisc2::Fsqrt => ("fsqrt", size, ""),
                    VecMisc2::Rev16 => ("rev16", size, ""),
                    VecMisc2::Rev32 => ("rev32", size, ""),
                    VecMisc2::Rev64 => ("rev64", size, ""),
                    VecMisc2::Fcvtzs => ("fcvtzs", size, ""),
                    VecMisc2::Fcvtzu => ("fcvtzu", size, ""),
                    VecMisc2::Fcvtau => ("fcvtau", size, ""),
                    VecMisc2::Scvtf => ("scvtf", size, ""),
                    VecMisc2::Ucvtf => ("ucvtf", size, ""),
                    VecMisc2::Frintn => ("frintn", size, ""),
                    VecMisc2::Frintz => ("frintz", size, ""),
                    VecMisc2::Frintm => ("frintm", size, ""),
                    VecMisc2::Frintp => ("frintp", size, ""),
                    VecMisc2::Frinta => ("frinta", size, ""),
                    VecMisc2::Cnt => ("cnt", size, ""),
                    VecMisc2::Cmeq0 => ("cmeq", size, ", #0"),
                    VecMisc2::Cmge0 => ("cmge", size, ", #0"),
                    VecMisc2::Cmgt0 => ("cmgt", size, ", #0"),
                    VecMisc2::Cmle0 => ("cmle", size, ", #0"),
                    VecMisc2::Cmlt0 => ("cmlt", size, ", #0"),
                    VecMisc2::Fcmeq0 => ("fcmeq", size, ", #0.0"),
                    VecMisc2::Fcmge0 => ("fcmge", size, ", #0.0"),
                    VecMisc2::Fcmgt0 => ("fcmgt", size, ", #0.0"),
                    VecMisc2::Fcmle0 => ("fcmle", size, ", #0.0"),
                    VecMisc2::Fcmlt0 => ("fcmlt", size, ", #0.0"),

                    // Lane division does not affect bitwise operations.
                    // However, when printing, use 8-bit lane division to conform to ARM formatting.
                    VecMisc2::Not => ("mvn", size.as_scalar8_vector(), ""),
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_vreg_vector(rn, size);
                format!("{op} {rd}, {rn}{suffix}")
            }
            &Inst::VecLanes { op, rd, rn, size } => {
                let op = match op {
                    VecLanesOp::Uminv => "uminv",
                    VecLanesOp::Addv => "addv",
                };
                let rd = pretty_print_vreg_scalar(rd.to_reg(), size.lane_size());
                let rn = pretty_print_vreg_vector(rn, size);
                format!("{op} {rd}, {rn}")
            }
            &Inst::VecShiftImm {
                op,
                rd,
                rn,
                size,
                imm,
            } => {
                let (op, nsize) = match op {
                    VecShiftImmOp::Shl => ("shl", size),
                    VecShiftImmOp::Ushr => ("ushr", size),
                    VecShiftImmOp::Sshr => ("sshr", size),
                    VecShiftImmOp::Shrn => ("shrn", VectorSize::from_lane_size(size.lane_size().widen(), true)),
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_vreg_vector(rn, nsize);
                format!("{op} {rd}, {rn}, #{imm}")
            }
            &Inst::VecShiftImmMod {
                op,
                rd,
                ri,
                rn,
                size,
                imm,
            } => {
                let op = match op {
                    VecShiftImmModOp::Sli => "sli",
                };
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let ri = pretty_print_vreg_vector(ri, size);
                let rn = pretty_print_vreg_vector(rn, size);
                format!("{op} {rd}, {ri}, {rn}, #{imm}")
            }
            &Inst::VecExtract { rd, rn, rm, imm4 } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size8x16);
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size8x16);
                let rm = pretty_print_vreg_vector(rm, VectorSize::Size8x16);
                format!("ext {rd}, {rn}, {rm}, #{imm4}")
            }
            &Inst::VecCrypto3 { op, rd, rn, rm, .. } => {
                let (rd, rn, rm) = (
                    pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size32x4),
                    pretty_print_vreg_vector(rn, VectorSize::Size32x4),
                    pretty_print_vreg_vector(rm, VectorSize::Size32x4),
                );
                format!("{} {rd}, {rn}, {rm}", op.mnemonic())
            }
            &Inst::VecCrypto2 { op, rd, rn, .. } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size32x4);
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size32x4);
                format!("{} {rd}, {rn}", op.mnemonic())
            }
            &Inst::VecCryptoPure { op, rd, rn, rm } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size32x4);
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size32x4);
                if op.is_pmull() {
                    let rm = pretty_print_vreg_vector(rm, VectorSize::Size64x2);
                    format!("{} {rd}, {rn}, {rm}", op.mnemonic())
                } else {
                    format!("{} {rd}, {rn}", op.mnemonic())
                }
            }
            &Inst::VecTbl { rd, rn, rm } => {
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size8x16);
                let rm = pretty_print_vreg_vector(rm, VectorSize::Size8x16);
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size8x16);
                format!("tbl {rd}, {{ {rn} }}, {rm}")
            }
            &Inst::VecTblExt { rd, ri, rn, rm } => {
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size8x16);
                let rm = pretty_print_vreg_vector(rm, VectorSize::Size8x16);
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size8x16);
                let ri = pretty_print_vreg_vector(ri, VectorSize::Size8x16);
                format!("tbx {rd}, {ri}, {{ {rn} }}, {rm}")
            }
            &Inst::VecTbl2 { rd, rn, rn2, rm } => {
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size8x16);
                let rn2 = pretty_print_vreg_vector(rn2, VectorSize::Size8x16);
                let rm = pretty_print_vreg_vector(rm, VectorSize::Size8x16);
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size8x16);
                format!("tbl {rd}, {{ {rn}, {rn2} }}, {rm}")
            }
            &Inst::VecTbl2Ext {
                rd,
                ri,
                rn,
                rn2,
                rm,
            } => {
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size8x16);
                let rn2 = pretty_print_vreg_vector(rn2, VectorSize::Size8x16);
                let rm = pretty_print_vreg_vector(rm, VectorSize::Size8x16);
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size8x16);
                let ri = pretty_print_vreg_vector(ri, VectorSize::Size8x16);
                format!("tbx {rd}, {ri}, {{ {rn}, {rn2} }}, {rm}")
            }
            &Inst::VecLd3 { rd1, rd2, rd3, rn, size, .. } => {
                let r: Vec<String> = [rd1, rd2, rd3]
                    .iter()
                    .map(|r| pretty_print_vreg_vector(r.to_reg(), size))
                    .collect();
                format!("ld3 {{ {} }}, [{}]", r.join(", "), pretty_print_reg(rn))
            }
            &Inst::VecLd4 { rd1, rd2, rd3, rd4, rn, size, .. } => {
                let r: Vec<String> = [rd1, rd2, rd3, rd4]
                    .iter()
                    .map(|r| pretty_print_vreg_vector(r.to_reg(), size))
                    .collect();
                format!("ld4 {{ {} }}, [{}]", r.join(", "), pretty_print_reg(rn))
            }
            &Inst::VecSt3 { rt1, rt2, rt3, rn, size, .. } => {
                let r: Vec<String> =
                    [rt1, rt2, rt3].iter().map(|&r| pretty_print_vreg_vector(r, size)).collect();
                format!("st3 {{ {} }}, [{}]", r.join(", "), pretty_print_reg(rn))
            }
            &Inst::VecSt4 { rt1, rt2, rt3, rt4, rn, size, .. } => {
                let r: Vec<String> =
                    [rt1, rt2, rt3, rt4].iter().map(|&r| pretty_print_vreg_vector(r, size)).collect();
                format!("st4 {{ {} }}, [{}]", r.join(", "), pretty_print_reg(rn))
            }
            &Inst::VecLoadReplicate { rd, rn, size, .. } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), size);
                let rn = pretty_print_reg(rn);

                format!("ld1r {{ {rd} }}, [{rn}]")
            }
            &Inst::VecCSel { rd, rn, rm, cond } => {
                let rd = pretty_print_vreg_vector(rd.to_reg(), VectorSize::Size8x16);
                let rn = pretty_print_vreg_vector(rn, VectorSize::Size8x16);
                let rm = pretty_print_vreg_vector(rm, VectorSize::Size8x16);
                let cond = cond.pretty_print(0);
                format!("vcsel {rd}, {rn}, {rm}, {cond} (if-then-else diamond)")
            }
            &Inst::MovToNZCV { rn } => {
                let rn = pretty_print_reg(rn);
                format!("msr nzcv, {rn}")
            }
            &Inst::MovFromNZCV { rd } => {
                let rd = pretty_print_reg(rd.to_reg());
                format!("mrs {rd}, nzcv")
            }
            // Special case when `immr == 0` so that zero- and sign-extending
            // operations use the appropriate aliases, preserving the behavior
            // of the old `Inst::Extend` instruction.
            &Inst::BitfieldMove {
                size,
                bfm_op,
                rd,
                rn,
                immr: UImm6 { imm: 0 },
                imms,
            } => {
                let from_bits = imms.value() + 1;
                let op = match (bfm_op, size, from_bits) {
                    (BfmOp::UBfm, OperandSize::Size32, 8) => "uxtb",
                    (BfmOp::UBfm, OperandSize::Size32, 16) => "uxth",
                    (BfmOp::SBfm, _, 8) => "sxtb",
                    (BfmOp::SBfm, _, 16) => "sxth",
                    (BfmOp::SBfm, OperandSize::Size64, 32) => "sxtw",
                    (BfmOp::UBfm, _, _) => "ubfx",
                    (BfmOp::SBfm, _, _) => "sbfx",
                };
                if op == "sbfx" || op == "ubfx" {
                    let rd = pretty_print_ireg(rd.to_reg(), size);
                    let rn = pretty_print_ireg(rn, size);
                    format!("{op} {rd}, {rn}, #0, #{from_bits}")
                } else {
                    let rd = pretty_print_ireg(rd.to_reg(), size);
                    let rn = pretty_print_ireg(rn, OperandSize::Size32);
                    format!("{op} {rd}, {rn}")
                }
            }
            &Inst::BitfieldMove {
                size,
                bfm_op,
                rd,
                rn,
                immr,
                imms,
            } => {
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let rn = pretty_print_ireg(rn, size);
                if bfm_op == BfmOp::UBfm {
                    // PLIRON: print the architectural aliases our bitfield
                    // fusion tests key on (`ubfiz`/`ubfx`, plus the shift
                    // special cases), as the pre-rebase UBfm variant did.
                    // Upstream prints the generic `ubfm` form; the encodings
                    // are identical.
                    let bits = u32::from(size.bits());
                    let (immr, imms) = (u32::from(immr.value()), u32::from(imms.value()));
                    if imms == bits - 1 && immr > 0 {
                        format!("lsr {rd}, {rn}, #{immr}")
                    } else if immr == imms + 1 {
                        format!("lsl {rd}, {rn}, #{}", bits - immr)
                    } else if immr > imms {
                        format!("ubfiz {rd}, {rn}, #{}, #{}", bits - immr, imms + 1)
                    } else {
                        format!("ubfx {rd}, {rn}, #{immr}, #{}", imms + 1 - immr)
                    }
                } else {
                    let op = bfm_op.op_str();
                    let immr = immr.pretty_print(0);
                    let imms = imms.pretty_print(0);
                    format!("{op} {rd}, {rn}, {immr}, {imms}")
                }
            }
            &Inst::BitfieldMoveMod {
                size,
                rd,
                ri,
                rn,
                immr,
                imms,
            } => {
                let rd = pretty_print_ireg(rd.to_reg(), size);
                let ri = pretty_print_ireg(ri, size);
                let rn = pretty_print_ireg(rn, size);
                let immr = immr.pretty_print(0);
                let imms = imms.pretty_print(0);
                format!("bfm {rd}, {ri}, {rn}, {immr}, {imms}")
            }
            &Inst::Call { ref info } => {
                let try_call = info
                    .try_call_info
                    .as_ref()
                    .map(|tci| pretty_print_try_call(tci))
                    .unwrap_or_default();
                format!("bl 0{try_call}")
            }
            &Inst::CallInd { ref info } => {
                let rn = pretty_print_reg(info.dest);
                let try_call = info
                    .try_call_info
                    .as_ref()
                    .map(|tci| pretty_print_try_call(tci))
                    .unwrap_or_default();
                format!("blr {rn}{try_call}")
            }
            &Inst::ReturnCall { ref info } => {
                let mut s = format!(
                    "return_call {:?} new_stack_arg_size:{}",
                    info.dest, info.new_stack_arg_size
                );
                for ret in &info.uses {
                    let preg = pretty_print_reg(ret.preg);
                    let vreg = pretty_print_reg(ret.vreg);
                    write!(&mut s, " {vreg}={preg}").unwrap();
                }
                s
            }
            &Inst::ReturnCallInd { ref info } => {
                let callee = pretty_print_reg(info.dest);
                let mut s = format!(
                    "return_call_ind {callee} new_stack_arg_size:{}",
                    info.new_stack_arg_size
                );
                for ret in &info.uses {
                    let preg = pretty_print_reg(ret.preg);
                    let vreg = pretty_print_reg(ret.vreg);
                    write!(&mut s, " {vreg}={preg}").unwrap();
                }
                s
            }
            &Inst::Args { ref args } => {
                let mut s = "args".to_string();
                for arg in args {
                    let preg = pretty_print_reg(arg.preg);
                    let def = pretty_print_reg(arg.vreg.to_reg());
                    write!(&mut s, " {def}={preg}").unwrap();
                }
                s
            }
            &Inst::Rets { ref rets } => {
                let mut s = "rets".to_string();
                for ret in rets {
                    let preg = pretty_print_reg(ret.preg);
                    let vreg = pretty_print_reg(ret.vreg);
                    write!(&mut s, " {vreg}={preg}").unwrap();
                }
                s
            }
            &Inst::Ret {} => "ret".to_string(),
            &Inst::AuthenticatedRet { key, is_hint } => {
                let key = match key {
                    APIKey::AZ => "az",
                    APIKey::BZ => "bz",
                    APIKey::ASP => "asp",
                    APIKey::BSP => "bsp",
                };
                match is_hint {
                    false => format!("reta{key}"),
                    true => format!("auti{key} ; ret"),
                }
            }
            &Inst::Jump { ref dest } => {
                let dest = dest.pretty_print(0);
                format!("b {dest}")
            }
            &Inst::CondBr {
                ref taken,
                ref not_taken,
                ref kind,
            } => {
                let taken = taken.pretty_print(0);
                let not_taken = not_taken.pretty_print(0);
                match kind {
                    &CondBrKind::Zero(reg, size) => {
                        let reg = pretty_print_reg_sized(reg, size);
                        format!("cbz {reg}, {taken} ; b {not_taken}")
                    }
                    &CondBrKind::NotZero(reg, size) => {
                        let reg = pretty_print_reg_sized(reg, size);
                        format!("cbnz {reg}, {taken} ; b {not_taken}")
                    }
                    &CondBrKind::Cond(c) => {
                        let c = c.pretty_print(0);
                        format!("b.{c} {taken} ; b {not_taken}")
                    }
                }
            }
            &Inst::TestBitAndBranch {
                kind,
                ref taken,
                ref not_taken,
                rn,
                bit,
            } => {
                let cond = match kind {
                    TestBitAndBranchKind::Z => "z",
                    TestBitAndBranchKind::NZ => "nz",
                };
                let taken = taken.pretty_print(0);
                let not_taken = not_taken.pretty_print(0);
                let rn = pretty_print_reg(rn);
                format!("tb{cond} {rn}, #{bit}, {taken} ; b {not_taken}")
            }
            &Inst::IndirectBr { rn, .. } => {
                let rn = pretty_print_reg(rn);
                format!("br {rn}")
            }
            &Inst::Brk => "brk #0xf000".to_string(),
            &Inst::Udf { .. } => "udf #0xc11f".to_string(),
            &Inst::TrapIf {
                ref kind,
                trap_code,
            } => match kind {
                &CondBrKind::Zero(reg, size) => {
                    let reg = pretty_print_reg_sized(reg, size);
                    format!("cbz {reg}, #trap={trap_code}")
                }
                &CondBrKind::NotZero(reg, size) => {
                    let reg = pretty_print_reg_sized(reg, size);
                    format!("cbnz {reg}, #trap={trap_code}")
                }
                &CondBrKind::Cond(c) => {
                    let c = c.pretty_print(0);
                    format!("b.{c} #trap={trap_code}")
                }
            },
            &Inst::Adr { rd, off } => {
                let rd = pretty_print_reg(rd.to_reg());
                format!("adr {rd}, pc+{off}")
            }
            &Inst::Adrp { rd, off } => {
                let rd = pretty_print_reg(rd.to_reg());
                // This instruction addresses 4KiB pages, so multiply it by the page size.
                let byte_offset = off * 4096;
                format!("adrp {rd}, pc+{byte_offset}")
            }
            &Inst::Word4 { data } => format!("data.i32 {data}"),
            &Inst::Word8 { data } => format!("data.i64 {data}"),
            &Inst::JTSequence {
                default,
                ref targets,
                ridx,
                rtmp1,
                rtmp2,
                checked,
            } => {
                let ridx = pretty_print_reg(ridx);
                let rtmp1 = pretty_print_reg(rtmp1.to_reg());
                let rtmp2 = pretty_print_reg(rtmp2.to_reg());
                let default_target = BranchTarget::Label(default).pretty_print(0);
                let guard = if checked {
                    // PLIRON: wasmtime#14826 clamp form (no default branch).
                    format!(
                        "mov {rtmp2}, #{} ; csel {rtmp2}, {ridx}, {rtmp2}, lo ; csdb ; ",
                        targets.len()
                    )
                } else {
                    format!("mov {rtmp2}, {ridx} ; ")
                };
                format!(
                    concat!(
                        "{}",
                        "adr {}, pc+16 ; ",
                        "ldrsw {}, [{}, {}, uxtw #2] ; ",
                        "add {}, {}, {} ; ",
                        "br {} ; ",
                        "jt_entries {:?} ; default {}"
                    ),
                    guard,
                    rtmp1,
                    rtmp2,
                    rtmp1,
                    rtmp2,
                    rtmp1,
                    rtmp1,
                    rtmp2,
                    rtmp1,
                    targets,
                    default_target
                )
            }
            &Inst::LoadExtNameGot { rd, ref name } => {
                let rd = pretty_print_reg(rd.to_reg());
                format!("load_ext_name_got {rd}, {name:?}")
            }
            &Inst::LoadExtNameNear {
                rd,
                ref name,
                offset,
            } => {
                let rd = pretty_print_reg(rd.to_reg());
                format!("load_ext_name_near {rd}, {name:?}+{offset}")
            }
            &Inst::LoadExtNameFar {
                rd,
                ref name,
                offset,
            } => {
                let rd = pretty_print_reg(rd.to_reg());
                format!("load_ext_name_far {rd}, {name:?}+{offset}")
            }
            &Inst::LoadAddr { rd, ref mem } => {
                // TODO: we really should find a better way to avoid duplication of
                // this logic between `emit()` and `show_rru()` -- a separate 1-to-N
                // expansion stage (i.e., legalization, but without the slow edit-in-place
                // of the existing legalization framework).
                let mem = mem.clone();
                let (mem_insts, mem, mem_post) =
                    mem_finalize(None, &mem, I8, state, &[rd.to_reg()]);
                let mut ret = String::new();
                for inst in mem_insts.into_iter() {
                    ret.push_str(&inst.print_with_state(&mut EmitState::default()));
                }
                let (reg, index_reg, offset) = match mem {
                    AMode::RegExtended { rn, rm, extendop } => (rn, Some((rm, extendop)), 0),
                    // PLIRON: `mem_finalize`'s large-offset form (patch 132).
                    AMode::RegReg { rn, rm } => (rn, Some((rm, ExtendOp::UXTX)), 0),
                    AMode::Unscaled { rn, simm9 } => (rn, None, simm9.value()),
                    AMode::UnsignedOffset { rn, uimm12 } => (rn, None, uimm12.value() as i32),
                    _ => panic!("Unsupported case for LoadAddr: {mem:?}"),
                };
                let abs_offset = if offset < 0 {
                    -offset as u64
                } else {
                    offset as u64
                };
                let alu_op = if offset < 0 { ALUOp::Sub } else { ALUOp::Add };

                if let Some((idx, extendop)) = index_reg {
                    let add = Inst::AluRRRExtend {
                        alu_op: ALUOp::Add,
                        size: OperandSize::Size64,
                        rd,
                        rn: reg,
                        rm: idx,
                        extendop,
                    };

                    ret.push_str(&add.print_with_state(&mut EmitState::default()));
                } else if offset == 0 {
                    let mov = Inst::gen_move(rd, reg, I64);
                    ret.push_str(&mov.print_with_state(&mut EmitState::default()));
                } else if let Some(imm12) = Imm12::maybe_from_u64(abs_offset) {
                    let add = Inst::AluRRImm12 {
                        alu_op,
                        size: OperandSize::Size64,
                        rd,
                        rn: reg,
                        imm12,
                    };
                    ret.push_str(&add.print_with_state(&mut EmitState::default()));
                } else {
                    // Mirror the `emit` side: `tmp2` when x17 is not
                    // allocatable, `rd` when it is and is not the base,
                    // a borrowed scratch otherwise (`PLIRON_X16`).
                    let (tmp, save) = if !x17_allocatable() {
                        (writable_tmp2_reg(), false)
                    } else if rd.to_reg() != reg {
                        (rd, false)
                    } else if !x16_allocatable() {
                        (writable_spilltmp_reg(), false)
                    } else {
                        let (tmp, save) = emit_scratch_reg(&[rd.to_reg()]);
                        if save {
                            ret.push_str(
                                &emit_scratch_save(tmp)
                                    .print_with_state(&mut EmitState::default()),
                            );
                        }
                        (Writable::from_reg(tmp), save)
                    };
                    for inst in Inst::load_constant(tmp, abs_offset).into_iter() {
                        ret.push_str(&inst.print_with_state(&mut EmitState::default()));
                    }
                    let add = Inst::AluRRR {
                        alu_op,
                        size: OperandSize::Size64,
                        rd,
                        rn: reg,
                        rm: tmp.to_reg(),
                    };
                    ret.push_str(&add.print_with_state(&mut EmitState::default()));
                    if save {
                        ret.push_str(
                            &emit_scratch_restore(tmp.to_reg())
                                .print_with_state(&mut EmitState::default()),
                        );
                    }
                }
                for inst in mem_post.into_iter() {
                    ret.push_str(&inst.print_with_state(&mut EmitState::default()));
                }
                ret
            }
            &Inst::Paci { key } => {
                let key = match key {
                    APIKey::AZ => "az",
                    APIKey::BZ => "bz",
                    APIKey::ASP => "asp",
                    APIKey::BSP => "bsp",
                };

                "paci".to_string() + key
            }
            &Inst::Xpaclri => "xpaclri".to_string(),
            &Inst::Bti { targets } => {
                let targets = match targets {
                    BranchTargetType::None => "",
                    BranchTargetType::C => " c",
                    BranchTargetType::J => " j",
                    BranchTargetType::JC => " jc",
                };

                "bti".to_string() + targets
            }
            &Inst::EmitIsland { needed_space } => format!("emit_island {needed_space}"),

            &Inst::ElfTlsGetAddr {
                ref symbol,
                rd,
                tmp,
            } => {
                let rd = pretty_print_reg(rd.to_reg());
                let tmp = pretty_print_reg(tmp.to_reg());
                format!("elf_tls_get_addr {}, {}, {}", rd, tmp, symbol.display(None))
            }
            &Inst::ElfTlsGetAddrOut {
                ref symbol,
                rd,
                tmp,
                out,
            } => {
                let rd = pretty_print_reg(rd.to_reg());
                let tmp = pretty_print_reg(tmp.to_reg());
                let out = pretty_print_reg(out.to_reg());
                format!("elf_tls_get_addr_out {}, {}, {}, {}", out, rd, tmp, symbol.display(None))
            }
            &Inst::MachOTlsGetAddr { ref symbol, rd } => {
                let rd = pretty_print_reg(rd.to_reg());
                format!("macho_tls_get_addr {}, {}", rd, symbol.display(None))
            }
            &Inst::Unwind { ref inst } => {
                format!("unwind {inst:?}")
            }
            &Inst::DummyUse { reg } => {
                let reg = pretty_print_reg(reg);
                format!("dummy_use {reg}")
            }
            &Inst::LabelAddress { dst, label } => {
                let dst = pretty_print_reg(dst.to_reg());
                format!("label_address {dst}, {label:?}")
            }
            &Inst::SequencePoint {} => {
                format!("sequence_point")
            }
            &Inst::StackProbeLoop { start, end, step } => {
                let start = pretty_print_reg(start.to_reg());
                let end = pretty_print_reg(end);
                let step = step.pretty_print(0);
                format!("stack_probe_loop {start}, {end}, {step}")
            }
            &Inst::InterruptPoll {
                dst,
                load_ptr,
                context,
                trap_code,
                next_load_ptr,
            } => {
                let dst = pretty_print_reg(dst.to_reg());
                let load_ptr = pretty_print_reg(load_ptr);
                let context = pretty_print_reg(context);
                let next_load_ptr = pretty_print_reg(next_load_ptr.to_reg());
                format!(
                    "{next_load_ptr} = interrupt_poll load_ptr={load_ptr}, context={context}, scratch={dst} #trap={trap_code}"
                )
            }
        }
    }
}

//=============================================================================
// Label fixups and jump veneers.

/// Different forms of label references for different instruction formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelUse {
    /// 14-bit branch offset (conditional branches). PC-rel, offset is imm <<
    /// 2. Immediate is 14 signed bits, in bits 18:5. Used by tbz and tbnz.
    Branch14,
    /// 19-bit branch offset (conditional branches). PC-rel, offset is imm << 2. Immediate is 19
    /// signed bits, in bits 23:5. Used by cbz, cbnz, b.cond.
    Branch19,
    /// 26-bit branch offset (unconditional branches). PC-rel, offset is imm << 2. Immediate is 26
    /// signed bits, in bits 25:0. Used by b, bl.
    Branch26,
    /// 19-bit offset for LDR (load literal). PC-rel, offset is imm << 2. Immediate is 19 signed bits,
    /// in bits 23:5.
    Ldr19,
    /// 21-bit offset for ADR (get address of label). PC-rel, offset is not shifted. Immediate is
    /// 21 signed bits, with high 19 bits in bits 23:5 and low 2 bits in bits 30:29.
    Adr21,
    /// 32-bit PC relative constant offset (from address of constant itself),
    /// signed. Used in jump tables.
    PCRel32,
    /// 21-bit page offset for ADRP. The immediate is the signed difference
    /// between the 4KiB page of the label and the 4KiB page of the ADRP
    /// instruction, with high 19 bits in bits 23:5 and low 2 bits in bits
    /// 30:29. Equivalent to the `R_AARCH64_ADR_PREL_PG_HI21` relocation.
    AdrpPage21,
    /// Low 12 bits of the label's address in the 12-bit immediate of an ADD
    /// (immediate), bits 21:10. Equivalent to the `R_AARCH64_ADD_ABS_LO12_NC`
    /// relocation. This has the same 4KiB-alignment requirement as
    /// `AdrpPage21`, with which it is paired.
    AddLo12,
}

impl MachInstLabelUse for LabelUse {
    /// Alignment for veneer code. Every AArch64 instruction must be 4-byte-aligned.
    const ALIGN: CodeOffset = 4;

    /// Maximum PC-relative range (positive), inclusive.
    fn max_pos_range(self) -> CodeOffset {
        match self {
            // N-bit immediate, left-shifted by 2, for (N+2) bits of total
            // range. Signed, so +2^(N+1) from zero. Likewise for two other
            // shifted cases below.
            LabelUse::Branch14 => (1 << 15) - 1,
            LabelUse::Branch19 => (1 << 20) - 1,
            LabelUse::Branch26 => (1 << 27) - 1,
            LabelUse::Ldr19 => (1 << 20) - 1,
            // Adr does not shift its immediate, so the 21-bit immediate gives 21 bits of total
            // range.
            LabelUse::Adr21 => (1 << 20) - 1,
            LabelUse::PCRel32 => 0x7fffffff,
            // `adrp` technically has +/-4GiB of range, but cap it to the same
            // range as other 32-bit uses to keep offset arithmetic within
            // `u32`.
            LabelUse::AdrpPage21 | LabelUse::AddLo12 => 0x7fffffff,
        }
    }

    /// Maximum PC-relative range (negative).
    fn max_neg_range(self) -> CodeOffset {
        // All forms are twos-complement signed offsets, so negative limit is one more than
        // positive limit.
        self.max_pos_range() + 1
    }

    /// Size of window into code needed to do the patch.
    fn patch_size(self) -> CodeOffset {
        // Patch is on one instruction only for all of these label reference types.
        4
    }

    /// Perform the patch.
    fn patch(self, buffer: &mut [u8], use_offset: CodeOffset, label_offset: CodeOffset) {
        let insn_word = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
        match self {
            LabelUse::AdrpPage21 => {
                let page_delta = i64::from(label_offset >> 12) - i64::from(use_offset >> 12);
                let imm = page_delta as u32;
                let insn_word = (insn_word & !0x60ffffe0) | (imm & 0x1ffffc) << 3 | (imm & 3) << 29;
                buffer[0..4].clone_from_slice(&u32::to_le_bytes(insn_word));
                return;
            }
            LabelUse::AddLo12 => {
                let imm12 = label_offset & 0xfff;
                let insn_word = (insn_word & !(0xfff << 10)) | imm12 << 10;
                buffer[0..4].clone_from_slice(&u32::to_le_bytes(insn_word));
                return;
            }
            _ => {}
        }
        let pc_rel = (label_offset as i64) - (use_offset as i64);
        // PLIRON: wasmtime#14826 review feedback: an out-of-range patch is
        // never correct code. Stop compilation rather than silently
        // truncating the displacement in a release build.
        assert!(pc_rel <= self.max_pos_range() as i64);
        assert!(pc_rel >= -(self.max_neg_range() as i64));
        let pc_rel = pc_rel as u32;
        let mask = match self {
            LabelUse::Branch14 => 0x0007ffe0, // bits 18..5 inclusive
            LabelUse::Branch19 => 0x00ffffe0, // bits 23..5 inclusive
            LabelUse::Branch26 => 0x03ffffff, // bits 25..0 inclusive
            LabelUse::Ldr19 => 0x00ffffe0,    // bits 23..5 inclusive
            LabelUse::Adr21 => 0x60ffffe0,    // bits 30..29, 25..5 inclusive
            LabelUse::PCRel32 => 0xffffffff,
            LabelUse::AdrpPage21 | LabelUse::AddLo12 => unreachable!(),
        };
        let pc_rel_shifted = match self {
            LabelUse::Adr21 | LabelUse::PCRel32 => pc_rel,
            _ => {
                debug_assert!(pc_rel & 3 == 0);
                pc_rel >> 2
            }
        };
        let pc_rel_inserted = match self {
            LabelUse::Branch14 => (pc_rel_shifted & 0x3fff) << 5,
            LabelUse::Branch19 | LabelUse::Ldr19 => (pc_rel_shifted & 0x7ffff) << 5,
            LabelUse::Branch26 => pc_rel_shifted & 0x3ffffff,
            // Note: the *low* two bits of offset are put in the
            // *high* bits (30, 29).
            LabelUse::Adr21 => (pc_rel_shifted & 0x1ffffc) << 3 | (pc_rel_shifted & 3) << 29,
            LabelUse::PCRel32 => pc_rel_shifted,
            LabelUse::AdrpPage21 | LabelUse::AddLo12 => unreachable!(),
        };
        let is_add = match self {
            LabelUse::PCRel32 => true,
            _ => false,
        };
        let insn_word = if is_add {
            insn_word.wrapping_add(pc_rel_inserted)
        } else {
            (insn_word & !mask) | pc_rel_inserted
        };
        buffer[0..4].clone_from_slice(&u32::to_le_bytes(insn_word));
    }

    /// Is a veneer supported for this label reference type?
    fn supports_veneer(self) -> bool {
        match self {
            LabelUse::Branch14 | LabelUse::Branch19 => true, // veneer is a Branch26
            LabelUse::Branch26 => true,                      // veneer is a PCRel32
            _ => false,
        }
    }

    /// How large is the veneer, if supported?
    fn veneer_size(self) -> CodeOffset {
        match self {
            LabelUse::Branch14 | LabelUse::Branch19 => 4,
            LabelUse::Branch26 if regs::x17_allocatable() || regs::x16_allocatable() => 28,
            LabelUse::Branch26 => 20,
            _ => unreachable!(),
        }
    }

    fn worst_case_veneer_size() -> CodeOffset {
        if regs::x17_allocatable() || regs::x16_allocatable() {
            28
        } else {
            20
        }
    }

    /// Generate a veneer into the buffer, given that this veneer is at `veneer_offset`, and return
    /// an offset and label-use for the veneer's use of the original label.
    fn generate_veneer(
        self,
        buffer: &mut [u8],
        veneer_offset: CodeOffset,
    ) -> (CodeOffset, LabelUse) {
        match self {
            LabelUse::Branch14 | LabelUse::Branch19 => {
                // veneer is a Branch26 (unconditional branch). Just encode directly here -- don't
                // bother with constructing an Inst.
                let insn_word = 0b000101 << 26;
                buffer[0..4].clone_from_slice(&u32::to_le_bytes(insn_word));
                (veneer_offset, LabelUse::Branch26)
            }

            // This is promoting a 26-bit call/jump to a 32-bit call/jump to
            // get a further range. This jump translates to a jump to a
            // relative location based on the address of the constant loaded
            // from here.
            //
            // If this path is taken from a call instruction then caller-saved
            // registers are available (minus arguments), so x16/x17 are
            // available. Otherwise for intra-function jumps we also reserve
            // x16/x17 as spill-style registers. In both cases these are
            // available for us to use.
            // With `PLIRON_X17`, x17 may hold a live value across an
            // intra-function jump, so the veneer saves it below sp around its use.
            // With `PLIRON_X16` also set, x16 may be live likewise, and
            // the branch-target register is left holding the target at
            // the destination: an indirect-branch veneer cannot preserve
            // every register (this is why the ABI reserves IP regs). That
            // combination is safe anyway: `get_machine_env_calls`
            // (`ip_regs_allocatable` in `abi.rs`) keeps both IP registers
            // reserved in any function large enough to out-range `b`, so
            // wherever this veneer can actually fire neither register
            // holds an allocated value. `bl` call sites (the other
            // Branch26 user) have dead scratch registers regardless.
            // Forced-veneer debug emission (`force_veneers`, no in-tree
            // users) is the one hole: it would generate this veneer for
            // an in-range `b` in a small function where x16 is live.
            LabelUse::Branch26 if regs::x17_allocatable() => {
                let tmp1 = regs::spilltmp_reg();
                let tmp1_w = regs::writable_spilltmp_reg();
                let tmp2 = regs::tmp2_reg();
                let tmp2_w = regs::writable_tmp2_reg();
                // str x17, [sp, #-16]!
                let save = 0xf81f0ff1u32;
                // ldrsw x16, 20
                let ldr = emit::enc_ldst_imm19(0b1001_1000, 20 / 4, tmp1);
                // adr x17, 16
                let adr = emit::enc_adr(16, tmp2_w);
                // add x16, x16, x17
                let add = emit::enc_arith_rrr(0b10001011_000, 0, tmp1_w, tmp1, tmp2);
                // ldr x17, [sp], #16
                let restore = 0xf84107f1u32;
                // br x16
                let br = emit::enc_br(tmp1);
                for (i, w) in [save, ldr, adr, add, restore, br].into_iter().enumerate() {
                    buffer[i * 4..i * 4 + 4].clone_from_slice(&u32::to_le_bytes(w));
                }
                (veneer_offset + 24, LabelUse::PCRel32)
            }
            // `PLIRON_X16` only: x16 may hold a live value across an
            // intra-function jump (x17 is not allocatable), so the veneer
            // saves x16 below sp and keeps the target in x17. Mirror of
            // the `PLIRON_X17` variant with the roles swapped.
            LabelUse::Branch26 if regs::x16_allocatable() => {
                let tmp1 = regs::spilltmp_reg();
                let tmp1_w = regs::writable_spilltmp_reg();
                let tmp2 = regs::tmp2_reg();
                let tmp2_w = regs::writable_tmp2_reg();
                // str x16, [sp, #-16]!
                let save = 0xf81f0ff0u32;
                // ldrsw x17, 20
                let ldr = emit::enc_ldst_imm19(0b1001_1000, 20 / 4, tmp2);
                // adr x16, 16
                let adr = emit::enc_adr(16, tmp1_w);
                // add x17, x17, x16
                let add = emit::enc_arith_rrr(0b10001011_000, 0, tmp2_w, tmp2, tmp1);
                // ldr x16, [sp], #16
                let restore = 0xf84107f0u32;
                // br x17
                let br = emit::enc_br(tmp2);
                for (i, w) in [save, ldr, adr, add, restore, br].into_iter().enumerate() {
                    buffer[i * 4..i * 4 + 4].clone_from_slice(&u32::to_le_bytes(w));
                }
                (veneer_offset + 24, LabelUse::PCRel32)
            }
            LabelUse::Branch26 => {
                let tmp1 = regs::spilltmp_reg();
                let tmp1_w = regs::writable_spilltmp_reg();
                let tmp2 = regs::tmp2_reg();
                let tmp2_w = regs::writable_tmp2_reg();
                // ldrsw x16, 16
                let ldr = emit::enc_ldst_imm19(0b1001_1000, 16 / 4, tmp1);
                // adr x17, 12
                let adr = emit::enc_adr(12, tmp2_w);
                // add x16, x16, x17
                let add = emit::enc_arith_rrr(0b10001011_000, 0, tmp1_w, tmp1, tmp2);
                // br x16
                let br = emit::enc_br(tmp1);
                buffer[0..4].clone_from_slice(&u32::to_le_bytes(ldr));
                buffer[4..8].clone_from_slice(&u32::to_le_bytes(adr));
                buffer[8..12].clone_from_slice(&u32::to_le_bytes(add));
                buffer[12..16].clone_from_slice(&u32::to_le_bytes(br));
                // the 4-byte signed immediate we'll load is after these
                // instructions, 16-bytes in.
                (veneer_offset + 16, LabelUse::PCRel32)
            }

            _ => panic!("Unsupported label-reference type for veneer generation!"),
        }
    }

    fn from_reloc(reloc: Reloc, addend: Addend) -> Option<LabelUse> {
        match (reloc, addend) {
            (Reloc::Arm64Call, 0) => Some(LabelUse::Branch26),
            (Reloc::Aarch64AdrPrelPgHi21, 0) => Some(LabelUse::AdrpPage21),
            (Reloc::Aarch64AddAbsLo12Nc, 0) => Some(LabelUse::AddLo12),
            _ => None,
        }
    }
}

#[test]
#[cfg(target_pointer_width = "64")]
fn inst_size_test() {
    // This test will help with unintentionally growing the size
    // of the Inst enum.
    assert_eq!(48, core::mem::size_of::<Inst>());
}

impl VecCryptoOp {
    /// PLIRON: assembler mnemonic of a cryptographic extension op.
    pub fn mnemonic(self) -> &'static str {
        match self {
            VecCryptoOp::Aese => "aese",
            VecCryptoOp::Aesd => "aesd",
            VecCryptoOp::Aesmc => "aesmc",
            VecCryptoOp::Aesimc => "aesimc",
            VecCryptoOp::Sha256h => "sha256h",
            VecCryptoOp::Sha256h2 => "sha256h2",
            VecCryptoOp::Sha256su0 => "sha256su0",
            VecCryptoOp::Sha256su1 => "sha256su1",
            VecCryptoOp::Sha1c => "sha1c",
            VecCryptoOp::Sha1p => "sha1p",
            VecCryptoOp::Sha1m => "sha1m",
            VecCryptoOp::Sha1h => "sha1h",
            VecCryptoOp::Sha1su0 => "sha1su0",
            VecCryptoOp::Sha1su1 => "sha1su1",
            VecCryptoOp::Sha512h => "sha512h",
            VecCryptoOp::Sha512h2 => "sha512h2",
            VecCryptoOp::Sha512su0 => "sha512su0",
            VecCryptoOp::Sha512su1 => "sha512su1",
            VecCryptoOp::Pmull64 => "pmull",
            VecCryptoOp::Pmull2_64 => "pmull2",
        }
    }

    /// PLIRON: `pmull`/`pmull2`, the two crypto ops with an `Rm`.
    pub fn is_pmull(self) -> bool {
        matches!(self, VecCryptoOp::Pmull64 | VecCryptoOp::Pmull2_64)
    }

    /// PLIRON: the instruction word with all register fields zero; the
    /// emitter ORs in `Rd`, `Rn << 5` and `Rm << 16`.
    pub fn base_word(self) -> u32 {
        match self {
            VecCryptoOp::Aese => 0x4e28_4800,
            VecCryptoOp::Aesd => 0x4e28_5800,
            VecCryptoOp::Aesmc => 0x4e28_6800,
            VecCryptoOp::Aesimc => 0x4e28_7800,
            VecCryptoOp::Sha256h => 0x5e00_4000,
            VecCryptoOp::Sha256h2 => 0x5e00_5000,
            VecCryptoOp::Sha256su0 => 0x5e28_2800,
            VecCryptoOp::Sha256su1 => 0x5e00_6000,
            VecCryptoOp::Sha1c => 0x5e00_0000,
            VecCryptoOp::Sha1p => 0x5e00_1000,
            VecCryptoOp::Sha1m => 0x5e00_2000,
            VecCryptoOp::Sha1h => 0x5e28_0800,
            VecCryptoOp::Sha1su0 => 0x5e00_3000,
            VecCryptoOp::Sha1su1 => 0x5e28_1800,
            VecCryptoOp::Sha512h => 0xce60_8000,
            VecCryptoOp::Sha512h2 => 0xce60_8400,
            VecCryptoOp::Sha512su0 => 0xcec0_8000,
            VecCryptoOp::Sha512su1 => 0xce60_8800,
            // PMULL Vd.1Q, Vn.1D, Vm.1D (FEAT_PMULL).
            VecCryptoOp::Pmull64 => 0x0ee0_e000,
            // PMULL2 Vd.1Q, Vn.2D, Vm.2D: the same with Q set.
            VecCryptoOp::Pmull2_64 => 0x4ee0_e000,
        }
    }
}
