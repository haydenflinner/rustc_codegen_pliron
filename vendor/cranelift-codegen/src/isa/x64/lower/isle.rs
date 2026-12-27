//! ISLE integration glue code for x64 lowering.

// Pull in the ISLE generated code.
pub(crate) mod generated_code;
use crate::{ir::AtomicRmwOp, ir::types};
use generated_code::{AssemblerOutputs, Context, MInst, RegisterClass};

// Types that the generated ISLE code uses via `use super::*`.
use super::external::{CraneliftRegisters, PairedGpr, PairedXmm, isle_assembler_methods};
use super::{MergeableLoadSize, is_int_or_ref_ty, is_mergeable_load, lower_to_amode};
use crate::ir::condcodes::{FloatCC, IntCC};
use crate::ir::immediates::*;
use crate::ir::types::*;
use crate::ir::{
    BlockCall, Endianness, Inst, InstructionData, LibCall, Opcode, TrapCode, Value, ValueList,
};
use crate::isa::x64::X64Backend;
use crate::isa::x64::inst::{ReturnCallInfo, args::*, regs};
use crate::isa::x64::lower::{InsnInput, emit_vm_call};
use crate::machinst::isle::*;
use crate::machinst::{
    ArgPair, CallArgList, CallInfo, CallRetList, InstOutput, MachInst, VCodeConstant,
    VCodeConstantData,
};
use alloc::boxed::Box;
use alloc::vec::Vec;
use cranelift_assembler_x64 as asm;
use regalloc2::PReg;

/// Type representing out-of-line data for calls. This type optional because the
/// call instruction is also used by Winch to emit calls, but the
/// `Box<CallInfo>` field is not used, it's only used by Cranelift. By making it
/// optional, we reduce the number of heap allocations in Winch.
type BoxCallInfo = Box<CallInfo<ExternalName>>;
type BoxCallIndInfo = Box<CallInfo<RegMem>>;
type BoxReturnCallInfo = Box<ReturnCallInfo<ExternalName>>;
type BoxReturnCallIndInfo = Box<ReturnCallInfo<Reg>>;
type VecArgPair = Vec<ArgPair>;
type BoxAtomic128RmwSeqArgs = Box<Atomic128RmwSeqArgs>;
type BoxAtomic128XchgSeqArgs = Box<Atomic128XchgSeqArgs>;

#[derive(Clone, Copy)]
pub struct FsAddrPair {
    base: Value,
    offset: i32,
}

#[derive(Clone, Copy)]
pub struct FsCmpSpec {
    inst: Inst,
    ty: Type,
    base: Value,
    offset: i32,
    imm: i32,
}

/// When interacting with the external assembler (see `external.rs`), we
/// need to fix the types we'll use.
type AssemblerInst = asm::Inst<CraneliftRegisters>;

#[derive(Clone)]
pub struct SinkableLoad {
    inst: Inst,
    addr_input: InsnInput,
    offset: i32,
}

/// Width-tagged wrappers around [`SinkableLoad`].
///
/// A `SinkableLoad` is a load instruction that's a candidate to be sunk (fused)
/// into another instruction as a memory operand. Because an ISLE rule can be
/// written where the *consumer* instruction expects a different-width load
/// than the original CLIF load, using an untagged `SinkableLoad` makes it easy
/// to construct a "load N bytes into an instruction that reads M bytes" bug
/// (the exact class we're catching with sized `XmmMem{N}` / `GprMem{N}`
/// elsewhere).
///
/// These newtypes pin the width at the type level: `SinkableLoadN` can only
/// be constructed via `sinkable_load_N`, which extracts only when the source
/// `Value`'s CLIF type is exactly N bits wide. A converter
/// `SinkableLoadN -> {Gpr,Xmm}MemN` is then safe.
#[derive(Clone)]
pub struct SinkableLoad8(SinkableLoad);
#[derive(Clone)]
pub struct SinkableLoad16(SinkableLoad);
#[derive(Clone)]
pub struct SinkableLoad32(SinkableLoad);
#[derive(Clone)]
pub struct SinkableLoad64(SinkableLoad);
#[derive(Clone)]
pub struct SinkableLoad128(SinkableLoad);

/// PLIRON: bounded proof that the mathematical value of `v` is zero above
/// `bits - 1`. This is a semantic proof only (unlike the sinkability
/// predicates): the producing instruction may have any number of uses. It is
/// used to narrow equality compares of zero-extending narrow loads.
fn zero_ext_at_most(
    dfg: &crate::ir::DataFlowGraph,
    val: Value,
    bits: u16,
    budget: &mut u32,
) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let val = dfg.resolve_aliases(val);
    let crate::ir::ValueDef::Result(inst, _) = dfg.value_def(val) else {
        return false;
    };
    let fits_const = |imm: u64| imm < (1u64 << bits);
    match &dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => fits_const(imm.bits() as u64),
        InstructionData::Load { opcode, .. } => match opcode {
            Opcode::Uload8 => bits >= 8,
            Opcode::Uload16 => bits >= 16,
            Opcode::Uload32 => bits >= 32,
            _ => false,
        },
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => dfg.value_type(*arg).bits() <= u32::from(bits),
        InstructionData::Unary {
            opcode: Opcode::BlackBox,
            arg,
        } => zero_ext_at_most(dfg, *arg, bits, budget),
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => {
            let [a, b] = *args;
            zero_ext_at_most(dfg, a, bits, budget) || zero_ext_at_most(dfg, b, bits, budget)
        }
        InstructionData::Binary {
            opcode: Opcode::Bor | Opcode::Bxor,
            args,
        } => {
            let [a, b] = *args;
            zero_ext_at_most(dfg, a, bits, budget) && zero_ext_at_most(dfg, b, bits, budget)
        }
        _ => false,
    }
}

/// PLIRON: a sinkable zero-extending narrow load whose in-memory access
/// is exactly `bits` wide (`uload8/16/32`), regardless of the wider CLIF
/// integer type it extends into. Unlike `sinkable_load_exact`, this is
/// not a license to read the result type's width; callers must use an
/// exactly `bits`-wide memory operand and a comparison/operation whose
/// zero-extension semantics they have accounted for.
fn sinkable_zext_load(ctx: &mut Lower<MInst>, inst: Inst, bits: u16) -> Option<SinkableLoad> {
    if ctx.num_inputs(inst) != 1 {
        return None;
    }
    if let Some(flags) = ctx.memflags(inst) {
        if flags.explicit_endianness() == Some(Endianness::Big) {
            return None;
        }
    }
    let want = match bits {
        8 => Opcode::Uload8,
        16 => Opcode::Uload16,
        32 => Opcode::Uload32,
        _ => return None,
    };
    if let &InstructionData::Load { opcode, offset, .. } = ctx.data(inst) {
        if opcode != want {
            return None;
        }
        return Some(SinkableLoad {
            inst,
            addr_input: InsnInput {
                insn: inst,
                input: 0,
            },
            offset: offset.into(),
        });
    }
    None
}

/// Generate the sized-operand helpers for one GPR width. Invoked inside
/// the `impl generated_code::Context for IsleContext` block.
///
/// Parameters: the bit width, the sized newtype names, and explicit names
/// for each generated method. See the invocation sites for layout.
macro_rules! sized_gpr_mem_helpers {
    (
        $n:literal, $gpr_mem_n:ident, $gpr_mem_imm_n:ident,
        $put_in_gpr_mem_n:ident, $put_in_gpr_mem_imm_n:ident,
        $gpr_to_gpr_mem_n:ident, $gpr_to_gpr_mem_imm_n:ident,
        $gpr_mem_imm_n_imm:ident,
        $gpr_mem_n_to_gpr_mem:ident, $gpr_mem_imm_n_to_gpr_mem_imm:ident
    ) => {
        fn $put_in_gpr_mem_n(&mut self, val: Value) -> $gpr_mem_n {
            let ty = self.lower_ctx.dfg().value_type(val);
            assert_eq!(
                ty.bits(),
                $n,
                "{}: expected a {}-bit value, got value of type {ty}",
                stringify!($put_in_gpr_mem_n),
                $n,
            );
            $gpr_mem_n::unwrap_new(self.put_in_reg_mem(val))
        }

        fn $put_in_gpr_mem_imm_n(&mut self, val: Value) -> $gpr_mem_imm_n {
            let ty = self.lower_ctx.dfg().value_type(val);
            assert_eq!(
                ty.bits(),
                $n,
                "{}: expected a {}-bit value, got value of type {ty}",
                stringify!($put_in_gpr_mem_imm_n),
                $n,
            );
            $gpr_mem_imm_n::unwrap_new(self.put_in_reg_mem_imm(val))
        }

        #[inline]
        fn $gpr_to_gpr_mem_n(&mut self, gpr: Gpr) -> $gpr_mem_n {
            $gpr_mem_n::from(gpr)
        }

        #[inline]
        fn $gpr_to_gpr_mem_imm_n(&mut self, gpr: Gpr) -> $gpr_mem_imm_n {
            $gpr_mem_imm_n::from(gpr)
        }

        #[inline]
        fn $gpr_mem_imm_n_imm(&mut self, simm32: u32) -> $gpr_mem_imm_n {
            $gpr_mem_imm_n::unwrap_new(RegMemImm::Imm { simm32 })
        }

        #[inline]
        fn $gpr_mem_n_to_gpr_mem(&mut self, x: &$gpr_mem_n) -> GprMem {
            GprMem::unwrap_new(x.clone().into())
        }

        #[inline]
        fn $gpr_mem_imm_n_to_gpr_mem_imm(&mut self, x: &$gpr_mem_imm_n) -> GprMemImm {
            GprMemImm::unwrap_new(x.clone().into())
        }
    };
}

/// Generate the sized-operand helpers for one XMM width. Invoked inside
/// the `impl generated_code::Context for IsleContext` block. Covers the
/// non-aligned/aligned variants plus their `Imm` forms.
macro_rules! sized_xmm_mem_helpers {
    (
        $n:literal,
        $xmm_mem_n:ident, $xmm_mem_aligned_n:ident,
        $xmm_mem_imm_n:ident, $xmm_mem_aligned_imm_n:ident,
        $put_in_xmm_mem_n:ident, $put_in_xmm_mem_aligned_n:ident,
        $put_in_xmm_mem_imm_n:ident, $put_in_xmm_mem_aligned_imm_n:ident,
        $xmm_to_xmm_mem_n:ident, $xmm_to_xmm_mem_aligned_n:ident,
        $xmm_to_xmm_mem_imm_n:ident, $xmm_to_xmm_mem_aligned_imm_n:ident,
        $xmm_mem_imm_n_imm:ident,
        $xmm_mem_n_to_xmm_mem:ident, $xmm_mem_aligned_n_to_xmm_mem_aligned:ident,
        $xmm_mem_imm_n_to_xmm_mem_imm:ident,
        $xmm_mem_aligned_imm_n_to_xmm_mem_aligned_imm:ident
    ) => {
        fn $put_in_xmm_mem_n(&mut self, val: Value) -> $xmm_mem_n {
            let ty = self.lower_ctx.dfg().value_type(val);
            assert_eq!(
                ty.bits(),
                $n,
                "{}: expected a {}-bit value, got value of type {ty}",
                stringify!($put_in_xmm_mem_n),
                $n,
            );
            $xmm_mem_n::unwrap_new(self.put_in_xmm_mem(val).to_reg_mem())
        }

        fn $put_in_xmm_mem_aligned_n(&mut self, val: Value) -> $xmm_mem_aligned_n {
            let ty = self.lower_ctx.dfg().value_type(val);
            assert_eq!(
                ty.bits(),
                $n,
                "{}: expected a {}-bit value, got value of type {ty}",
                stringify!($put_in_xmm_mem_aligned_n),
                $n,
            );
            let sized = $xmm_mem_n::unwrap_new(self.put_in_xmm_mem(val).to_reg_mem());
            // Round-trip through the un-sized aligning helper so unaligned
            // memory sources are copied to a register first.
            let aligned = self.xmm_mem_to_xmm_mem_aligned(&XmmMem::unwrap_new(sized.into()));
            $xmm_mem_aligned_n::unwrap_new(aligned.into())
        }

        fn $put_in_xmm_mem_imm_n(&mut self, val: Value) -> $xmm_mem_imm_n {
            let ty = self.lower_ctx.dfg().value_type(val);
            assert_eq!(
                ty.bits(),
                $n,
                "{}: expected a {}-bit value, got value of type {ty}",
                stringify!($put_in_xmm_mem_imm_n),
                $n,
            );
            $xmm_mem_imm_n::unwrap_new(self.put_in_xmm_mem_imm(val).into())
        }

        fn $put_in_xmm_mem_aligned_imm_n(&mut self, val: Value) -> $xmm_mem_aligned_imm_n {
            let ty = self.lower_ctx.dfg().value_type(val);
            assert_eq!(
                ty.bits(),
                $n,
                "{}: expected a {}-bit value, got value of type {ty}",
                stringify!($put_in_xmm_mem_aligned_imm_n),
                $n,
            );
            let imm = self.put_in_xmm_mem_imm(val);
            let aligned = self.xmm_mem_imm_to_xmm_mem_aligned_imm(&imm);
            $xmm_mem_aligned_imm_n::unwrap_new(aligned.into())
        }

        #[inline]
        fn $xmm_to_xmm_mem_n(&mut self, xmm: Xmm) -> $xmm_mem_n {
            $xmm_mem_n::from(xmm)
        }

        #[inline]
        fn $xmm_to_xmm_mem_aligned_n(&mut self, xmm: Xmm) -> $xmm_mem_aligned_n {
            $xmm_mem_aligned_n::from(xmm)
        }

        #[inline]
        fn $xmm_to_xmm_mem_imm_n(&mut self, xmm: Xmm) -> $xmm_mem_imm_n {
            $xmm_mem_imm_n::from(xmm)
        }

        #[inline]
        fn $xmm_to_xmm_mem_aligned_imm_n(&mut self, xmm: Xmm) -> $xmm_mem_aligned_imm_n {
            $xmm_mem_aligned_imm_n::from(xmm)
        }

        #[inline]
        fn $xmm_mem_imm_n_imm(&mut self, simm32: u32) -> $xmm_mem_imm_n {
            $xmm_mem_imm_n::unwrap_new(RegMemImm::Imm { simm32 })
        }

        #[inline]
        fn $xmm_mem_n_to_xmm_mem(&mut self, x: &$xmm_mem_n) -> XmmMem {
            XmmMem::unwrap_new(x.clone().into())
        }

        #[inline]
        fn $xmm_mem_aligned_n_to_xmm_mem_aligned(
            &mut self,
            x: &$xmm_mem_aligned_n,
        ) -> XmmMemAligned {
            XmmMemAligned::unwrap_new(x.clone().into())
        }

        #[inline]
        fn $xmm_mem_imm_n_to_xmm_mem_imm(&mut self, x: &$xmm_mem_imm_n) -> XmmMemImm {
            XmmMemImm::unwrap_new(x.clone().into())
        }

        #[inline]
        fn $xmm_mem_aligned_imm_n_to_xmm_mem_aligned_imm(
            &mut self,
            x: &$xmm_mem_aligned_imm_n,
        ) -> XmmMemAlignedImm {
            XmmMemAlignedImm::unwrap_new(x.clone().into())
        }
    };
}

/// The main entry point for lowering with ISLE.
pub(crate) fn lower(
    lower_ctx: &mut Lower<MInst>,
    backend: &X64Backend,
    inst: Inst,
) -> Option<InstOutput> {
    // TODO: reuse the ISLE context across lowerings so we can reuse its
    // internal heap allocations.
    let mut isle_ctx = IsleContext { lower_ctx, backend };
    generated_code::constructor_lower(&mut isle_ctx, inst)
}

pub(crate) fn lower_branch(
    lower_ctx: &mut Lower<MInst>,
    backend: &X64Backend,
    branch: Inst,
    targets: &[MachLabel],
) -> Option<()> {
    // TODO: reuse the ISLE context across lowerings so we can reuse its
    // internal heap allocations.
    let mut isle_ctx = IsleContext { lower_ctx, backend };
    generated_code::constructor_lower_branch(&mut isle_ctx, branch, &targets)
}

impl Context for IsleContext<'_, '_, MInst, X64Backend> {
    isle_lower_prelude_methods!();
    isle_assembler_methods!();

    fn gen_call_info(
        &mut self,
        sig: Sig,
        dest: ExternalName,
        uses: CallArgList,
        defs: CallRetList,
        try_call_info: Option<TryCallInfo>,
        patchable: bool,
    ) -> BoxCallInfo {
        let stack_ret_space = self.lower_ctx.sigs()[sig].sized_stack_ret_space();
        let stack_arg_space = self.lower_ctx.sigs()[sig].sized_stack_arg_space();
        self.lower_ctx
            .abi_mut()
            .accumulate_outgoing_args_size(stack_ret_space + stack_arg_space);

        Box::new(
            self.lower_ctx
                .gen_call_info(sig, dest, uses, defs, try_call_info, patchable),
        )
    }

    fn gen_call_ind_info(
        &mut self,
        sig: Sig,
        dest: &RegMem,
        uses: CallArgList,
        defs: CallRetList,
        try_call_info: Option<TryCallInfo>,
    ) -> BoxCallIndInfo {
        let stack_ret_space = self.lower_ctx.sigs()[sig].sized_stack_ret_space();
        let stack_arg_space = self.lower_ctx.sigs()[sig].sized_stack_arg_space();
        self.lower_ctx
            .abi_mut()
            .accumulate_outgoing_args_size(stack_ret_space + stack_arg_space);

        Box::new(
            self.lower_ctx
                .gen_call_info(sig, dest.clone(), uses, defs, try_call_info, false),
        )
    }

    fn gen_return_call_info(
        &mut self,
        sig: Sig,
        dest: ExternalName,
        uses: CallArgList,
    ) -> BoxReturnCallInfo {
        let new_stack_arg_size = self.lower_ctx.sigs()[sig].sized_stack_arg_space();
        self.lower_ctx
            .abi_mut()
            .accumulate_tail_args_size(new_stack_arg_size);

        // PLIRON: FASTCC — the callee's recorded write set, if it is known.
        let pliron_clobbers = match &dest {
            ExternalName::User(name_ref) => self
                .lower_ctx
                .f
                .params
                .user_named_funcs()
                .get(*name_ref)
                .and_then(|n| crate::machinst::pliron_fastcc_callee(n.namespace, n.index)),
            _ => None,
        };
        Box::new(ReturnCallInfo {
            dest,
            uses,
            tmp: self.lower_ctx.temp_writable_gpr(),
            new_stack_arg_size,
            pliron_clobbers,
            wide_vector_reg_args: crate::machinst::sig_has_wide_vector_reg_args(
                self.lower_ctx.sigs(),
                sig,
            ),
        })
    }

    fn gen_return_call_ind_info(
        &mut self,
        sig: Sig,
        dest: Reg,
        uses: CallArgList,
    ) -> BoxReturnCallIndInfo {
        let new_stack_arg_size = self.lower_ctx.sigs()[sig].sized_stack_arg_space();
        self.lower_ctx
            .abi_mut()
            .accumulate_tail_args_size(new_stack_arg_size);

        Box::new(ReturnCallInfo {
            dest,
            uses,
            tmp: self.lower_ctx.temp_writable_gpr(),
            new_stack_arg_size,
            pliron_clobbers: None,
            wide_vector_reg_args: crate::machinst::sig_has_wide_vector_reg_args(
                self.lower_ctx.sigs(),
                sig,
            ),
        })
    }

    #[inline]
    fn operand_size_of_type_32_64(&mut self, ty: Type) -> OperandSize {
        if ty.bits() == 64 {
            OperandSize::Size64
        } else {
            OperandSize::Size32
        }
    }

    #[inline]
    fn raw_operand_size_of_type(&mut self, ty: Type) -> OperandSize {
        OperandSize::from_ty(ty)
    }

    fn put_in_reg_mem_imm(&mut self, val: Value) -> RegMemImm {
        if let Some(imm) = self.i64_from_iconst(val) {
            if let Ok(imm) = i32::try_from(imm) {
                return RegMemImm::Imm {
                    simm32: imm.cast_unsigned(),
                };
            }
        }

        self.put_in_reg_mem(val).into()
    }

    fn put_in_xmm_mem_imm(&mut self, val: Value) -> XmmMemImm {
        if let Some(imm) = self.i64_from_iconst(val) {
            if let Ok(imm) = i32::try_from(imm) {
                return XmmMemImm::unwrap_new(RegMemImm::Imm {
                    simm32: imm.cast_unsigned(),
                });
            }
        }

        let res = match self.put_in_xmm_mem(val).to_reg_mem() {
            RegMem::Reg { reg } => RegMemImm::Reg { reg },
            RegMem::Mem { addr } => RegMemImm::Mem { addr },
        };

        XmmMemImm::unwrap_new(res)
    }

    fn put_in_xmm_mem(&mut self, val: Value) -> XmmMem {
        let inputs = self.lower_ctx.get_value_as_source_or_const(val);

        if let Some(c) = inputs.constant {
            // A load from the constant pool is better than a rematerialization into a register,
            // because it reduces register pressure.
            //
            // NOTE: this is where behavior differs from `put_in_reg_mem`, as we always force
            // constants to be 16 bytes when a constant will be used in place of an xmm register.
            let vcode_constant = self.emit_u128_le_const(c as u128);
            return XmmMem::unwrap_new(RegMem::mem(SyntheticAmode::ConstantOffset(vcode_constant)));
        }

        XmmMem::unwrap_new(self.put_in_reg_mem(val))
    }

    /// PLIRON (`PLIRON_X64_ZEXTLOAD`, default on, `=0` disables): plain
    /// and zero-extending loads produce their i32 values with a 32-bit (or
    /// narrower) x64 destination write, so the architectural upper half is
    /// already zero.
    fn pliron_x64_zextload(&mut self) -> bool {
        std::env::var_os("PLIRON_X64_ZEXTLOAD").is_none_or(|v| v != "0")
    }

    /// PLIRON (`PLIRON_MASKZX`, default on for an x86-64 build, `=0` off):
    /// `uextend.i64` of a `vhigh_bits`
    /// needs no `movl`.
    #[inline]
    fn pliron_x64_maskzx(&mut self) -> bool {
        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        crate::pliron_x64_knob(&ON, "PLIRON_MASKZX")
    }

    /// PLIRON (`PLIRON_X64_ZEXT_BITOPS`, default on, `=0` off): `uextend.i64`
    /// of 32-bit `ctz`/`ctz_nonzero`/`clz`/`popcnt`/`bswap` needs no `movl`.
    #[inline]
    fn pliron_x64_zext_bitops(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_ZEXT_BITOPS").is_none_or(|v| v != "0"))
    }

    /// PLIRON (`PLIRON_X64_PACKUSDW`, default on, `=0` disables): use the
    /// one-instruction SSE4.1 `packusdw` narrowing for clamped f32x4 pairs.
    #[inline]
    fn pliron_x64_packusdw(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_PACKUSDW").is_none_or(|v| v != "0"))
    }

    #[inline]
    fn pliron_x64_band_movzx(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_BAND_MOVZX").is_none_or(|v| v != "0"))
    }

    #[inline]
    fn pliron_x64_vecbuild4(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_VECBUILD4").is_none_or(|v| v != "0"))
    }

    #[inline]
    fn pliron_x64_fmaddsub(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_FMADDSUB").is_none_or(|v| v != "0"))
    }

    fn pliron_band_movzx_mode(&mut self, ty: Type, mask: u64) -> Option<ExtMode> {
        if !self.pliron_x64_band_movzx() {
            return None;
        }
        let eff = match ty {
            I32 => mask & 0xffff_ffff,
            I64 => mask,
            _ => return None,
        };
        match eff {
            0xff => Some(ExtMode::BL),
            0xffff => Some(ExtMode::WL),
            0xffff_ffff if ty == I64 => Some(ExtMode::LQ),
            _ => None,
        }
    }

    fn pliron_band_i64_hi_u32(&mut self, mask: u64) -> Option<u32> {
        if !self.pliron_x64_band_movzx() {
            return None;
        }
        (mask >= 0x8000_0000 && mask < u64::from(u32::MAX)).then_some(mask as u32)
    }

    fn pliron_pos_simm8(&mut self, src: &GprMemImm) -> Option<i8> {
        if !self.pliron_x64_band_movzx() {
            return None;
        }
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => {
                let s = i8::try_from(simm32.cast_signed()).ok()?;
                (s >= 0).then_some(s)
            }
            _ => None,
        }
    }

    fn pliron_pos_simm32(&mut self, src: &GprMemImm) -> Option<u32> {
        if !self.pliron_x64_band_movzx() {
            return None;
        }
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => {
                let s = simm32.cast_signed();
                (s > i32::from(i8::MAX)).then_some(simm32)
            }
            _ => None,
        }
    }

    fn pliron_test_narrow_u8(&mut self, ty: Type, src: &GprMemImm) -> Option<u8> {
        if ty == I8 {
            return None;
        }
        let eff = pliron_test_eff_mask(ty, src)?;
        u8::try_from(eff).ok()
    }

    fn pliron_test_narrow_u32(&mut self, ty: Type, src: &GprMemImm) -> Option<u32> {
        if !matches!(ty, I16 | I64) {
            return None;
        }
        let eff = pliron_test_eff_mask(ty, src)?;
        if eff <= 0xff {
            return None;
        }
        u32::try_from(eff).ok()
    }

    fn pliron_test_i64_hi_u32(&mut self, imm: u64) -> Option<u32> {
        if !pliron_x64_test_narrow() {
            return None;
        }
        (imm >= 0x8000_0000 && imm <= u64::from(u32::MAX)).then_some(imm as u32)
    }

    /// PLIRON (`PLIRON_X64_NARROWAND`, default on, `=0` disables): lower
    /// narrow constant masks as wide zero-extending 32-bit `and`s.
    #[inline]
    fn pliron_x64_narrowand(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_NARROWAND").is_none_or(|v| v != "0"))
    }

    /// PLIRON (`PLIRON_X64_ZEXT_UEXT32`, default on since 2026-12-26, `=0` off):
    /// treat `uextend.i32` as zeroing the upper 32 bits of its 64-bit destination
    /// register on x64 (every `uextend.i32` lowering writes a 32-bit GPR),
    /// dropping the redundant `mov r32, r32` emitted before `br_table`.
    #[inline]
    fn pliron_x64_zext_uext32(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_ZEXT_UEXT32").is_none_or(|v| v != "0"))
    }

    /// PLIRON (`PLIRON_X64_JT_BRANCH`, default on since 2026-12-26, `=0` off):
    /// emit `cmpq $n, idx; jae default` inside `JmpTableSeq` instead of a
    /// branchless `mov; cmp; cmovb` clamp, skipping the indirect table trip for
    /// out-of-range indices.
    #[inline]
    fn pliron_x64_jt_branch_ok(&mut self, jt_size: u32) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("PLIRON_X64_JT_BRANCH").is_none_or(|v| v != "0")) {
            return false;
        }
        jt_size > 0 && jt_size <= i32::MAX as u32
    }

    /// PLIRON (`PLIRON_X64_SWITCH_PRETEST`, default on since 2026-12-26, `=0` off):
    /// x64 port of aarch64's `PLIRON_SWITCH_PRETEST`. Matches
    /// `uextend((c - s) mod W)` (or negative `iadd`) feeding a checked
    /// `br_table`, pads the front of the jump table with `s` copies of
    /// `default`, and indexes directly with `c` so the subtraction disappears.
    /// Padding is capped by `PLIRON_SWITCH_PRETEST_PAD` (default 64).
    fn x64_btsub_pre(&mut self, op: u64, ty: Type, j: u64, n: u64) -> Option<u64> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| {
            std::env::var_os("PLIRON_X64_SWITCH_PRETEST").is_none_or(|v| v != "0")
        }) {
            return None;
        }
        static PAD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let pad = *PAD.get_or_init(|| {
            std::env::var("PLIRON_SWITCH_PRETEST_PAD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(64)
        });
        if ty.bits() > 16 {
            return None;
        }
        let w = 1u64 << ty.bits();
        let j = j & (w - 1);
        let s = match op {
            0 => j,
            1 if j >= w / 2 => w - j,
            _ => return None,
        };
        if s == 0 || s > 0xfff || s + n > w || s > pad {
            return None;
        }
        Some(s)
    }

    /// PLIRON: `pad` copies of `default` in front of jump table entries,
    /// paired with `x64_btsub_pre`.
    fn x64_jt_pad_targets(
        &mut self,
        default: MachLabel,
        targets: &BoxVecMachLabel,
        pad: u64,
    ) -> BoxVecMachLabel {
        let mut v = Vec::with_capacity(targets.len() + pad as usize);
        v.extend(std::iter::repeat(default).take(pad as usize));
        v.extend(targets.iter().copied());
        Box::new(v)
    }

    /// PLIRON (`PLIRON_X64_PACKSSDWBIAS`, default on, `=0` disables): use
    /// the signed-saturating `packssdw` bias trick for clamped f32x4 to
    /// u16x8 narrowing when SSE4.1 `packusdw` is unavailable.
    #[inline]
    fn pliron_x64_packssdwbias(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_PACKSSDWBIAS").is_none_or(|v| v != "0"))
    }

    /// PLIRON (`PLIRON_X64_MEMSHIFT`, default on, `=0` disables): fold a
    /// load+shift+store at the same address into a memory-destination shift.
    #[inline]
    fn pliron_x64_memshift(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_MEMSHIFT").is_none_or(|v| v != "0"))
    }

    /// PLIRON (`PLIRON_X64_CTZNZ`, default on, `=0` disables): use the
    /// unique-predecessor zero guard proof to lower `ctz` of a nonzero
    /// i32/i64 as one plain `bsf`, without the defined-at-zero constant
    /// materialization and `cmov`.
    fn pliron_zero_guarded_nonzero(&mut self, val: Value) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("PLIRON_X64_CTZNZ").is_none_or(|v| v != "0")) {
            return false;
        }
        self.lower_ctx.zero_guarded_nonzero(val)
    }

    /// PLIRON: the effective 32-bit immediate of a narrow `band` mask.
    /// Narrow `iconst` bit patterns may be sign-extended in `Imm64`; only
    /// the source width's low bits participate in the narrow operation.
    #[inline]
    fn narrow_band_mask32(&mut self, ty: Type, mask: u64) -> u32 {
        let bits = ty.bits().min(32);
        let type_mask = if bits == 32 { u32::MAX as u64 } else { (1u64 << bits) - 1 };
        (mask & type_mask) as u32
    }

    /// PLIRON: is `val` a narrow constant `band` whose lowering is the
    /// widened 32-bit form? The lowering rule below is what creates the
    /// zero-upper-bits invariant consumed by `extend_to_gpr`; keeping the
    /// proof tied to that exact producer shape avoids relying on the
    /// generally undefined upper bits of narrow x64 values. The one higher
    /// priority producer rewrite that can delete the mask (`SHIFTAND` on
    /// an identity shift mask) is excluded: it leaves the shift result's
    /// upper bits unproved.
    fn pliron_wide_zeroed_narrow_band(&mut self, val: Value) -> bool {
        let (ty, args) = {
            let dfg = self.lower_ctx.dfg();
            let val = dfg.resolve_aliases(val);
            let Some(inst) = dfg.value_def(val).inst() else {
                return false;
            };
            let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = dfg.insts[inst]
            else {
                return false;
            };
            (dfg.value_type(val), args)
        };
        if !self.pliron_x64_narrowand() || ty.bits() > 16 {
            return false;
        }
        let iconst = |v: Value| {
            let dfg = self.lower_ctx.dfg();
            let v = dfg.resolve_aliases(v);
            let inst = dfg.value_def(v).inst()?;
            match dfg.insts[inst] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits() as u64),
                _ => None,
            }
        };
        let Some(mask) = iconst(args[0]).or_else(|| iconst(args[1])) else {
            return false;
        };
        // `SHIFTAND` has priority over the widened mask only in the exact
        // rhs-constant form its ISLE pattern matches. If it fires, the
        // value physically comes from the shift rather than the wide `and`.
        if iconst(args[0]).is_none() {
            if let Some(shift) = (|| {
                let dfg = self.lower_ctx.dfg();
                let x = dfg.resolve_aliases(args[0]);
                let inst = dfg.value_def(x).inst()?;
                let InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    args: shargs,
                } = dfg.insts[inst]
                else {
                    return None;
                };
                iconst(shargs[1])
            })() {
                if self.pliron_ishl_and_identity(ty, shift, mask) {
                    return false;
                }
            }
        }
        true
    }

    /// PLIRON (`PLIRON_X64_SHIFTAND`, default on, `=0` disables): is
    /// `(x << s) & mask` identity because the mask covers every bit the
    /// shift can leave set? CLIF shift amounts are modulo the value width.
    fn pliron_ishl_and_identity(&mut self, ty: Type, shift: u64, mask: u64) -> bool {
        if std::env::var_os("PLIRON_X64_SHIFTAND").is_some_and(|v| v == "0") {
            return false;
        }
        let bits = u64::from(ty.bits());
        if bits == 0 || bits > 64 {
            return false;
        }
        let all = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let s = shift % bits;
        let kept = if s == 0 { all } else { all << s };
        (mask & all) & kept == kept
    }

    fn put_in_reg_mem(&mut self, val: Value) -> RegMem {
        let inputs = self.lower_ctx.get_value_as_source_or_const(val);

        if let Some(c) = inputs.constant {
            let ty = self.value_type(val);
            let cheap_int_imm = ty.is_int()
                && ty.bits() <= 64
                && (c <= u64::from(u32::MAX)
                    || i32::try_from(c as i64).is_ok()
                    || ty.bits() <= 32)
                && pliron_x64_regmem_imm32();
            if c != 0 && !cheap_int_imm {
                // A load from the constant pool is better than a
                // rematerialization into a register, because it reduces
                // register pressure.
                let vcode_constant = self.emit_u64_le_const(c);
                return RegMem::mem(SyntheticAmode::ConstantOffset(vcode_constant));
            }
            // Zero materializes as `xorl` (and 32-bit / simm32 integer
            // constants as 5-7 byte `rematerialize_cheap` moves) — faster and
            // smaller than an 8-byte `.text` constant-pool load in hot loops
            // (e.g. cmov in binary search).
            return RegMem::reg(self.put_in_reg(val));
        }

        if let Some(load) = self.sinkable_load(val) {
            return RegMem::Mem {
                addr: self.sink_load(&load),
            };
        }

        RegMem::reg(self.put_in_reg(val))
    }

    #[inline]
    fn encode_fcmp_imm(&mut self, imm: &FcmpImm) -> u8 {
        imm.encode()
    }

    #[inline]
    fn encode_round_imm(&mut self, imm: &RoundImm) -> u8 {
        imm.encode()
    }

    #[inline]
    fn has_avx(&mut self) -> bool {
        self.backend.x64_flags.has_avx()
    }

    #[inline]
    fn use_avx2(&mut self) -> bool {
        self.backend.x64_flags.has_avx() && self.backend.x64_flags.has_avx2()
    }

    #[inline]
    fn has_avx512bw(&mut self) -> bool {
        self.backend.x64_flags.has_avx512bw()
    }

    #[inline]
    fn has_avx512vl(&mut self) -> bool {
        self.backend.x64_flags.has_avx512vl()
    }

    #[inline]
    fn has_avx512dq(&mut self) -> bool {
        self.backend.x64_flags.has_avx512dq()
    }

    #[inline]
    fn has_avx512f(&mut self) -> bool {
        self.backend.x64_flags.has_avx512f()
    }

    #[inline]
    fn has_avx512bitalg(&mut self) -> bool {
        self.backend.x64_flags.has_avx512bitalg()
    }

    #[inline]
    fn has_avx512vbmi(&mut self) -> bool {
        self.backend.x64_flags.has_avx512vbmi()
    }

    #[inline]
    fn use_apx(&mut self) -> bool {
        self.backend.x64_flags.has_apx()
    }

    #[inline]
    fn has_lzcnt(&mut self) -> bool {
        self.backend.x64_flags.has_lzcnt()
    }

    #[inline]
    fn has_bmi1(&mut self) -> bool {
        self.backend.x64_flags.has_bmi1()
    }

    #[inline]
    fn has_bmi2(&mut self) -> bool {
        self.backend.x64_flags.has_bmi2()
    }

    /// pliron: true when `val` is not an `iconst` — the `emit_cmp` LHS-load
    /// swap keeps constants in the RMI/imm slot, so it must not fire when the
    /// other operand is a constant (`cmp reg, imm` / `test reg, reg` wins).
    #[inline]
    fn pliron_not_iconst(&mut self, val: Value) -> bool {
        self.lower_ctx
            .get_value_as_source_or_const(val)
            .constant
            .is_none()
    }

    /// pliron: may `val` be tied to a two-address arithmetic destination
    /// without losing an immediate or memory-operand folding opportunity?
    /// Constants and sinkable loads are more profitable in the rhs RMI
    /// operand; ordinary register values are not. Also centralizes the
    /// `PLIRON_X64_TWOADDR=0` kill switch for the commutative-swap rules.
    #[inline]
    fn pliron_twoaddr_reg_operand(&mut self, val: Value) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_TWOADDR").map_or(true, |v| v != "0")
        });
        *ON && self.pliron_not_iconst(val) && self.sinkable_load(val).is_none()
    }

    /// pliron (`PLIRON_X64_TWOADDR` + `PLIRON_X64_TWOADDR_DEFBLK`, default on
    /// since 2026-12-26, `=0` off):
    /// tie a commutative integer two-address op (`imul`, `band`, `bor`, `bxor`)
    /// to `y` instead of `x` when `y` is a single-use register operand and
    /// either `x` has multiple uses, or (under `PLIRON_X64_TWOADDR_DEFBLK`,
    /// using direct use counts so a multi-use consumer doesn't transitively
    /// mask a single-use operand) `y` has one direct use defined in the
    /// current block while `x` is loop-invariant in that block (`loop_depth(x)
    /// < loop_depth(cur)`). Restricting `x` to strictly shallower loop depth
    /// guarantees `x` is live across the loop backedge (copy unavoidable if
    /// tied to `x`) and never disrupts same-loop accumulator coalescing.
    #[inline]
    fn pliron_twoaddr_tie_rhs(&mut self, x: Value, y: Value) -> bool {
        if !self.pliron_twoaddr_reg_operand(y) {
            return false;
        }
        if !self.value_has_multiple_uses(y) && self.value_has_multiple_uses(x) {
            return true;
        }
        static DEFBLK: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_TWOADDR_DEFBLK").map_or(true, |v| v != "0")
        });
        if !*DEFBLK || !self.lower_ctx.value_single_direct_use(y) {
            return false;
        }
        let Some(cur) = self.lower_ctx.cur_inst_block() else {
            return false;
        };
        self.lower_ctx.value_def_block(y) == Some(cur)
            && self.lower_ctx.value_is_loop_invariant_in(x, cur)
    }

    /// pliron (`PLIRON_X64_TWOADDR_F`, default on, `=0` off): tie a commutative SSE
    /// `fadd`/`fmul` destination to `y` instead of `x` when `y` dies here
    /// (one use, defined in this block, a register operand) and `x` lives
    /// on (other uses, or defined in another block: a loop-invariant
    /// factor). Without the swap the two-address form copies `x` first
    /// (`movdqa c, t; mulpd v, t` instead of `mulpd c, v`).
    fn pliron_tie_rhs(&mut self, x: Value, y: Value) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            !matches!(std::env::var("PLIRON_X64_TWOADDR_F").as_deref(), Ok("0"))
        });
        // `y` may be a single-use load: SSE does not fold an unaligned
        // one (`movdqu`), so it is loaded either way, and when it does
        // fold the tied form `movdqa x, t; mulpd (m), t` is no shorter
        // than `movdqu (m), y; mulpd x, y`. A constant stays in the rhs.
        if !*ON || !self.pliron_not_iconst(y) || !self.lower_ctx.value_single_direct_use(y) {
            return false;
        }
        let cur = self.lower_ctx.cur_inst_block();
        if cur.is_none() || self.lower_ctx.value_def_block(y) != cur {
            return false;
        }
        !self.lower_ctx.value_single_direct_use(x) || self.lower_ctx.value_def_block(x) != cur
    }

    fn pliron_tie_accum_rhs(&mut self, cur_inst: Inst, x: Value, y: Value) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_TWOADDR_ACCUM").as_deref() == Ok("1")
        });
        if !*ON || self.backend.x64_flags.has_avx() {
            return false;
        }
        let Some(cur_block) = self.lower_ctx.f.layout.inst_block(cur_inst) else {
            return false;
        };
        let is_accum = |v: Value| -> bool {
            let dfg = &self.lower_ctx.f.dfg;
            let rv = dfg.resolve_aliases(v);
            if dfg.inst_results(cur_inst).len() != 1 {
                return false;
            }
            let res = dfg.resolve_aliases(dfg.first_result(cur_inst));
            let crate::ir::ValueDef::Param(hdr, slot) = dfg.value_def(rv) else {
                return false;
            };
            let single = self.lower_ctx.value_single_direct_use(rv);
            if !single {
                // Ensure `rv` is not read later in `cur_block` itself.
                let mut after = false;
                for bi in self.lower_ctx.f.layout.block_insts(cur_block) {
                    if bi == cur_inst {
                        after = true;
                        continue;
                    }
                    if after && dfg.inst_values(bi).any(|a| dfg.resolve_aliases(a) == rv) {
                        return false;
                    }
                }
            }
            let mut stack = [cur_block; 8];
            let mut sp = 1usize;
            let mut seen = [cur_block; 8];
            let mut nseen = 1usize;
            let mut found_backedge = false;
            let mut exhausted = true;
            while sp > 0 {
                sp -= 1;
                let b = stack[sp];
                if !single && b != cur_block {
                    if self
                        .lower_ctx
                        .f
                        .layout
                        .block_insts(b)
                        .any(|bi| dfg.inst_values(bi).any(|a| dfg.resolve_aliases(a) == rv))
                    {
                        return false;
                    }
                }
                let Some(term) = self.lower_ctx.f.layout.last_inst(b) else {
                    continue;
                };
                let inst_data = &dfg.insts[term];
                if !matches!(
                    inst_data.opcode(),
                    Opcode::Jump | Opcode::Brif | Opcode::Return | Opcode::Trap
                ) {
                    if !single {
                        return false;
                    }
                    continue;
                }
                for bc in inst_data.branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
                    let dst = bc.block(&dfg.value_lists);
                    if dst == hdr {
                        if let Some(a) = bc
                            .args(&dfg.value_lists)
                            .nth(slot)
                            .and_then(|z| z.as_value())
                        {
                            if dfg.resolve_aliases(a) == res {
                                found_backedge = true;
                                if single {
                                    return true;
                                }
                            } else if !single {
                                return false;
                            }
                        } else if !single {
                            return false;
                        }
                        continue;
                    }
                    if !seen[..nseen].contains(&dst) {
                        if nseen >= 8 || sp >= 8 {
                            exhausted = false;
                            continue;
                        }
                        seen[nseen] = dst;
                        nseen += 1;
                        stack[sp] = dst;
                        sp += 1;
                    }
                }
            }
            found_backedge && (single || exhausted)
        };
        is_accum(y) && !is_accum(x) && self.sinkable_load(y).is_none()
    }

    /// pliron (`PLIRON_X64_TWOADDR_F`, default on, `=0` off): the stock
    /// `(fmul (sinkable_load x) y) => mulpd y, x` swap ties the
    /// destination to `y` so the load can be the memory operand, but SSE
    /// (no AVX) folds a 128-bit operand only when it is `aligned`: an
    /// unaligned load is emitted as its own `movdqu` anyway, and a `y`
    /// that lives on is copied first. appbench-ext's `fft_f64` scales a
    /// buffer by a hoisted splat: `movdqu (p), a; movdqa c, t; mulpd a, t`
    /// per vector instead of `movdqu (p), a; mulpd c, a`. True when that
    /// swap would cost the copy: keep `x` as the tied operand.
    fn pliron_sse_unfolded_load(&mut self, x: Value, y: Value) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            !matches!(std::env::var("PLIRON_X64_TWOADDR_F").as_deref(), Ok("0"))
        });
        if !*ON || self.backend.x64_flags.has_avx() {
            return false;
        }
        let Some(load) = self.sinkable_load(x) else {
            return false;
        };
        let dfg = self.lower_ctx.dfg();
        if dfg.insts[load.inst].memflags_data(dfg).is_none_or(|f| f.aligned()) {
            return false;
        }
        let cur = self.lower_ctx.cur_inst_block();
        !self.lower_ctx.value_single_direct_use(y) || self.lower_ctx.value_def_block(y) != cur
    }

    /// pliron: `PLIRON_X64_AMODEIADD=0` disables folding `K<<s` of an
    /// `iadd`-inside-`ishl` index into the amode displacement.
    #[inline]
    fn pliron_amode_iadd(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_AMODEIADD").map_or(true, |v| v != "0")
        });
        *ON
    }

    /// pliron: `PLIRON_X64_IMULAMODE=0` disables folding a power-of-two
    /// `imul` index into the scaled index of an x64 addressing mode.
    #[inline]
    fn pliron_amode_imul(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_IMULAMODE").map_or(true, |v| v != "0")
        });
        *ON
    }

    /// pliron: `PLIRON_X64_IMULSHL=0` disables lowering a power-of-two
    /// `imul` to the one-cycle `shl` with the same wrapped result.
    #[inline]
    fn pliron_imul_shift(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_IMULSHL").map_or(true, |v| v != "0")
        });
        *ON
    }

    /// pliron: `PLIRON_X64_SMUL_IMM=0` restores the fixed-RAX/RDX
    /// widening `imul` for checked signed multiplies. Default on; despite
    /// the historical knob name this switches the whole compact
    /// two/three-operand checked-`smul_overflow` lowering.
    #[inline]
    fn pliron_x64_smul_imm(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_SMUL_IMM").map_or(true, |v| v != "0")
        });
        *ON
    }

    /// pliron: `PLIRON_X64_BITTAB=0` disables the `(bitmap >> x) & 1`
    /// -> `bt` fold in `is_nonzero_band`.
    #[inline]
    fn pliron_bittab(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_BITTAB").map_or(true, |v| v != "0")
        });
        *ON
    }

    /// pliron: `PLIRON_X64_BT_SYM=0` disables the symmetric `(1 << b) & a`
    /// -> `bt` fold in `is_nonzero_band` (default on since 2026-12-26).
    #[inline]
    fn pliron_x64_bt_sym(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_BT_SYM").as_deref() != Ok("0"));
        *ON
    }

    /// pliron: `PLIRON_X64_FCVT_UWIDEN=0` disables lowering
    /// `(fcvt_from_uint $F32X4 (uwiden_{low,high} $I32X4 _))` directly to
    /// `cvtdq2ps` (default on since 2026-12-26).
    #[inline]
    fn pliron_x64_fcvt_uwiden(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_FCVT_UWIDEN").as_deref() != Ok("0"));
        *ON
    }

    /// pliron: `PLIRON_X64_FCVT_INRANGE=0` disables lowering dominating-guarded
    /// in-range `fcvt_to_uint_sat.{i8,i16,i32}` (and widened `ireduce` clamp
    /// forms) directly to `cvttss2si`/`cvttsd2si` (default on since 2026-12-26).
    #[inline]
    fn pliron_x64_fcvt_inrange(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_FCVT_INRANGE").as_deref() != Ok("0"));
        *ON
    }

    #[inline]
    fn pliron_fcvt_in_u_range(&mut self, val: Value, max_k: u64) -> bool {
        self.lower_ctx.fcvt_in_u_range(val, max_k)
    }

    /// pliron: `PLIRON_X64_VROTR_PSHUFB=0` disables lowering byte-aligned
    /// 32-bit vector lane rotates (`(x >>u r) | (x << l)` for `(r,l)` in
    /// `(8,24),(16,16),(24,8)`) to `pshufb` (SSSE3) / `vpshufb` (AVX2)
    /// (default on since 2026-12-26).
    #[inline]
    fn pliron_x64_vrotr_pshufb(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_VROTR_PSHUFB").as_deref() != Ok("0"));
        *ON
    }

    #[inline]
    fn pliron_rotr32_pair_amt(&mut self, r: u64, l: u64) -> Option<u64> {
        match (r & 31, l & 31) {
            (8, 24) => Some(8),
            (16, 16) => Some(16),
            (24, 8) => Some(24),
            _ => None,
        }
    }

    fn pliron_xmm_rotr32_mask(&mut self, amt: u64) -> XmmMem128 {
        let base: [u8; 16] = match amt {
            8 => [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12],
            16 => [2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13],
            24 => [3, 0, 1, 2, 7, 4, 5, 6, 11, 8, 9, 10, 15, 12, 13, 14],
            _ => unreachable!("unexpected rotr32 byte-aligned amt {amt}"),
        };
        let c = self
            .lower_ctx
            .use_constant(VCodeConstantData::Generated(ConstantData::from(&base[..])));
        XmmMem128::unwrap_new(RegMem::mem(SyntheticAmode::ConstantOffset(c)))
    }

    fn pliron_ymm_rotr32_mask(&mut self, amt: u64) -> XmmMem256 {
        let base: [u8; 16] = match amt {
            8 => [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12],
            16 => [2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13],
            24 => [3, 0, 1, 2, 7, 4, 5, 6, 11, 8, 9, 10, 15, 12, 13, 14],
            _ => unreachable!("unexpected rotr32 byte-aligned amt {amt}"),
        };
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&base);
        bytes[16..].copy_from_slice(&base);
        let c = self
            .lower_ctx
            .use_constant(VCodeConstantData::Generated(ConstantData::from(&bytes[..])));
        XmmMem256::unwrap_new(RegMem::mem(SyntheticAmode::ConstantOffset(c)))
    }

    /// pliron: `PLIRON_X64_POPCNT_SSSE3=0` disables lowering scalar
    /// `do_popcnt` (`i32`/`i64`) via SSSE3/AVX `pshufb` nibble lookup +
    /// `psadbw` when `!has_popcnt` (default on since 2026-12-26).
    #[inline]
    fn pliron_x64_popcnt_ssse3(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_POPCNT_SSSE3").as_deref() != Ok("0"));
        *ON
    }

    /// pliron: true when `flags` marks a non-SeqCst `atomic_store` that may
    /// omit `mfence` on x86-TSO (`PLIRON_X64_ATOMIC_ORDER=1` in lowering).
    #[inline]
    fn pliron_mem_no_fence(&mut self, flags: MemFlagsData) -> bool {
        flags.no_fence()
    }

    /// pliron (`PLIRON_X64_TLS_FS=1`): true when the current `tls_value`
    /// instruction should lower to offset-only `ElfTlsIeOff`.
    #[inline]
    fn pliron_tls_fs_cur(&mut self) -> bool {
        let Some(inst) = self.lower_ctx.cur_inst() else {
            return false;
        };
        crate::context::pliron_tls_fs_inst(inst)
    }

    /// pliron (`PLIRON_X64_TLS_FS=1`): if `addr` is an offset-only TLS base
    /// (or `iadd` of one with an `i32` constant), return `(base, total_off)`.
    fn pliron_tls_fs_addr(&mut self, flags: MemFlagsData, addr: Value, offset: Offset32) -> Option<FsAddrPair> {
        if !flags.notrap() || flags.volatile() {
            return None;
        }
        let base_off = i32::from(offset);
        let addr = self.lower_ctx.f.dfg.resolve_aliases(addr);
        if crate::context::pliron_tls_fs_val(addr) {
            return Some(FsAddrPair { base: addr, offset: base_off });
        }
        let inst = self.def_inst(addr)?;
        if let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = self.lower_ctx.f.dfg.insts[inst]
        {
            let a0 = self.lower_ctx.f.dfg.resolve_aliases(args[0]);
            let a1 = self.lower_ctx.f.dfg.resolve_aliases(args[1]);
            if crate::context::pliron_tls_fs_val(a0) {
                let c = i32::try_from(self.i64_from_iconst(a1)?).ok()?;
                return Some(FsAddrPair { base: a0, offset: base_off.checked_add(c)? });
            }
            if crate::context::pliron_tls_fs_val(a1) {
                let c = i32::try_from(self.i64_from_iconst(a0)?).ok()?;
                return Some(FsAddrPair { base: a1, offset: base_off.checked_add(c)? });
            }
        }
        None
    }

    fn pliron_tls_fs_store_imm(&mut self, ty: Type, val: Value) -> Option<i32> {
        let imm = self.i64_from_iconst(val)? as u64;
        match ty.bits() {
            8 => Some(imm as u8 as i32),
            16 => Some(imm as u16 as i32),
            32 => Some(imm as u32 as i32),
            64 => {
                let s = imm as i64;
                i32::try_from(s).ok()
            }
            _ => None,
        }
    }

    fn pliron_fs_pair_base(&mut self, p: FsAddrPair) -> Value {
        p.base
    }
    fn pliron_fs_pair_off(&mut self, p: FsAddrPair) -> i32 {
        p.offset
    }

    fn pliron_tls_fs_cmp_load_swap(&mut self, val: Value, cc: &IntCC, imm: u64) -> Option<FsCmpSpec> {
        let swapped = cc.swap_args();
        self.pliron_tls_fs_cmp_load(val, &swapped, imm)
    }

    fn pliron_tls_fs_cmp_load(&mut self, val: Value, cc: &IntCC, imm: u64) -> Option<FsCmpSpec> {
        if self.lower_ctx.value_has_multiple_uses(val) {
            return None;
        }
        let inst = self.is_sinkable_inst(val)?;
        let InstructionData::Load {
            opcode,
            arg,
            flags,
            offset,
        } = self.lower_ctx.f.dfg.insts[inst]
        else {
            return None;
        };
        let flags = self.lower_ctx.f.dfg.mem_flags[flags];
        if flags.explicit_endianness() == Some(Endianness::Big) {
            return None;
        }
        let ty = match opcode {
            Opcode::Uload8 => types::I8,
            Opcode::Uload16 => types::I16,
            Opcode::Uload32 => types::I32,
            Opcode::Load => {
                let lt = self.lower_ctx.output_ty(inst, 0);
                if !lt.is_int() || lt.is_vector() || lt.bits() > 64 {
                    return None;
                }
                lt
            }
            _ => return None,
        };
        let pair = self.pliron_tls_fs_addr(flags, arg, offset)?;
        let imm32 = match ty.bits() {
            8 => {
                if !matches!(
                    *cc,
                    IntCC::Equal
                        | IntCC::NotEqual
                        | IntCC::UnsignedLessThan
                        | IntCC::UnsignedLessThanOrEqual
                        | IntCC::UnsignedGreaterThan
                        | IntCC::UnsignedGreaterThanOrEqual
                ) || imm > 0xff
                {
                    return None;
                }
                imm as i32
            }
            16 => {
                if !matches!(
                    *cc,
                    IntCC::Equal
                        | IntCC::NotEqual
                        | IntCC::UnsignedLessThan
                        | IntCC::UnsignedLessThanOrEqual
                        | IntCC::UnsignedGreaterThan
                        | IntCC::UnsignedGreaterThanOrEqual
                ) || imm > 0xffff
                {
                    return None;
                }
                imm as i32
            }
            32 => {
                if imm > 0xffff_ffff {
                    return None;
                }
                imm as u32 as i32
            }
            64 => i32::try_from(imm as i64).ok()?,
            _ => return None,
        };
        Some(FsCmpSpec {
            inst,
            ty,
            base: pair.base,
            offset: pair.offset,
            imm: imm32,
        })
    }

    fn pliron_fs_cmp_ty(&mut self, s: FsCmpSpec) -> Type {
        self.lower_ctx.sink_inst(s.inst);
        s.ty
    }
    fn pliron_fs_cmp_base(&mut self, s: FsCmpSpec) -> Value {
        s.base
    }
    fn pliron_fs_cmp_off(&mut self, s: FsCmpSpec) -> i32 {
        s.offset
    }
    fn pliron_fs_cmp_imm(&mut self, s: FsCmpSpec) -> i32 {
        s.imm
    }

    /// PLIRON (`PLIRON_X64_ANDZF`, default on since 2026-12-25, `=0` off;
    /// HD §2-1 / §5-2): true when `band_val` is defined in the current
    /// block and has another use besides the zero-test, so `and`/`blsr` can
    /// set ZF directly via `produces_flags_opportunistic_def` instead of
    /// emitting a redundant `test` alongside the `and`/`blsr`.
    #[inline]
    fn pliron_x64_andzf_ok(&mut self, val: Value) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            !matches!(std::env::var("PLIRON_X64_ANDZF").as_deref(), Ok("0"))
        });
        if !*ON || !self.lower_ctx.value_has_multiple_uses(val) {
            return false;
        }
        let cur = self.lower_ctx.cur_inst_block();
        cur.is_some() && self.lower_ctx.value_def_block(val) == cur
    }

    /// pliron: `PLIRON_X64_IMULEA=1` `imul` → `lea` for odd small
    /// multipliers — see `mul_lea_shift` below.
    fn pliron_mul_lea_d(&mut self, c: u64) -> Option<u8> {
        mul_lea_shift(c)
    }

    /// pliron: split `c = d·2^k` into the one-LEA odd multiplier `d`
    /// and the trailing shift `k` (`80 = 5·16` for tiny-skia's `Edge`).
    /// Exact `d` stays with the single-instruction rule above; pure
    /// powers of two stay with the shift rule.
    fn pliron_mul_lea_scaled(&mut self, c: u64) -> Option<(u8, u8)> {
        if !imulea_enabled() || c == 0 {
            return None;
        }
        let tail = c.trailing_zeros();
        if tail == 0 {
            return None;
        }
        let odd = c >> tail;
        let lea = match odd {
            3 => 1u8,
            5 => 2,
            9 => 3,
            _ => return None,
        };
        Some((lea, u8::try_from(tail).ok()?))
    }

    /// pliron: the outermost `iadd` behind an amode has a non-address
    /// use, so it materializes in a register regardless. Decomposing it
    /// into the access's base/displacement then saves no instruction and
    /// keeps the pre-add input live alongside the materialized sum — in
    /// a stepped-cursor loop that is exactly the forced recurrence copy.
    /// Under `PLIRON_X64_SUAMODE` (default on) refuse that decomposition;
    /// memory-only multi-use addresses still decompose (no register is
    /// otherwise needed). `=0` keeps the stock unconditional form.
    ///
    /// `PLIRON_X64_SUAMODE_LEA=1` (opt-in): a use as `iadd v, K` is not a
    /// reason, because that add's own `lea` folds `v` (`lea K(a, b)`)
    /// and `v` then needs no register at all. num-bigint's `montgomery`
    /// walks `a + i` with `load (a + i)` and the end test `a + i + 8 <
    /// end`: the refusal kept `lea (a, i), t; mov (t), x` next to `lea
    /// 8(a, i)`, one instruction a limb more than `mov (a, i), x`.
    fn pliron_amode_sum_materializes(&mut self, v: Value) -> bool {
        if !su_amode_enabled() {
            return false;
        }
        if su_amode_lea() {
            self.lower_ctx.has_reg_use(v)
        } else {
            self.lower_ctx.has_non_amode_use(v)
        }
    }

    /// pliron: `iadd x, K` as an amode operand. Under
    /// `PLIRON_X64_SUAMODE=1` the `to_amode_add` displacement fold
    /// fires only when the sum has ≤1 direct use — a multi-use result
    /// is materialized anyway for its other consumers, and folding
    /// then keeps `x` live alongside it (parse's digit adds: folded
    /// `lea -0x30(char, acc*2)` kept `char` live across the range
    /// check → spills; `lea (digit, acc*2)` frees it). Off =
    /// unconditional fold (stock). Returns `(x, K)`.
    fn pliron_iadd_su_iconst(&mut self, v: Value) -> Option<(Value, i64)> {
        let v = self.lower_ctx.dfg().resolve_aliases(v);
        let inst = self.lower_ctx.dfg().value_def(v).inst()?;
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = self.lower_ctx.dfg().insts[inst]
        else {
            return None;
        };
        if su_amode_enabled() && !self.lower_ctx.value_single_direct_use(v) {
            return None;
        }
        for i in 0..2 {
            let kv = self.lower_ctx.dfg().resolve_aliases(args[1 - i]);
            let Some(d) = self.lower_ctx.dfg().value_def(kv).inst() else {
                continue;
            };
            if let InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } = self.lower_ctx.dfg().insts[d]
            {
                let x = self.lower_ctx.dfg().resolve_aliases(args[i]);
                return Some((x, imm.bits()));
            }
        }
        None
    }

    #[inline]
    fn use_popcnt(&mut self) -> bool {
        self.backend.x64_flags.has_popcnt() && self.backend.x64_flags.has_sse42()
    }

    #[inline]
    fn use_fma(&mut self) -> bool {
        self.backend.x64_flags.has_avx() && self.backend.x64_flags.has_fma()
    }

    fn use_avx_vnni(&mut self) -> bool {
        self.backend.x64_flags.has_avx() && self.backend.x64_flags.has_avx_vnni()
    }

    fn use_avx512vnni(&mut self) -> bool {
        self.backend.x64_flags.has_avx512vl() && self.backend.x64_flags.has_avx512vnni()
    }

    #[inline]
    fn has_sse3(&mut self) -> bool {
        self.backend.x64_flags.has_sse3()
    }

    #[inline]
    fn has_ssse3(&mut self) -> bool {
        self.backend.x64_flags.has_ssse3()
    }

    #[inline]
    fn has_sse41(&mut self) -> bool {
        self.backend.x64_flags.has_sse41()
    }

    #[inline]
    fn use_sse42(&mut self) -> bool {
        self.backend.x64_flags.has_sse41() && self.backend.x64_flags.has_sse42()
    }

    #[inline]
    fn has_cmpxchg16b(&mut self) -> bool {
        self.backend.x64_flags.has_cmpxchg16b()
    }

    #[inline]
    fn shift_mask(&mut self, ty: Type) -> u8 {
        debug_assert!(ty.lane_bits().is_power_of_two());

        (ty.lane_bits() - 1) as u8
    }

    fn shift_amount_masked(&mut self, ty: Type, val: Imm64) -> u8 {
        (val.bits() as u8) & self.shift_mask(ty)
    }

    #[inline]
    fn simm32_from_value(&mut self, val: Value) -> Option<GprMemImm> {
        let imm = self.i64_from_iconst(val)?;
        Some(GprMemImm::unwrap_new(RegMemImm::Imm {
            simm32: i32::try_from(imm).ok()?.cast_unsigned(),
        }))
    }

    fn sinkable_load(&mut self, val: Value) -> Option<SinkableLoad> {
        if let Some(inst) = self.is_sinkable_inst(val) {
            if let Some((addr_input, offset)) =
                is_mergeable_load(self.lower_ctx, inst, MergeableLoadSize::Min32)
            {
                return Some(SinkableLoad {
                    inst,
                    addr_input,
                    offset,
                });
            }
        }
        self.sinkable_reduced_ext_load(val, MergeableLoadSize::Min32)
    }

    fn sinkable_load_exact(&mut self, val: Value) -> Option<SinkableLoad> {
        if let Some(inst) = self.is_sinkable_inst(val) {
            if let Some((addr_input, offset)) =
                is_mergeable_load(self.lower_ctx, inst, MergeableLoadSize::Exact)
            {
                return Some(SinkableLoad {
                    inst,
                    addr_input,
                    offset,
                });
            }
        }
        self.sinkable_reduced_ext_load(val, MergeableLoadSize::Exact)
    }

    #[inline]
    fn pliron_sink_reduce_load_enabled(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_SINK_REDUCE_LOAD").map_or(true, |v| v != "0")
        });
        *ON
    }

    #[inline]
    fn pliron_cmpw_lcp_enabled(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_CMPW_LCP").map_or(true, |v| v != "0")
        });
        *ON
    }

    #[inline]
    fn pliron_i16_const_simm8(&mut self, imm: u64) -> Option<i8> {
        i8::try_from(imm as i16).ok()
    }

    #[inline]
    fn pliron_i32_const_simm8(&mut self, imm: u64) -> Option<i8> {
        i8::try_from(imm as i32).ok()
    }

    #[inline]
    fn pliron_i64_const_simm8(&mut self, imm: u64) -> Option<i8> {
        i8::try_from(imm as i64).ok()
    }

    #[inline]
    fn pliron_i64_const_simm32(&mut self, imm: u64) -> Option<i32> {
        i32::try_from(imm as i64).ok()
    }

    fn sinkable_zext_load_8(&mut self, val: Value) -> Option<SinkableLoad8> {
        let inst = self.is_sinkable_inst(val)?;
        sinkable_zext_load(self.lower_ctx, inst, 8).map(SinkableLoad8)
    }

    fn sinkable_zext_load_16(&mut self, val: Value) -> Option<SinkableLoad16> {
        let inst = self.is_sinkable_inst(val)?;
        sinkable_zext_load(self.lower_ctx, inst, 16).map(SinkableLoad16)
    }

    fn sinkable_zext_load_32(&mut self, val: Value) -> Option<SinkableLoad32> {
        let inst = self.is_sinkable_inst(val)?;
        sinkable_zext_load(self.lower_ctx, inst, 32).map(SinkableLoad32)
    }

    /// Equality and inequality are the only comparisons that can be narrowed
    /// from a zero-extended value to its memory width without knowing the
    /// other operand's upper bits (the constant forms separately range-check
    /// their immediate).
    /// pliron: `ult`/`ugt`/`ule`/`uge`, the codes whose result `cmp` leaves
    /// in CF (`iadd_uext_ucmp`'s `adc`/`sbb` rules).
    fn pliron_intcc_cf(&mut self, cc: &IntCC) -> bool {
        matches!(
            cc,
            IntCC::UnsignedLessThan
                | IntCC::UnsignedGreaterThan
                | IntCC::UnsignedLessThanOrEqual
                | IntCC::UnsignedGreaterThanOrEqual
        )
    }

    /// pliron (`PLIRON_X64_SELCARRY_MEM`, default on, `=0` off): sink an
    /// exact-width load directly into `adc_of_cmp`/`sbb_of_cmp`'s `cmp`.
    #[inline]
    fn pliron_x64_selcarry_mem(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_SELCARRY_MEM").as_deref() != Ok("0"));
        *ON
    }

    /// pliron (`PLIRON_X64_ATOMIC_SUB_IMM`, default on, `=0` off): negate constant
    /// `atomic_rmw Sub` operands at compile time (`mov $-c; lock xadd`).
    #[inline]
    fn pliron_x64_atomic_sub_imm(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_ATOMIC_SUB_IMM").as_deref() != Ok("0"));
        *ON
    }

    #[inline]
    fn pliron_ty_wrapping_neg(&mut self, ty: Type, x: u64) -> u64 {
        let neg = x.wrapping_neg();
        let bits = ty.bits();
        if bits >= 64 {
            neg
        } else {
            neg & ((1u64 << bits) - 1)
        }
    }

    /// pliron (`PLIRON_X64_BOR_SHL_LEA`, default on, `=0` off): lower
    /// multi-use `(x << s) | k` with disjoint bits (`0 < k < (1 << s)`) to
    /// `lea k(r)`.
    #[inline]
    fn pliron_x64_bor_shl_lea(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var("PLIRON_X64_BOR_SHL_LEA").as_deref() != Ok("0"));
        *ON
    }

    #[inline]
    fn pliron_bor_shl_lea_disp(&mut self, ty: Type, s: u8, k: u64) -> Option<i32> {
        let bits = ty.bits();
        let sh = u32::from(s) & (bits - 1);
        if sh == 0 || k == 0 || k > i32::MAX as u64 {
            return None;
        }
        let max_k = if sh >= 64 { u64::MAX } else { (1u64 << sh) - 1 };
        (k <= max_k).then_some(k as i32)
    }

    /// pliron (`PLIRON_X64_SELCARRY`, default on, `=0` off): is `y` exactly
    /// `x + 1`?
    /// `y = iadd x, 1`, or `x = iadd b, k` and `y = iadd b, k + 1` with
    /// constant `k` (the two children `2i + 1`, `2i + 2` of a heap index).
    fn pliron_succ(&mut self, x: Value, y: Value) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            !matches!(std::env::var("PLIRON_X64_SELCARRY").as_deref(), Ok("0"))
        });
        if !*ON {
            return false;
        }
        let dfg = self.lower_ctx.dfg();
        let konst = |v: Value| -> Option<i64> {
            let v = dfg.resolve_aliases(v);
            let i = dfg.value_def(v).inst()?;
            match dfg.insts[i] {
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
                _ => None,
            }
        };
        // `v` as `base + k` (`k = 0` when `v` is not an add of a constant).
        let split = |v: Value| -> (Value, i64) {
            let v = dfg.resolve_aliases(v);
            if let Some(i) = dfg.value_def(v).inst()
                && let InstructionData::Binary { opcode: Opcode::Iadd, args } = dfg.insts[i]
            {
                if let Some(k) = konst(args[1]) {
                    return (dfg.resolve_aliases(args[0]), k);
                }
                if let Some(k) = konst(args[0]) {
                    return (dfg.resolve_aliases(args[1]), k);
                }
            }
            (v, 0)
        };
        let (bx, kx) = split(x);
        let (by, ky) = split(y);
        if by == dfg.resolve_aliases(x) && ky == 1 {
            return true;
        }
        bx == by && kx.checked_add(1) == Some(ky)
    }

    fn pliron_intcc_eq_ne(&mut self, cc: &IntCC) -> bool {
        matches!(cc, IntCC::Equal | IntCC::NotEqual)
    }

    /// pliron (`PLIRON_X64_ZEXT_CMP_ORD`, default on, `=0` off): unsigned
    /// ordered comparisons (`ult`, `ule`, `ugt`, `uge`) and equality on a
    /// zero-extended narrow load (`uload8/16/32`) against an in-range unsigned
    /// constant or another value proven zero-extended to the same width are
    /// exact at the narrow memory width.
    fn pliron_intcc_zext_cmp(&mut self, cc: &IntCC) -> bool {
        if matches!(cc, IntCC::Equal | IntCC::NotEqual) {
            return true;
        }
        self.pliron_intcc_zext_cmp_rhs(cc)
    }

    fn pliron_intcc_zext_cmp_rhs(&mut self, cc: &IntCC) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_ZEXT_CMP_ORD").map_or(true, |v| v != "0")
        });
        *ON && matches!(
            cc,
            IntCC::Equal
                | IntCC::NotEqual
                | IntCC::UnsignedLessThan
                | IntCC::UnsignedLessThanOrEqual
                | IntCC::UnsignedGreaterThan
                | IntCC::UnsignedGreaterThanOrEqual
        )
    }

    /// pliron (`PLIRON_X64_CONST_BITTEST`, default on, `=0` off): lower
    /// `(k >> CONST) & 1` to `testb $mask8` (`bit < 8`), `testl $mask32`
    /// (`8 <= bit < 32`), or `btq $bit` (`32 <= bit < 64`) instead of
    /// materializing `CONST` into a scratch GPR for register-register `bt`.
    fn pliron_const_bittest_on(&mut self, ty: Type, _sh: u64) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_CONST_BITTEST").map_or(true, |v| v != "0")
        });
        *ON && ty.is_int() && !ty.is_vector() && matches!(ty.bits(), 8 | 16 | 32 | 64)
    }

    fn pliron_const_bittest_u8(&mut self, ty: Type, sh: u64) -> Option<u8> {
        if !self.pliron_const_bittest_on(ty, sh) {
            return None;
        }
        let bits = u64::from(ty.bits());
        let bit = sh & (bits - 1);
        if bit < 8 {
            Some(1u8 << (bit as u32))
        } else {
            None
        }
    }

    fn pliron_const_bittest_u32(&mut self, ty: Type, sh: u64) -> Option<u32> {
        if !self.pliron_const_bittest_on(ty, sh) {
            return None;
        }
        let bits = u64::from(ty.bits());
        let bit = sh & (bits - 1);
        if (8..32).contains(&bit) {
            Some(1u32 << (bit as u32))
        } else {
            None
        }
    }

    /// pliron (`PLIRON_X64_CMPW_LCP`, default on, `=0` off): avoid `0x66 0x81`
    /// `cmpw $imm16` (6-cycle Intel Length-Changing Prefix frontend decoder
    /// stall when `imm16` does not fit in `simm8` `-128..=127`) by extending
    /// the `$I16` operand to `$I32` for `cmpl $imm32`.
    fn pliron_cmpw_lcp_zext(&mut self, cc: &IntCC, imm: u64) -> Option<u32> {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_CMPW_LCP").map_or(true, |v| v != "0")
        });
        if !*ON {
            return None;
        }
        let u16_val = (imm & 0xffff) as u16;
        let s16_val = u16_val as i16;
        if (-128..=127).contains(&s16_val) {
            return None;
        }
        if matches!(
            cc,
            IntCC::Equal
                | IntCC::NotEqual
                | IntCC::UnsignedLessThan
                | IntCC::UnsignedLessThanOrEqual
                | IntCC::UnsignedGreaterThan
                | IntCC::UnsignedGreaterThanOrEqual
        ) {
            Some(u32::from(u16_val))
        } else {
            None
        }
    }

    fn pliron_cmpw_lcp_sext(&mut self, cc: &IntCC, imm: u64) -> Option<u32> {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_CMPW_LCP").map_or(true, |v| v != "0")
        });
        if !*ON {
            return None;
        }
        let s16_val = ((imm & 0xffff) as u16) as i16;
        if (-128..=127).contains(&s16_val) {
            return None;
        }
        if matches!(
            cc,
            IntCC::SignedLessThan
                | IntCC::SignedLessThanOrEqual
                | IntCC::SignedGreaterThan
                | IntCC::SignedGreaterThanOrEqual
        ) {
            Some((i32::from(s16_val)) as u32)
        } else {
            None
        }
    }

    fn pliron_cmpw_lcp_zext_swapped(&mut self, cc: &IntCC, imm: u64) -> Option<u32> {
        use crate::ir::condcodes::CondCode;
        let swapped = cc.swap_args();
        self.pliron_cmpw_lcp_zext(&swapped, imm)
    }

    fn pliron_cmpw_lcp_sext_swapped(&mut self, cc: &IntCC, imm: u64) -> Option<u32> {
        use crate::ir::condcodes::CondCode;
        let swapped = cc.swap_args();
        self.pliron_cmpw_lcp_sext(&swapped, imm)
    }

    fn pliron_zero_ext_at_most(&mut self, val: Value, bits: u16) -> bool {
        let mut budget = 12;
        zero_ext_at_most(self.lower_ctx.dfg(), val, bits, &mut budget)
    }

    /// pliron (`PLIRON_X64_WIDE_SHL`, default on, `=0` off): widen `$I8`/`$I16`
    /// constant `ishl` to 32-bit `shll` to eliminate `0x66` prefixes and
    /// partial-register merge stalls when consumed by 32-bit ALU ops.
    fn pliron_wide_shl_u8(&mut self, bits: u64, amt: u64) -> Option<u8> {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("PLIRON_X64_WIDE_SHL").map_or(true, |v| v != "0")
        });
        if !*ON || (bits != 8 && bits != 16) {
            return None;
        }
        Some((amt & (bits - 1)) as u8)
    }

    // Width-tagged sinkable-load extractors. Each only fires when the `Value`
    // being sunk has a CLIF type of exactly N bits, so the resulting
    // `SinkableLoadN` carries that width in its type and can be folded into
    // an N-bit memory operand without a dynamic width check.

    fn sinkable_load_8(&mut self, val: Value) -> Option<SinkableLoad8> {
        if self.lower_ctx.dfg().value_type(val).bits() != 8 {
            return None;
        }
        self.sinkable_load_exact(val).map(SinkableLoad8)
    }

    fn sinkable_load_16(&mut self, val: Value) -> Option<SinkableLoad16> {
        if self.lower_ctx.dfg().value_type(val).bits() != 16 {
            return None;
        }
        self.sinkable_load_exact(val).map(SinkableLoad16)
    }

    fn sinkable_load_32(&mut self, val: Value) -> Option<SinkableLoad32> {
        if self.lower_ctx.dfg().value_type(val).bits() != 32 {
            return None;
        }
        self.sinkable_load_exact(val).map(SinkableLoad32)
    }

    fn sinkable_load_64(&mut self, val: Value) -> Option<SinkableLoad64> {
        if self.lower_ctx.dfg().value_type(val).bits() != 64 {
            return None;
        }
        self.sinkable_load_exact(val).map(SinkableLoad64)
    }

    fn sinkable_load_128(&mut self, val: Value) -> Option<SinkableLoad128> {
        if self.lower_ctx.dfg().value_type(val).bits() != 128 {
            return None;
        }
        self.sinkable_load_exact(val).map(SinkableLoad128)
    }

    // Conversions from width-tagged sinkable loads to sized memory operands.
    // These are safe because the width was pinned at extractor tim.e

    #[inline]
    fn sink_load_8(&mut self, load: &SinkableLoad8) -> SyntheticAmode {
        self.sink_load(&load.0)
    }
    #[inline]
    fn sink_load_16(&mut self, load: &SinkableLoad16) -> SyntheticAmode {
        self.sink_load(&load.0)
    }
    #[inline]
    fn sink_load_32(&mut self, load: &SinkableLoad32) -> SyntheticAmode {
        self.sink_load(&load.0)
    }
    #[inline]
    fn sink_load_64(&mut self, load: &SinkableLoad64) -> SyntheticAmode {
        self.sink_load(&load.0)
    }
    #[inline]
    fn sink_load_128(&mut self, load: &SinkableLoad128) -> SyntheticAmode {
        self.sink_load(&load.0)
    }

    // Direct sized-memory wrappers. Each sinks the load and then wraps the
    // resulting address at the matching width. Safe by construction.

    #[inline]
    fn sink_load_8_to_gpr_mem_8(&mut self, load: &SinkableLoad8) -> GprMem8 {
        GprMem8::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_16_to_gpr_mem_16(&mut self, load: &SinkableLoad16) -> GprMem16 {
        GprMem16::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_32_to_gpr_mem_32(&mut self, load: &SinkableLoad32) -> GprMem32 {
        GprMem32::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_64_to_gpr_mem_64(&mut self, load: &SinkableLoad64) -> GprMem64 {
        GprMem64::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }

    #[inline]
    fn sink_load_8_to_xmm_mem_8(&mut self, load: &SinkableLoad8) -> XmmMem8 {
        XmmMem8::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_16_to_xmm_mem_16(&mut self, load: &SinkableLoad16) -> XmmMem16 {
        XmmMem16::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_32_to_xmm_mem_32(&mut self, load: &SinkableLoad32) -> XmmMem32 {
        XmmMem32::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_64_to_xmm_mem_64(&mut self, load: &SinkableLoad64) -> XmmMem64 {
        XmmMem64::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }
    #[inline]
    fn sink_load_128_to_xmm_mem_128(&mut self, load: &SinkableLoad128) -> XmmMem128 {
        XmmMem128::unwrap_new(RegMem::mem(self.sink_load(&load.0)))
    }

    fn sink_load(&mut self, load: &SinkableLoad) -> SyntheticAmode {
        self.lower_ctx.sink_inst(load.inst);
        if pliron_x64_sink_amode() {
            let flags = self
                .lower_ctx
                .memflags(load.addr_input.insn)
                .expect("Instruction with amode should have memflags");
            let addr_val = self
                .lower_ctx
                .input_as_value(load.addr_input.insn, load.addr_input.input);
            return generated_code::constructor_to_amode(
                self,
                flags.into(),
                addr_val,
                Offset32::new(load.offset),
            );
        }
        let addr = lower_to_amode(self.lower_ctx, load.addr_input, load.offset);
        SyntheticAmode::Real(addr)
    }

    #[inline]
    fn ext_mode(&mut self, from_bits: u16, to_bits: u16) -> ExtMode {
        ExtMode::new(from_bits, to_bits).unwrap()
    }

    fn emit(&mut self, inst: &MInst) -> Unit {
        self.lower_ctx.emit(inst.clone());
    }

    #[inline]
    fn sse_insertps_lane_imm(&mut self, lane: u8) -> u8 {
        // Insert 32-bits from replacement (at index 00, bits 7:8) to vector (lane
        // shifted into bits 5:6).
        0b00_00_00_00 | lane << 4
    }

    #[inline]
    fn synthetic_amode_to_reg_mem(&mut self, addr: &SyntheticAmode) -> RegMem {
        RegMem::mem(addr.clone())
    }

    #[inline]
    fn amode_to_synthetic_amode(&mut self, amode: &Amode) -> SyntheticAmode {
        amode.clone().into()
    }

    #[inline]
    fn synthetic_amode_slot(&mut self, offset: i32) -> SyntheticAmode {
        SyntheticAmode::SlotOffset { simm32: offset }
    }

    #[inline]
    fn const_to_synthetic_amode(&mut self, c: VCodeConstant) -> SyntheticAmode {
        SyntheticAmode::ConstantOffset(c)
    }

    /// Wrap a `VCodeConstant` that holds a 128-bit value as an `XmmMem128`
    /// operand. The caller is responsible for ensuring the pool entry is
    /// actually 128 bits wide (e.g. via `emit_u128_le_const`). There is
    /// intentionally no auto-conversion `VCodeConstant -> XmmMem128`
    /// because `VCodeConstant` doesn't carry width.
    #[inline]
    fn const_to_xmm_mem_128(&mut self, c: VCodeConstant) -> XmmMem128 {
        XmmMem128::unwrap_new(RegMem::mem(SyntheticAmode::ConstantOffset(c)))
    }

    /// Wrap a `SyntheticAmode` as a 128-bit XMM memory operand. Pins the
    /// width at the call site; no auto-conversion is provided.
    #[inline]
    fn synthetic_amode_to_xmm_mem_128(&mut self, amode: &SyntheticAmode) -> XmmMem128 {
        XmmMem128::unwrap_new(RegMem::mem(amode.clone()))
    }

    // PLIRON: 256/512-bit xmm-or-mem operand helpers for the wide-vector
    // lowering rules — keeps wide operand widths type-checked end to end.
    #[inline]
    fn xmm_to_xmm_mem_256(&mut self, xmm: Xmm) -> XmmMem256 {
        XmmMem256::from(xmm)
    }

    #[inline]
    fn xmm_to_xmm_mem_512(&mut self, xmm: Xmm) -> XmmMem512 {
        XmmMem512::from(xmm)
    }

    #[inline]
    fn synthetic_amode_to_xmm_mem_256(&mut self, amode: &SyntheticAmode) -> XmmMem256 {
        XmmMem256::unwrap_new(RegMem::mem(amode.clone()))
    }

    #[inline]
    fn synthetic_amode_to_xmm_mem_512(&mut self, amode: &SyntheticAmode) -> XmmMem512 {
        XmmMem512::unwrap_new(RegMem::mem(amode.clone()))
    }

    #[inline]
    fn put_in_xmm_mem_256(&mut self, val: Value) -> XmmMem256 {
        let ty = self.lower_ctx.dfg().value_type(val);
        assert_eq!(
            ty.bits(),
            256,
            "put_in_xmm_mem_256: expected a 256-bit value, got value of type {ty}"
        );
        // Skip `put_in_xmm_mem`'s u128 const-pool path: the constant-pool
        // materializes only 16 bytes, which would truncate a folded 256-bit
        // operand. `put_in_reg_mem`'s own const paths only fire for scalar
        // `iconst` types, so a vector-typed `Value` always lands in a reg or
        // a sinkable load here.
        debug_assert!(
            self.lower_ctx
                .get_value_as_source_or_const(val)
                .constant
                .is_none(),
            "put_in_xmm_mem_256: cannot materialize a >128-bit constant"
        );
        XmmMem256::unwrap_new(self.put_in_reg_mem(val))
    }

    #[inline]
    fn put_in_xmm_mem_512(&mut self, val: Value) -> XmmMem512 {
        let ty = self.lower_ctx.dfg().value_type(val);
        assert_eq!(
            ty.bits(),
            512,
            "put_in_xmm_mem_512: expected a 512-bit value, got value of type {ty}"
        );
        debug_assert!(
            self.lower_ctx
                .get_value_as_source_or_const(val)
                .constant
                .is_none(),
            "put_in_xmm_mem_512: cannot materialize a >128-bit constant"
        );
        XmmMem512::unwrap_new(self.put_in_reg_mem(val))
    }

    /// PLIRON: constant-pool amode holding `fill` replicated across each
    /// lane of `ty` (wide types only — the u128 pool emit can't express
    /// >128-bit constants). `hi`/`lo` give the lane's top byte vs the rest.
    fn wide_lane_mask_amode(&mut self, ty: Type, hi: u8, lo: u8) -> SyntheticAmode {
        let lane_bytes = (ty.lane_bits() / 8) as usize;
        let mut bytes = vec![lo; (ty.bits() / 8) as usize];
        for lane in bytes.chunks_mut(lane_bytes) {
            lane[lane_bytes - 1] = hi;
        }
        let c = self
            .lower_ctx
            .use_constant(VCodeConstantData::Generated(ConstantData::from(&bytes[..])));
        SyntheticAmode::ConstantOffset(c)
    }

    #[inline]
    fn wide_sign_mask_amode(&mut self, ty: Type) -> SyntheticAmode {
        self.wide_lane_mask_amode(ty, 0x80, 0x00)
    }

    #[inline]
    fn wide_abs_mask_amode(&mut self, ty: Type) -> SyntheticAmode {
        self.wide_lane_mask_amode(ty, 0x7f, 0xff)
    }

    #[inline]
    fn wide_ones_amode(&mut self, ty: Type) -> SyntheticAmode {
        self.wide_lane_mask_amode(ty, 0xff, 0xff)
    }

    /// PLIRON: the low 128 bits of a wide `Value` as an `XmmMem128` operand.
    /// For a register the xmm is the low half of the ymm/zmm; for a sinkable
    /// load it is the same address (little-endian low half).
    fn put_low128_in_xmm_mem(&mut self, val: Value) -> XmmMem128 {
        assert!(self.lower_ctx.dfg().value_type(val).bits() >= 256);
        if let Some(load) = self.sinkable_load(val) {
            return XmmMem128::unwrap_new(RegMem::mem(self.sink_load(&load)));
        }
        XmmMem128::unwrap_new(RegMem::reg(self.put_in_reg(val)))
    }

    fn xmm_mem_256_to_xmm_mem(&mut self, x: &XmmMem256) -> XmmMem {
        XmmMem::unwrap_new(x.clone().into())
    }

    #[inline]
    fn xmm_mem_512_to_xmm_mem(&mut self, x: &XmmMem512) -> XmmMem {
        XmmMem::unwrap_new(x.clone().into())
    }

    #[inline]
    fn writable_xmm_to_xmm_mem_256(&mut self, r: WritableXmm) -> XmmMem256 {
        XmmMem256::from(r.to_reg())
    }

    #[inline]
    fn writable_xmm_to_xmm_mem_512(&mut self, r: WritableXmm) -> XmmMem512 {
        XmmMem512::from(r.to_reg())
    }

    /// Wrap a `SyntheticAmode` as a 64-bit XMM memory operand.
    #[inline]
    fn synthetic_amode_to_xmm_mem_64(&mut self, amode: &SyntheticAmode) -> XmmMem64 {
        XmmMem64::unwrap_new(RegMem::mem(amode.clone()))
    }

    /// Wrap a `SyntheticAmode` as a 32-bit XMM memory operand.
    #[inline]
    fn synthetic_amode_to_xmm_mem_32(&mut self, amode: &SyntheticAmode) -> XmmMem32 {
        XmmMem32::unwrap_new(RegMem::mem(amode.clone()))
    }

    /// Unchecked narrowing from an un-sized `GprMem` to a sized
    /// `GprMem{N}`. Used only by `x64_movzx` / `x64_movsx`, whose
    /// per-ExtMode rules statically pin the source width.
    #[inline]
    fn gpr_mem_as_gpr_mem_8(&mut self, gm: &GprMem) -> GprMem8 {
        GprMem8::unwrap_new(gm.clone().into())
    }
    #[inline]
    fn gpr_mem_as_gpr_mem_16(&mut self, gm: &GprMem) -> GprMem16 {
        GprMem16::unwrap_new(gm.clone().into())
    }
    #[inline]
    fn gpr_mem_as_gpr_mem_32(&mut self, gm: &GprMem) -> GprMem32 {
        GprMem32::unwrap_new(gm.clone().into())
    }
    #[inline]
    fn gpr_mem_as_gpr_mem_64(&mut self, gm: &GprMem) -> GprMem64 {
        GprMem64::unwrap_new(gm.clone().into())
    }

    /// Unchecked narrowing from an un-sized `XmmMem` / `XmmMemAligned`
    /// to a sized variant. Used at fixed-width call sites (e.g. vector
    /// shift helpers `x64_psllw` etc.) where the width is implied by
    /// the opcode rather than a Cranelift `Type`.
    #[inline]
    fn xmm_mem_as_xmm_mem_32(&mut self, xm: &XmmMem) -> XmmMem32 {
        XmmMem32::unwrap_new(xm.clone().into())
    }
    #[inline]
    fn xmm_mem_as_xmm_mem_64(&mut self, xm: &XmmMem) -> XmmMem64 {
        XmmMem64::unwrap_new(xm.clone().into())
    }
    #[inline]
    fn xmm_mem_as_xmm_mem_128(&mut self, xm: &XmmMem) -> XmmMem128 {
        XmmMem128::unwrap_new(xm.clone().into())
    }
    #[inline]
    fn xmm_mem_aligned_as_xmm_mem_aligned_32(&mut self, xm: &XmmMemAligned) -> XmmMemAligned32 {
        XmmMemAligned32::unwrap_new(xm.clone().into())
    }
    #[inline]
    fn xmm_mem_aligned_as_xmm_mem_aligned_64(&mut self, xm: &XmmMemAligned) -> XmmMemAligned64 {
        XmmMemAligned64::unwrap_new(xm.clone().into())
    }
    #[inline]
    fn xmm_mem_aligned_as_xmm_mem_aligned_128(&mut self, xm: &XmmMemAligned) -> XmmMemAligned128 {
        XmmMemAligned128::unwrap_new(xm.clone().into())
    }

    fn gpr_mem_8_for_ty(&mut self, ty: Type, gm: &GprMem) -> GprMem8 {
        assert_eq!(
            ty.bits(),
            8,
            "gpr_mem_8_for_ty: expected an 8-bit Type, got {ty}",
        );
        GprMem8::unwrap_new(gm.clone().into())
    }
    fn gpr_mem_16_for_ty(&mut self, ty: Type, gm: &GprMem) -> GprMem16 {
        assert_eq!(
            ty.bits(),
            16,
            "gpr_mem_16_for_ty: expected a 16-bit Type, got {ty}",
        );
        GprMem16::unwrap_new(gm.clone().into())
    }
    fn gpr_mem_32_for_ty(&mut self, ty: Type, gm: &GprMem) -> GprMem32 {
        assert_eq!(
            ty.bits(),
            32,
            "gpr_mem_32_for_ty: expected a 32-bit Type, got {ty}",
        );
        GprMem32::unwrap_new(gm.clone().into())
    }
    fn gpr_mem_64_for_ty(&mut self, ty: Type, gm: &GprMem) -> GprMem64 {
        assert_eq!(
            ty.bits(),
            64,
            "gpr_mem_64_for_ty: expected a 64-bit Type, got {ty}",
        );
        GprMem64::unwrap_new(gm.clone().into())
    }
    fn gpr_mem_as_gpr_mem_32_or_widened_in_reg(&mut self, ty: Type, gm: &GprMem) -> GprMem32 {
        let safe = match gm.clone().to_reg_mem() {
            _ if ty.bits() == 32 => true,
            RegMem::Reg { .. } => true,
            RegMem::Mem {
                addr: SyntheticAmode::ConstantOffset(_),
            } => true,
            RegMem::Mem { .. } => false,
        };
        assert!(
            safe,
            "gpr_mem_as_gpr_mem_32_or_widened_in_reg: cannot widen a {ty} memory operand"
        );
        GprMem32::unwrap_new(gm.clone().into())
    }
    fn xmm_mem_32_for_ty(&mut self, ty: Type, xm: &XmmMem) -> XmmMem32 {
        assert_eq!(
            ty.bits(),
            32,
            "xmm_mem_32_for_ty: expected a 32-bit Type, got {ty}",
        );
        XmmMem32::unwrap_new(xm.clone().into())
    }
    fn xmm_mem_64_for_ty(&mut self, ty: Type, xm: &XmmMem) -> XmmMem64 {
        assert_eq!(
            ty.bits(),
            64,
            "xmm_mem_64_for_ty: expected a 64-bit Type, got {ty}",
        );
        XmmMem64::unwrap_new(xm.clone().into())
    }
    fn xmm_mem_128_for_ty(&mut self, ty: Type, xm: &XmmMem) -> XmmMem128 {
        assert_eq!(
            ty.bits(),
            128,
            "xmm_mem_128_for_ty: expected a 128-bit Type, got {ty}",
        );
        XmmMem128::unwrap_new(xm.clone().into())
    }
    fn xmm_mem_aligned_128_for_ty(&mut self, ty: Type, xm: &XmmMemAligned) -> XmmMemAligned128 {
        assert_eq!(
            ty.bits(),
            128,
            "xmm_mem_aligned_128_for_ty: expected a 128-bit Type, got {ty}",
        );
        XmmMemAligned128::unwrap_new(xm.clone().into())
    }

    #[inline]
    fn writable_gpr_to_reg(&mut self, r: WritableGpr) -> WritableReg {
        r.to_writable_reg()
    }

    #[inline]
    fn writable_xmm_to_reg(&mut self, r: WritableXmm) -> WritableReg {
        r.to_writable_reg()
    }

    #[inline]
    fn synthetic_amode_to_gpr_mem_8(&mut self, amode: &SyntheticAmode) -> GprMem8 {
        GprMem8::unwrap_new(RegMem::mem(amode.clone()))
    }
    #[inline]
    fn synthetic_amode_to_gpr_mem_16(&mut self, amode: &SyntheticAmode) -> GprMem16 {
        GprMem16::unwrap_new(RegMem::mem(amode.clone()))
    }
    #[inline]
    fn synthetic_amode_to_gpr_mem_32(&mut self, amode: &SyntheticAmode) -> GprMem32 {
        GprMem32::unwrap_new(RegMem::mem(amode.clone()))
    }
    #[inline]
    fn synthetic_amode_to_gpr_mem_64(&mut self, amode: &SyntheticAmode) -> GprMem64 {
        GprMem64::unwrap_new(RegMem::mem(amode.clone()))
    }
    #[inline]
    fn synthetic_amode_to_xmm_mem_8(&mut self, amode: &SyntheticAmode) -> XmmMem8 {
        XmmMem8::unwrap_new(RegMem::mem(amode.clone()))
    }
    #[inline]
    fn synthetic_amode_to_xmm_mem_16(&mut self, amode: &SyntheticAmode) -> XmmMem16 {
        XmmMem16::unwrap_new(RegMem::mem(amode.clone()))
    }

    #[inline]
    fn reg_to_gpr_mem_8(&mut self, r: Reg) -> GprMem8 {
        GprMem8::unwrap_new(RegMem::reg(r))
    }
    #[inline]
    fn reg_to_gpr_mem_16(&mut self, r: Reg) -> GprMem16 {
        GprMem16::unwrap_new(RegMem::reg(r))
    }
    #[inline]
    fn reg_to_gpr_mem_32(&mut self, r: Reg) -> GprMem32 {
        GprMem32::unwrap_new(RegMem::reg(r))
    }
    #[inline]
    fn reg_to_gpr_mem_64(&mut self, r: Reg) -> GprMem64 {
        GprMem64::unwrap_new(RegMem::reg(r))
    }

    #[inline]
    fn writable_gpr_to_gpr_mem_8(&mut self, r: WritableGpr) -> GprMem8 {
        GprMem8::unwrap_new(RegMem::reg(r.to_reg().to_reg()))
    }
    #[inline]
    fn writable_gpr_to_gpr_mem_16(&mut self, r: WritableGpr) -> GprMem16 {
        GprMem16::unwrap_new(RegMem::reg(r.to_reg().to_reg()))
    }
    #[inline]
    fn writable_gpr_to_gpr_mem_32(&mut self, r: WritableGpr) -> GprMem32 {
        GprMem32::unwrap_new(RegMem::reg(r.to_reg().to_reg()))
    }
    #[inline]
    fn writable_gpr_to_gpr_mem_64(&mut self, r: WritableGpr) -> GprMem64 {
        GprMem64::unwrap_new(RegMem::reg(r.to_reg().to_reg()))
    }
    #[inline]
    fn writable_xmm_to_xmm_mem_128(&mut self, r: WritableXmm) -> XmmMem128 {
        XmmMem128::unwrap_new(RegMem::reg(r.to_reg().to_reg()))
    }
    #[inline]
    fn writable_xmm_to_xmm_mem_aligned_128(&mut self, r: WritableXmm) -> XmmMemAligned128 {
        XmmMemAligned128::unwrap_new(RegMem::reg(r.to_reg().to_reg()))
    }

    #[inline]
    fn xmm_mem_32_to_xmm_mem_aligned_32(&mut self, x: &XmmMem32) -> XmmMemAligned32 {
        match XmmMemAligned32::new(x.clone().into()) {
            Some(a) => a,
            None => match x.clone().into() {
                RegMem::Mem { addr } => self.load_xmm_unaligned(addr).into(),
                _ => unreachable!(),
            },
        }
    }
    #[inline]
    fn xmm_mem_64_to_xmm_mem_aligned_64(&mut self, x: &XmmMem64) -> XmmMemAligned64 {
        match XmmMemAligned64::new(x.clone().into()) {
            Some(a) => a,
            None => match x.clone().into() {
                RegMem::Mem { addr } => self.load_xmm_unaligned(addr).into(),
                _ => unreachable!(),
            },
        }
    }
    #[inline]
    fn xmm_mem_128_to_xmm_mem_aligned_128(&mut self, x: &XmmMem128) -> XmmMemAligned128 {
        match XmmMemAligned128::new(x.clone().into()) {
            Some(a) => a,
            None => match x.clone().into() {
                RegMem::Mem { addr } => self.load_xmm_unaligned(addr).into(),
                _ => unreachable!(),
            },
        }
    }

    fn ishl_i8x16_mask_for_const(&mut self, amt: u32) -> SyntheticAmode {
        // When the shift amount is known, we can statically (i.e. at compile
        // time) determine the mask to use and only emit that.
        debug_assert!(amt < 8);
        let mask_offset = amt as usize * 16;
        let mask_constant = self.lower_ctx.use_constant(VCodeConstantData::WellKnown(
            &I8X16_ISHL_MASKS[mask_offset..mask_offset + 16],
        ));
        SyntheticAmode::ConstantOffset(mask_constant)
    }

    fn ishl_i8x16_mask_table(&mut self) -> SyntheticAmode {
        let mask_table = self
            .lower_ctx
            .use_constant(VCodeConstantData::WellKnown(&I8X16_ISHL_MASKS));
        SyntheticAmode::ConstantOffset(mask_table)
    }

    fn pliron_x64_vpbroadcast_const_on(&mut self) -> bool {
        pliron_x64_vpbroadcast_const_on()
    }

    fn pliron_x64_vpandn_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PLIRON_X64_VPANDN").is_none_or(|v| v != "0"))
    }

    fn pliron_vec_xor_all_ones(&mut self, val: Value) -> Option<Value> {
        let dfg = self.lower_ctx.dfg();
        let val = dfg.resolve_aliases(val);
        let inst = dfg.value_def(val).inst()?;
        let crate::ir::InstructionData::Binary { opcode: Opcode::Bxor, args } = dfg.insts[inst] else {
            return None;
        };
        let is_all_ones = |mut v: Value| -> bool {
            for _ in 0..4 {
                v = dfg.resolve_aliases(v);
                let Some(i) = dfg.value_def(v).inst() else {
                    return false;
                };
                match dfg.insts[i] {
                    crate::ir::InstructionData::Unary { opcode: Opcode::Splat, arg } => {
                        let arg = dfg.resolve_aliases(arg);
                        let Some(ci) = dfg.value_def(arg).inst() else {
                            return false;
                        };
                        let crate::ir::InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } = dfg.insts[ci] else {
                            return false;
                        };
                        let bits = dfg.value_type(arg).bits();
                        let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                        return (imm.bits() as u64 & mask) == mask;
                    }
                    crate::ir::InstructionData::LoadNoOffset { opcode: Opcode::Bitcast, arg, .. } => {
                        v = arg;
                    }
                    crate::ir::InstructionData::UnaryConst { opcode: Opcode::Vconst, constant_handle } => {
                        return dfg.constants.get(constant_handle).as_slice().iter().all(|&b| b == 0xff);
                    }
                    _ => return false,
                }
            }
            false
        };
        if is_all_ones(args[1]) {
            Some(args[0])
        } else if is_all_ones(args[0]) {
            Some(args[1])
        } else {
            None
        }
    }

    fn pliron_x64_const_byte_amode(&mut self, k: u64) -> SyntheticAmode {
        let c = self
            .lower_ctx
            .use_constant(VCodeConstantData::Generated(ConstantData::from(&[k as u8][..])));
        SyntheticAmode::ConstantOffset(c)
    }

    fn ushr_i8x16_mask_for_const(&mut self, amt: u32) -> SyntheticAmode {
        // When the shift amount is known, we can statically (i.e. at compile
        // time) determine the mask to use and only emit that.
        debug_assert!(amt < 8);
        let mask_offset = amt as usize * 16;
        let mask_constant = self.lower_ctx.use_constant(VCodeConstantData::WellKnown(
            &I8X16_USHR_MASKS[mask_offset..mask_offset + 16],
        ));
        SyntheticAmode::ConstantOffset(mask_constant)
    }

    fn ushr_i8x16_mask_table(&mut self) -> SyntheticAmode {
        let mask_table = self
            .lower_ctx
            .use_constant(VCodeConstantData::WellKnown(&I8X16_USHR_MASKS));
        SyntheticAmode::ConstantOffset(mask_table)
    }

    #[inline]
    fn writable_reg_to_xmm(&mut self, r: WritableReg) -> WritableXmm {
        Writable::from_reg(Xmm::unwrap_new(r.to_reg()))
    }

    #[inline]
    fn writable_xmm_to_xmm(&mut self, r: WritableXmm) -> Xmm {
        r.to_reg()
    }

    #[inline]
    fn writable_gpr_to_gpr(&mut self, r: WritableGpr) -> Gpr {
        r.to_reg()
    }

    #[inline]
    fn gpr_to_reg(&mut self, r: Gpr) -> Reg {
        r.into()
    }

    #[inline]
    fn xmm_to_reg(&mut self, r: Xmm) -> Reg {
        r.into()
    }

    #[inline]
    fn xmm_to_xmm_mem_imm(&mut self, r: Xmm) -> XmmMemImm {
        r.into()
    }

    #[inline]
    fn xmm_mem_to_xmm_mem_imm(&mut self, r: &XmmMem) -> XmmMemImm {
        XmmMemImm::unwrap_new(r.clone().to_reg_mem().into())
    }

    #[inline]
    fn temp_writable_gpr(&mut self) -> WritableGpr {
        self.lower_ctx.temp_writable_gpr()
    }

    #[inline]
    fn temp_writable_xmm(&mut self) -> WritableXmm {
        self.lower_ctx.temp_writable_xmm()
    }

    #[inline]
    fn reg_to_reg_mem_imm(&mut self, reg: Reg) -> RegMemImm {
        RegMemImm::Reg { reg }
    }

    #[inline]
    fn reg_mem_to_xmm_mem(&mut self, rm: &RegMem) -> XmmMem {
        XmmMem::unwrap_new(rm.clone())
    }

    #[inline]
    fn gpr_mem_imm_new(&mut self, rmi: &RegMemImm) -> GprMemImm {
        GprMemImm::unwrap_new(rmi.clone())
    }

    #[inline]
    fn xmm_mem_imm_new(&mut self, rmi: &RegMemImm) -> XmmMemImm {
        XmmMemImm::unwrap_new(rmi.clone())
    }

    #[inline]
    fn xmm_to_xmm_mem(&mut self, r: Xmm) -> XmmMem {
        r.into()
    }

    #[inline]
    fn xmm_mem_to_reg_mem(&mut self, xm: &XmmMem) -> RegMem {
        xm.clone().into()
    }

    #[inline]
    fn gpr_mem_to_reg_mem(&mut self, gm: &GprMem) -> RegMem {
        gm.clone().into()
    }

    #[inline]
    fn xmm_new(&mut self, r: Reg) -> Xmm {
        Xmm::unwrap_new(r)
    }

    #[inline]
    fn gpr_new(&mut self, r: Reg) -> Gpr {
        Gpr::unwrap_new(r)
    }

    #[inline]
    fn reg_mem_to_gpr_mem(&mut self, rm: &RegMem) -> GprMem {
        GprMem::unwrap_new(rm.clone())
    }

    #[inline]
    fn reg_to_gpr_mem(&mut self, r: Reg) -> GprMem {
        GprMem::unwrap_new(RegMem::reg(r))
    }

    #[inline]
    fn gpr_to_gpr_mem(&mut self, gpr: Gpr) -> GprMem {
        GprMem::from(gpr)
    }

    #[inline]
    fn gpr_to_gpr_mem_imm(&mut self, gpr: Gpr) -> GprMemImm {
        GprMemImm::from(gpr)
    }

    // ---- Sized operand conversions ----
    //
    // For each sized newtype `{Gpr,Xmm}Mem{Imm,Aligned,AlignedImm}{N}`, we
    // generate a small fixed set of helpers:
    //
    //   * `put_in_..._N(Value)` converts a CLIF `Value` to the sized
    //     operand. It **release-asserts** (not `debug_assert!`) that the
    //     value's CLIF type is N bits wide, so a width mismatch at lowering
    //     time becomes a hard failure instead of silently emitting a wider
    //     load than intended.
    //   * `{gpr,xmm}_to_..._N({Gpr,Xmm})` wraps a typed register into the
    //     sized operand unconditionally -- `Gpr`/`Xmm` carry no width; the
    //     consumer's instruction determines it.
    //   * `..._N_to_...` downcasts a sized operand back to its un-sized
    //     form. These are transition bridges into still-un-sized helpers
    //     (mostly auto-generated assembler constructors); they should
    //     go away as the refactor proceeds.
    //
    // A `{gpr,xmm}_mem_imm_N_imm(u32)` typed-immediate constructor is also
    // provided so call sites can build `GprMemImm{N}` without having to
    // pierce the sized wrapper via `RegMemImm.Imm`.

    sized_gpr_mem_helpers!(
        8,
        GprMem8,
        GprMemImm8,
        put_in_gpr_mem_8,
        put_in_gpr_mem_imm_8,
        gpr_to_gpr_mem_8,
        gpr_to_gpr_mem_imm_8,
        gpr_mem_imm_8_imm,
        gpr_mem_8_to_gpr_mem,
        gpr_mem_imm_8_to_gpr_mem_imm
    );
    sized_gpr_mem_helpers!(
        16,
        GprMem16,
        GprMemImm16,
        put_in_gpr_mem_16,
        put_in_gpr_mem_imm_16,
        gpr_to_gpr_mem_16,
        gpr_to_gpr_mem_imm_16,
        gpr_mem_imm_16_imm,
        gpr_mem_16_to_gpr_mem,
        gpr_mem_imm_16_to_gpr_mem_imm
    );
    sized_gpr_mem_helpers!(
        32,
        GprMem32,
        GprMemImm32,
        put_in_gpr_mem_32,
        put_in_gpr_mem_imm_32,
        gpr_to_gpr_mem_32,
        gpr_to_gpr_mem_imm_32,
        gpr_mem_imm_32_imm,
        gpr_mem_32_to_gpr_mem,
        gpr_mem_imm_32_to_gpr_mem_imm
    );
    sized_gpr_mem_helpers!(
        64,
        GprMem64,
        GprMemImm64,
        put_in_gpr_mem_64,
        put_in_gpr_mem_imm_64,
        gpr_to_gpr_mem_64,
        gpr_to_gpr_mem_imm_64,
        gpr_mem_imm_64_imm,
        gpr_mem_64_to_gpr_mem,
        gpr_mem_imm_64_to_gpr_mem_imm
    );

    sized_xmm_mem_helpers!(
        8,
        XmmMem8,
        XmmMemAligned8,
        XmmMemImm8,
        XmmMemAlignedImm8,
        put_in_xmm_mem_8,
        put_in_xmm_mem_aligned_8,
        put_in_xmm_mem_imm_8,
        put_in_xmm_mem_aligned_imm_8,
        xmm_to_xmm_mem_8,
        xmm_to_xmm_mem_aligned_8,
        xmm_to_xmm_mem_imm_8,
        xmm_to_xmm_mem_aligned_imm_8,
        xmm_mem_imm_8_imm,
        xmm_mem_8_to_xmm_mem,
        xmm_mem_aligned_8_to_xmm_mem_aligned,
        xmm_mem_imm_8_to_xmm_mem_imm,
        xmm_mem_aligned_imm_8_to_xmm_mem_aligned_imm
    );
    sized_xmm_mem_helpers!(
        16,
        XmmMem16,
        XmmMemAligned16,
        XmmMemImm16,
        XmmMemAlignedImm16,
        put_in_xmm_mem_16,
        put_in_xmm_mem_aligned_16,
        put_in_xmm_mem_imm_16,
        put_in_xmm_mem_aligned_imm_16,
        xmm_to_xmm_mem_16,
        xmm_to_xmm_mem_aligned_16,
        xmm_to_xmm_mem_imm_16,
        xmm_to_xmm_mem_aligned_imm_16,
        xmm_mem_imm_16_imm,
        xmm_mem_16_to_xmm_mem,
        xmm_mem_aligned_16_to_xmm_mem_aligned,
        xmm_mem_imm_16_to_xmm_mem_imm,
        xmm_mem_aligned_imm_16_to_xmm_mem_aligned_imm
    );
    sized_xmm_mem_helpers!(
        32,
        XmmMem32,
        XmmMemAligned32,
        XmmMemImm32,
        XmmMemAlignedImm32,
        put_in_xmm_mem_32,
        put_in_xmm_mem_aligned_32,
        put_in_xmm_mem_imm_32,
        put_in_xmm_mem_aligned_imm_32,
        xmm_to_xmm_mem_32,
        xmm_to_xmm_mem_aligned_32,
        xmm_to_xmm_mem_imm_32,
        xmm_to_xmm_mem_aligned_imm_32,
        xmm_mem_imm_32_imm,
        xmm_mem_32_to_xmm_mem,
        xmm_mem_aligned_32_to_xmm_mem_aligned,
        xmm_mem_imm_32_to_xmm_mem_imm,
        xmm_mem_aligned_imm_32_to_xmm_mem_aligned_imm
    );
    sized_xmm_mem_helpers!(
        64,
        XmmMem64,
        XmmMemAligned64,
        XmmMemImm64,
        XmmMemAlignedImm64,
        put_in_xmm_mem_64,
        put_in_xmm_mem_aligned_64,
        put_in_xmm_mem_imm_64,
        put_in_xmm_mem_aligned_imm_64,
        xmm_to_xmm_mem_64,
        xmm_to_xmm_mem_aligned_64,
        xmm_to_xmm_mem_imm_64,
        xmm_to_xmm_mem_aligned_imm_64,
        xmm_mem_imm_64_imm,
        xmm_mem_64_to_xmm_mem,
        xmm_mem_aligned_64_to_xmm_mem_aligned,
        xmm_mem_imm_64_to_xmm_mem_imm,
        xmm_mem_aligned_imm_64_to_xmm_mem_aligned_imm
    );
    sized_xmm_mem_helpers!(
        128,
        XmmMem128,
        XmmMemAligned128,
        XmmMemImm128,
        XmmMemAlignedImm128,
        put_in_xmm_mem_128,
        put_in_xmm_mem_aligned_128,
        put_in_xmm_mem_imm_128,
        put_in_xmm_mem_aligned_imm_128,
        xmm_to_xmm_mem_128,
        xmm_to_xmm_mem_aligned_128,
        xmm_to_xmm_mem_imm_128,
        xmm_to_xmm_mem_aligned_imm_128,
        xmm_mem_imm_128_imm,
        xmm_mem_128_to_xmm_mem,
        xmm_mem_aligned_128_to_xmm_mem_aligned,
        xmm_mem_imm_128_to_xmm_mem_imm,
        xmm_mem_aligned_imm_128_to_xmm_mem_aligned_imm
    );

    #[inline]
    fn wide_lane_chunk(&mut self, lane: u8) -> u8 {
        lane / 4
    }

    fn wide_lane_sub(&mut self, lane: u8) -> u8 {
        lane % 4
    }

    /// PLIRON: like `wide_lane_chunk`/`wide_lane_sub` but parameterized by
    /// lane width: the 128-bit chunk index containing `lane`, and the
    /// sub-index within it.
    #[inline]
    fn wide_lane_chunk128(&mut self, ty: Type, lane: u8) -> u8 {
        lane / (16 / (ty.lane_bits() / 8) as u8)
    }

    fn wide_lane_sub128(&mut self, ty: Type, lane: u8) -> u8 {
        lane % (16 / (ty.lane_bits() / 8) as u8)
    }

    /// PLIRON: whether `lane` lies in the low 128-bit chunk of `ty`.
    /// `pextr*` store fusion may use that lane number directly; lanes in
    /// higher chunks need an explicit wide-chunk extract first.
    fn lane_in_low128(&mut self, ty: Type, lane: u8) -> bool {
        lane < 16 / (ty.lane_bits() / 8) as u8
    }

    fn type_register_class(&mut self, ty: Type) -> Option<RegisterClass> {
        if is_int_or_ref_ty(ty) || ty == I128 {
            Some(RegisterClass::Gpr {
                single_register: ty != I128,
            })
        } else if ty.is_float() || (ty.is_vector() && ty.bits() <= 512) {
            Some(RegisterClass::Xmm)
        } else {
            None
        }
    }

    #[inline]
    fn ty_int_bool_or_ref(&mut self, ty: Type) -> Option<()> {
        match ty {
            types::I8 | types::I16 | types::I32 | types::I64 => Some(()),
            _ => None,
        }
    }

    #[inline]
    fn intcc_to_cc(&mut self, intcc: &IntCC) -> CC {
        CC::from_intcc(*intcc)
    }

    #[inline]
    fn cc_invert(&mut self, cc: &CC) -> CC {
        cc.invert()
    }

    #[inline]
    fn cc_nz_or_z(&mut self, cc: &CC) -> Option<CC> {
        match cc {
            CC::Z => Some(*cc),
            CC::NZ => Some(*cc),
            _ => None,
        }
    }

    #[inline]
    fn sum_extend_fits_in_32_bits(
        &mut self,
        extend_from_ty: Type,
        constant_value: Imm64,
        offset: Offset32,
    ) -> Option<u32> {
        let offset: i64 = offset.into();
        let constant_value: u64 = constant_value.bits() as u64;
        // If necessary, zero extend `constant_value` up to 64 bits.
        let shift = 64 - extend_from_ty.bits();
        let zero_extended_constant_value = (constant_value << shift) >> shift;
        // Sum up the two operands.
        let sum = offset.wrapping_add(zero_extended_constant_value as i64);
        // Check that the sum will fit in 32-bits.
        if sum == ((sum << 32) >> 32) {
            Some(sum as u32)
        } else {
            None
        }
    }

    #[inline]
    fn amode_try_offset(&mut self, addr: &SyntheticAmode, offset: i32) -> Option<SyntheticAmode> {
        addr.offset(offset)
    }

    #[inline]
    fn zero_offset(&mut self) -> Offset32 {
        Offset32::new(0)
    }

    #[inline]
    fn preg_rbp(&mut self) -> PReg {
        regs::rbp().to_real_reg().unwrap().into()
    }

    #[inline]
    fn preg_rsp(&mut self) -> PReg {
        regs::rsp().to_real_reg().unwrap().into()
    }

    #[inline]
    fn preg_pinned(&mut self) -> PReg {
        regs::pinned_reg().to_real_reg().unwrap().into()
    }

    fn libcall_1(&mut self, libcall: &LibCall, a: Reg) -> Reg {
        let outputs = emit_vm_call(
            self.lower_ctx,
            &self.backend.flags,
            &self.backend.triple,
            *libcall,
            &[ValueRegs::one(a)],
        )
        .expect("Failed to emit LibCall");

        debug_assert_eq!(outputs.len(), 1);

        outputs[0].only_reg().unwrap()
    }

    fn libcall_2(&mut self, libcall: &LibCall, a: Reg, b: Reg) -> Reg {
        let outputs = emit_vm_call(
            self.lower_ctx,
            &self.backend.flags,
            &self.backend.triple,
            *libcall,
            &[ValueRegs::one(a), ValueRegs::one(b)],
        )
        .expect("Failed to emit LibCall");

        debug_assert_eq!(outputs.len(), 1);

        outputs[0].only_reg().unwrap()
    }

    fn libcall_3(&mut self, libcall: &LibCall, a: Reg, b: Reg, c: Reg) -> Reg {
        let outputs = emit_vm_call(
            self.lower_ctx,
            &self.backend.flags,
            &self.backend.triple,
            *libcall,
            &[ValueRegs::one(a), ValueRegs::one(b), ValueRegs::one(c)],
        )
        .expect("Failed to emit LibCall");

        debug_assert_eq!(outputs.len(), 1);

        outputs[0].only_reg().unwrap()
    }

    #[inline]
    fn vconst_all_ones_or_all_zeros(&mut self, constant: Constant) -> Option<()> {
        let const_data = self.lower_ctx.get_constant_data(constant);
        if const_data.iter().all(|&b| b == 0 || b == 0xFF) {
            return Some(());
        }
        None
    }

    #[inline]
    fn shuffle_0_31_mask(&mut self, mask: &VecMask) -> VCodeConstant {
        let mask = mask
            .iter()
            .map(|&b| if b > 15 { b.wrapping_sub(16) } else { b })
            .map(|b| if b > 15 { 0b10000000 } else { b })
            .collect();
        self.lower_ctx
            .use_constant(VCodeConstantData::Generated(mask))
    }

    #[inline]
    fn mask_00ff(&mut self) -> VCodeConstant {
        let mask = (0..16)
            .map(|i| if i % 2 == 0 { 0xFFu8 } else { 0 })
            .collect();
        self.lower_ctx
            .use_constant(VCodeConstantData::Generated(mask))
    }

    #[inline]
    fn shuffle_0_15_mask(&mut self, mask: &VecMask) -> VCodeConstant {
        let mask = mask
            .iter()
            .map(|&b| if b > 15 { 0b10000000 } else { b })
            .collect();
        self.lower_ctx
            .use_constant(VCodeConstantData::Generated(mask))
    }

    #[inline]
    fn shuffle_16_31_mask(&mut self, mask: &VecMask) -> VCodeConstant {
        let mask = mask
            .iter()
            .map(|&b| b.wrapping_sub(16))
            .map(|b| if b > 15 { 0b10000000 } else { b })
            .collect();
        self.lower_ctx
            .use_constant(VCodeConstantData::Generated(mask))
    }

    /// PLIRON (`PLIRON_X64_SSE2SHUF`, default on since 2026-12-25, `=0` off):
    /// shuffles without SSSE3 (byte reverse as SSE2 unpack/shuffle/pack, one
    /// software `pshufb` for a one-source shuffle).
    fn pliron_sse2shuf(&mut self) -> bool {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            !matches!(std::env::var("PLIRON_X64_SSE2SHUF").as_deref(), Ok("0"))
        });
        *ON
    }

    /// Every lane reverses `eb`-byte elements of the first operand.
    fn pliron_rev_lhs(&mut self, mask: &VecMask, eb: u8) -> bool {
        pliron_rev_mask(mask, eb, |_, want, b| b == want)
    }

    /// Every lane reverses `eb`-byte elements of the second operand.
    fn pliron_rev_rhs(&mut self, mask: &VecMask, eb: u8) -> bool {
        pliron_rev_mask(mask, eb, |_, want, b| b == want + 16)
    }

    /// Every lane reverses `eb`-byte elements of either operand (the two are
    /// one value).
    fn pliron_rev_any(&mut self, mask: &VecMask, eb: u8) -> bool {
        pliron_rev_mask(mask, eb, |_, want, b| b == want || b == want + 16)
    }

    #[inline]
    fn shuffle_lhs_only(&mut self, mask: &VecMask) -> Option<VecMask> {
        if mask.iter().all(|&b| b < 16) {
            Some(mask.clone())
        } else {
            None
        }
    }

    #[inline]
    fn shuffle_rhs_only(&mut self, mask: &VecMask) -> Option<VecMask> {
        if mask.iter().all(|&b| (16..32).contains(&b)) {
            Some(mask.clone())
        } else {
            None
        }
    }

    #[inline]
    fn perm_from_mask_with_zeros(
        &mut self,
        mask: &VecMask,
    ) -> Option<(VCodeConstant, VCodeConstant)> {
        if !mask.iter().any(|&b| b > 31) {
            return None;
        }

        let zeros = mask
            .iter()
            .map(|&b| if b > 31 { 0x00 } else { 0xff })
            .collect();

        Some((
            self.perm_from_mask(mask),
            self.lower_ctx
                .use_constant(VCodeConstantData::Generated(zeros)),
        ))
    }

    #[inline]
    fn perm_from_mask(&mut self, mask: &VecMask) -> VCodeConstant {
        let mask = mask.iter().cloned().collect();
        self.lower_ctx
            .use_constant(VCodeConstantData::Generated(mask))
    }

    fn xmm_mem_to_xmm_mem_aligned(&mut self, arg: &XmmMem) -> XmmMemAligned {
        match XmmMemAligned::new(arg.clone().into()) {
            Some(aligned) => aligned,
            None => match arg.clone().into() {
                RegMem::Mem { addr } => self.load_xmm_unaligned(addr).into(),
                _ => unreachable!(),
            },
        }
    }

    fn xmm_mem_imm_to_xmm_mem_aligned_imm(&mut self, arg: &XmmMemImm) -> XmmMemAlignedImm {
        match XmmMemAlignedImm::new(arg.clone().into()) {
            Some(aligned) => aligned,
            None => match arg.clone().into() {
                RegMemImm::Mem { addr } => self.load_xmm_unaligned(addr).into(),
                _ => unreachable!(),
            },
        }
    }

    fn pshufd_lhs_imm(&mut self, imm: Immediate) -> Option<u8> {
        let (a, b, c, d) = self.shuffle32_from_imm(imm)?;
        if a < 4 && b < 4 && c < 4 && d < 4 {
            Some(a | (b << 2) | (c << 4) | (d << 6))
        } else {
            None
        }
    }

    fn pshufd_rhs_imm(&mut self, imm: Immediate) -> Option<u8> {
        let (a, b, c, d) = self.shuffle32_from_imm(imm)?;
        // When selecting from the right-hand-side, subtract these all by 4
        // which will bail out if anything is less than 4. Afterwards the check
        // is the same as `pshufd_lhs_imm` above.
        let a = a.checked_sub(4)?;
        let b = b.checked_sub(4)?;
        let c = c.checked_sub(4)?;
        let d = d.checked_sub(4)?;
        if a < 4 && b < 4 && c < 4 && d < 4 {
            Some(a | (b << 2) | (c << 4) | (d << 6))
        } else {
            None
        }
    }

    fn shufps_imm(&mut self, imm: Immediate) -> Option<u8> {
        // The `shufps` instruction selects the first two elements from the
        // first vector and the second two elements from the second vector, so
        // offset the third/fourth selectors by 4 and then make sure everything
        // fits in 32-bits.
        let (a, b, c, d) = self.shuffle32_from_imm(imm)?;
        let c = c.checked_sub(4)?;
        let d = d.checked_sub(4)?;
        if a < 4 && b < 4 && c < 4 && d < 4 {
            Some(a | (b << 2) | (c << 4) | (d << 6))
        } else {
            None
        }
    }

    fn shufps_rev_imm(&mut self, imm: Immediate) -> Option<u8> {
        // This is almost the same as `shufps_imm` except the elements that are
        // subtracted are reversed. This handles the case that `shufps`
        // instruction can be emitted if the order of the operands are swapped.
        let (a, b, c, d) = self.shuffle32_from_imm(imm)?;
        let a = a.checked_sub(4)?;
        let b = b.checked_sub(4)?;
        if a < 4 && b < 4 && c < 4 && d < 4 {
            Some(a | (b << 2) | (c << 4) | (d << 6))
        } else {
            None
        }
    }

    fn pshuflw_lhs_imm(&mut self, imm: Immediate) -> Option<u8> {
        // Similar to `shufps` except this operates over 16-bit values so four
        // of them must be fixed and the other four must be in-range to encode
        // in the immediate.
        let (a, b, c, d, e, f, g, h) = self.shuffle16_from_imm(imm)?;
        if a < 4 && b < 4 && c < 4 && d < 4 && [e, f, g, h] == [4, 5, 6, 7] {
            Some(a | (b << 2) | (c << 4) | (d << 6))
        } else {
            None
        }
    }

    fn pshuflw_rhs_imm(&mut self, imm: Immediate) -> Option<u8> {
        let (a, b, c, d, e, f, g, h) = self.shuffle16_from_imm(imm)?;
        let a = a.checked_sub(8)?;
        let b = b.checked_sub(8)?;
        let c = c.checked_sub(8)?;
        let d = d.checked_sub(8)?;
        let e = e.checked_sub(8)?;
        let f = f.checked_sub(8)?;
        let g = g.checked_sub(8)?;
        let h = h.checked_sub(8)?;
        if a < 4 && b < 4 && c < 4 && d < 4 && [e, f, g, h] == [4, 5, 6, 7] {
            Some(a | (b << 2) | (c << 4) | (d << 6))
        } else {
            None
        }
    }

    fn pshufhw_lhs_imm(&mut self, imm: Immediate) -> Option<u8> {
        // Similar to `pshuflw` except that the first four operands must be
        // fixed and the second four are offset by an extra 4 and tested to
        // make sure they're all in the range [4, 8).
        let (a, b, c, d, e, f, g, h) = self.shuffle16_from_imm(imm)?;
        let e = e.checked_sub(4)?;
        let f = f.checked_sub(4)?;
        let g = g.checked_sub(4)?;
        let h = h.checked_sub(4)?;
        if e < 4 && f < 4 && g < 4 && h < 4 && [a, b, c, d] == [0, 1, 2, 3] {
            Some(e | (f << 2) | (g << 4) | (h << 6))
        } else {
            None
        }
    }

    fn pshufhw_rhs_imm(&mut self, imm: Immediate) -> Option<u8> {
        // Note that everything here is offset by at least 8 and the upper
        // bits are offset by 12 to test they're in the range of [12, 16).
        let (a, b, c, d, e, f, g, h) = self.shuffle16_from_imm(imm)?;
        let a = a.checked_sub(8)?;
        let b = b.checked_sub(8)?;
        let c = c.checked_sub(8)?;
        let d = d.checked_sub(8)?;
        let e = e.checked_sub(12)?;
        let f = f.checked_sub(12)?;
        let g = g.checked_sub(12)?;
        let h = h.checked_sub(12)?;
        if e < 4 && f < 4 && g < 4 && h < 4 && [a, b, c, d] == [0, 1, 2, 3] {
            Some(e | (f << 2) | (g << 4) | (h << 6))
        } else {
            None
        }
    }

    fn palignr_imm_from_immediate(&mut self, imm: Immediate) -> Option<u8> {
        let bytes = self.lower_ctx.get_immediate_data(imm).as_slice();

        if bytes.array_windows().all(|[a, b]| *a + 1 == *b) {
            Some(bytes[0])
        } else {
            None
        }
    }

    fn pblendw_imm(&mut self, imm: Immediate) -> Option<u8> {
        // First make sure that the shuffle immediate is selecting 16-bit lanes.
        let (a, b, c, d, e, f, g, h) = self.shuffle16_from_imm(imm)?;

        // Next build up an 8-bit mask from each of the bits of the selected
        // lanes above. This instruction can only be used when each lane
        // selector chooses from the corresponding lane in either of the two
        // operands, meaning the Nth lane selection must satisfy `lane % 8 ==
        // N`.
        //
        // This helper closure is used to calculate the value of the
        // corresponding bit.
        let bit = |x: u8, c: u8| {
            if x % 8 == c {
                if x < 8 { Some(0) } else { Some(1 << c) }
            } else {
                None
            }
        };
        Some(
            bit(a, 0)?
                | bit(b, 1)?
                | bit(c, 2)?
                | bit(d, 3)?
                | bit(e, 4)?
                | bit(f, 5)?
                | bit(g, 6)?
                | bit(h, 7)?,
        )
    }

    fn xmi_imm(&mut self, imm: u32) -> XmmMemImm {
        XmmMemImm::unwrap_new(RegMemImm::imm(imm))
    }

    fn insert_i8x16_lane_hole(&mut self, hole_idx: u8) -> VCodeConstant {
        let mask = -1i128 as u128;
        self.emit_u128_le_const(mask ^ (0xff << (hole_idx * 8)))
    }

    fn writable_invalid_gpr(&mut self) -> WritableGpr {
        let reg = Gpr::new(self.invalid_reg()).unwrap();
        WritableGpr::from_reg(reg)
    }

    fn atomic128_rmw_seq_args(
        &mut self,
        op: &Atomic128RmwSeqOp,
        mem_low: &SyntheticAmode,
        mem_high: &SyntheticAmode,
        operand_low: Gpr,
        operand_high: Gpr,
        temp_low: WritableGpr,
        temp_high: WritableGpr,
        dst_old_low: WritableGpr,
        dst_old_high: WritableGpr,
    ) -> BoxAtomic128RmwSeqArgs {
        Box::new(Atomic128RmwSeqArgs {
            op: *op,
            mem_low: mem_low.clone(),
            mem_high: mem_high.clone(),
            operand_low,
            operand_high,
            temp_low,
            temp_high,
            dst_old_low,
            dst_old_high,
        })
    }

    fn atomic128_xchg_seq_args(
        &mut self,
        mem_low: &SyntheticAmode,
        mem_high: &SyntheticAmode,
        operand_low: Gpr,
        operand_high: Gpr,
        dst_old_low: WritableGpr,
        dst_old_high: WritableGpr,
    ) -> BoxAtomic128XchgSeqArgs {
        Box::new(Atomic128XchgSeqArgs {
            mem_low: mem_low.clone(),
            mem_high: mem_high.clone(),
            operand_low,
            operand_high,
            dst_old_low,
            dst_old_high,
        })
    }

    ////////////////////////////////////////////////////////////////////////////
    ///// External assembler methods.
    ////////////////////////////////////////////////////////////////////////////

    fn is_imm8(&mut self, src: &GprMemImm) -> Option<u8> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => {
                Some(i8::try_from(simm32.cast_signed()).ok()?.cast_unsigned())
            }
            _ => None,
        }
    }

    fn is_imm8_xmm(&mut self, src: &XmmMemImm) -> Option<u8> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => {
                Some(i8::try_from(simm32.cast_signed()).ok()?.cast_unsigned())
            }
            _ => None,
        }
    }

    fn is_simm8(&mut self, src: &GprMemImm) -> Option<i8> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => Some(i8::try_from(simm32.cast_signed()).ok()?),
            _ => None,
        }
    }

    fn is_imm16(&mut self, src: &GprMemImm) -> Option<u16> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => {
                Some(i16::try_from(simm32.cast_signed()).ok()?.cast_unsigned())
            }
            _ => None,
        }
    }

    fn is_simm16(&mut self, src: &GprMemImm) -> Option<i16> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => Some(i16::try_from(simm32.cast_signed()).ok()?),
            _ => None,
        }
    }

    fn is_imm32(&mut self, src: &GprMemImm) -> Option<u32> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => Some(simm32),
            _ => None,
        }
    }

    fn is_simm32(&mut self, src: &GprMemImm) -> Option<i32> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Imm { simm32 } => Some(simm32 as i32),
            _ => None,
        }
    }

    fn is_gpr(&mut self, src: &GprMemImm) -> Option<Gpr> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Reg { reg } => Gpr::new(reg),
            _ => None,
        }
    }

    fn is_xmm(&mut self, src: &XmmMem) -> Option<Xmm> {
        match src.clone().to_reg_mem() {
            RegMem::Reg { reg } => Xmm::new(reg),
            _ => None,
        }
    }

    fn is_gpr_mem(&mut self, src: &GprMemImm) -> Option<GprMem> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Reg { reg } => GprMem::new(RegMem::Reg { reg }),
            RegMemImm::Mem { addr } => GprMem::new(RegMem::Mem { addr }),
            _ => None,
        }
    }

    fn is_xmm_mem(&mut self, src: &XmmMemImm) -> Option<XmmMem> {
        match src.clone().to_reg_mem_imm() {
            RegMemImm::Reg { reg } => XmmMem::new(RegMem::Reg { reg }),
            RegMemImm::Mem { addr } => XmmMem::new(RegMem::Mem { addr }),
            _ => None,
        }
    }

    fn is_mem(&mut self, src: &XmmMem) -> Option<SyntheticAmode> {
        match src.clone().to_reg_mem() {
            RegMem::Reg { .. } => None,
            RegMem::Mem { addr } => Some(addr),
        }
    }

    // Sized variants of `is_xmm`/`is_mem`. Each extracts the inner
    // `Xmm`/`SyntheticAmode` from a `XmmMem{N}`. No width check is
    // needed -- the sized wrapper already pinned it.

    fn is_xmm_32(&mut self, src: &XmmMem32) -> Option<Xmm> {
        match src.clone().into() {
            RegMem::Reg { reg } => Xmm::new(reg),
            _ => None,
        }
    }
    fn is_xmm_64(&mut self, src: &XmmMem64) -> Option<Xmm> {
        match src.clone().into() {
            RegMem::Reg { reg } => Xmm::new(reg),
            _ => None,
        }
    }
    fn is_xmm_128(&mut self, src: &XmmMem128) -> Option<Xmm> {
        match src.clone().into() {
            RegMem::Reg { reg } => Xmm::new(reg),
            _ => None,
        }
    }
    fn is_mem_32(&mut self, src: &XmmMem32) -> Option<SyntheticAmode> {
        match src.clone().into() {
            RegMem::Reg { .. } => None,
            RegMem::Mem { addr } => Some(addr),
        }
    }
    fn is_mem_64(&mut self, src: &XmmMem64) -> Option<SyntheticAmode> {
        match src.clone().into() {
            RegMem::Reg { .. } => None,
            RegMem::Mem { addr } => Some(addr),
        }
    }
    fn is_mem_128(&mut self, src: &XmmMem128) -> Option<SyntheticAmode> {
        match src.clone().into() {
            RegMem::Reg { .. } => None,
            RegMem::Mem { addr } => Some(addr),
        }
    }

    // Custom constructors for `mulx` which only calculates the high half of the
    // result meaning that the same output operand is used in both destination
    // registers. This is in contrast to the assembler-generated version of this
    // instruction which generates two distinct temporary registers for output
    // which calculates both the high and low halves of the result.

    fn x64_mulxl_rvm_hi(&mut self, src1: &GprMem, src2: Gpr) -> Gpr {
        let ret = self.temp_writable_gpr();
        let src1 = self.convert_gpr_mem_to_assembler_read_gpr_mem(src1);
        let inst = asm::inst::mulxl_rvm::new(ret, ret, src1, src2);
        self.emit(&MInst::External { inst: inst.into() });
        ret.to_reg()
    }

    fn x64_mulxq_rvm_hi(&mut self, src1: &GprMem, src2: Gpr) -> Gpr {
        let ret = self.temp_writable_gpr();
        let src1 = self.convert_gpr_mem_to_assembler_read_gpr_mem(src1);
        let inst = asm::inst::mulxq_rvm::new(ret, ret, src1, src2);
        self.emit(&MInst::External { inst: inst.into() });
        ret.to_reg()
    }

    fn bt_imm(&mut self, val: u64) -> Option<u8> {
        if val.count_ones() == 1 {
            Some(u8::try_from(val.trailing_zeros()).unwrap())
        } else {
            None
        }
    }
}

impl IsleContext<'_, '_, MInst, X64Backend> {
    /// PLIRON (`PLIRON_X64_SINK_REDUCE_LOAD`, default on, `=0` off): look
    /// through an unlowered single-direct-use `ireduce.iN` of a sinkable
    /// little-endian `{u,s}loadN` whose in-memory access width equals `N` bits
    /// (`8`, `16`, or `32`). The memory read accesses the identical bytes with
    /// identical alignment and trap semantics, avoiding a scratch register
    /// materialization (and surrounding spill/reload) on narrow comparisons
    /// such as `cmpw (%r11,%r15,1), %r12w` in `miniz_oxide` `compress_inner`.
    fn sinkable_reduced_ext_load(
        &mut self,
        val: Value,
        size: MergeableLoadSize,
    ) -> Option<SinkableLoad> {
        if !self.pliron_sink_reduce_load_enabled() {
            return None;
        }
        let val = self.lower_ctx.dfg().resolve_aliases(val);
        if !self.lower_ctx.value_is_unlowered_single_direct_use(val) {
            return None;
        }
        let crate::ir::ValueDef::Result(red_inst, 0) = self.lower_ctx.dfg().value_def(val) else {
            return None;
        };
        let InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg: src_val,
        } = self.lower_ctx.dfg().insts[red_inst]
        else {
            return None;
        };
        let red_ty = self.lower_ctx.dfg().value_type(val);
        if !red_ty.is_int() || red_ty.is_vector() {
            return None;
        }
        let bits = red_ty.bits();
        if matches!(size, MergeableLoadSize::Min32) && bits < 32 {
            return None;
        }
        let src_val = self.lower_ctx.dfg().resolve_aliases(src_val);
        let load_inst = self.is_sinkable_inst(src_val)?;
        if self.lower_ctx.num_inputs(load_inst) != 1 {
            return None;
        }
        if let Some(flags) = self.lower_ctx.memflags(load_inst) {
            if flags.explicit_endianness() == Some(Endianness::Big) {
                return None;
            }
        }
        let &InstructionData::Load { opcode, offset, .. } = self.lower_ctx.data(load_inst) else {
            return None;
        };
        let exact_mem_width = match bits {
            8 => matches!(opcode, Opcode::Uload8 | Opcode::Sload8),
            16 => matches!(opcode, Opcode::Uload16 | Opcode::Sload16),
            32 => matches!(opcode, Opcode::Uload32 | Opcode::Sload32),
            _ => false,
        };
        if !exact_mem_width {
            return None;
        }
        Some(SinkableLoad {
            inst: load_inst,
            addr_input: InsnInput {
                insn: load_inst,
                input: 0,
            },
            offset: offset.into(),
        })
    }

    fn load_xmm_unaligned(&mut self, addr: SyntheticAmode) -> Xmm {
        let tmp = self.lower_ctx.alloc_tmp(types::F32X4).only_reg().unwrap();
        self.lower_ctx.emit(MInst::External {
            inst: asm::inst::movdqu_a::new(
                Writable::from_reg(Xmm::unwrap_new(tmp.to_reg())),
                asm::XmmMem::Mem(addr.into()),
            )
            .into(),
        });
        Xmm::unwrap_new(tmp.to_reg())
    }

    /// Helper used by code generated by the `cranelift-assembler-x64` crate.
    fn convert_gpr_to_assembler_read_write_gpr(&mut self, read: Gpr) -> asm::Gpr<PairedGpr> {
        let write = self.lower_ctx.alloc_tmp(types::I64).only_reg().unwrap();
        let write = WritableGpr::from_writable_reg(write).unwrap();
        asm::Gpr::new(PairedGpr { read, write })
    }

    /// Helper used by code generated by the `cranelift-assembler-x64` crate.
    fn convert_gpr_to_assembler_fixed_read_write_gpr<const E: u8>(
        &mut self,
        read: Gpr,
    ) -> asm::Fixed<PairedGpr, E> {
        let write = self.lower_ctx.alloc_tmp(types::I64).only_reg().unwrap();
        let write = WritableGpr::from_writable_reg(write).unwrap();
        asm::Fixed(PairedGpr { read, write })
    }

    /// Helper used by code generated by the `cranelift-assembler-x64` crate.
    fn convert_xmm_to_assembler_read_write_xmm(&mut self, read: Xmm) -> asm::Xmm<PairedXmm> {
        let write = self.lower_ctx.alloc_tmp(types::F32X4).only_reg().unwrap();
        let write = WritableXmm::from_writable_reg(write).unwrap();
        asm::Xmm::new(PairedXmm { read, write })
    }

    /// Helper used by code generated by the `cranelift-assembler-x64` crate.
    // These convert helpers are called from code generated by the
    // `cranelift-assembler-x64` crate; each accepts any sized
    // `{Gpr,Xmm}Mem{Aligned}{N}` newtype via `Clone + Into<RegMem>`, so
    // the width-tagged types produced by the generator flow through a
    // single implementation.

    fn convert_gpr_mem_to_assembler_read_gpr_mem<T: Clone + Into<RegMem>>(
        &self,
        read: &T,
    ) -> asm::GprMem<Gpr, Gpr> {
        match read.clone().into() {
            RegMem::Reg { reg } => asm::GprMem::Gpr(Gpr::new(reg).unwrap()),
            RegMem::Mem { addr } => asm::GprMem::Mem(addr.into()),
        }
    }

    fn convert_xmm_mem_to_assembler_read_xmm_mem_aligned<T: Clone + Into<RegMem>>(
        &self,
        read: &T,
    ) -> asm::XmmMem<Xmm, Gpr> {
        match read.clone().into() {
            RegMem::Reg { reg } => asm::XmmMem::Xmm(Xmm::new(reg).unwrap()),
            RegMem::Mem { addr } => asm::XmmMem::Mem(addr.into()),
        }
    }

    fn convert_xmm_mem_to_assembler_read_xmm_mem<T: Clone + Into<RegMem>>(
        &self,
        read: &T,
    ) -> asm::XmmMem<Xmm, Gpr> {
        match read.clone().into() {
            RegMem::Reg { reg } => asm::XmmMem::Xmm(Xmm::new(reg).unwrap()),
            RegMem::Mem { addr } => asm::XmmMem::Mem(addr.into()),
        }
    }

    fn convert_xmm_mem_to_assembler_write_xmm_mem<T: Clone + Into<RegMem>>(
        &self,
        write: &T,
    ) -> asm::XmmMem<Writable<Xmm>, Gpr> {
        match write.clone().into() {
            RegMem::Reg { reg } => asm::XmmMem::Xmm(Writable::from_reg(Xmm::new(reg).unwrap())),
            RegMem::Mem { addr } => asm::XmmMem::Mem(addr.into()),
        }
    }

    fn convert_xmm_mem_to_assembler_write_xmm_mem_aligned<T: Clone + Into<RegMem>>(
        &self,
        write: &T,
    ) -> asm::XmmMem<Writable<Xmm>, Gpr> {
        match write.clone().into() {
            RegMem::Reg { reg } => asm::XmmMem::Xmm(Writable::from_reg(Xmm::new(reg).unwrap())),
            RegMem::Mem { addr } => asm::XmmMem::Mem(addr.into()),
        }
    }

    fn convert_gpr_mem_to_assembler_read_write_gpr_mem<T: Clone + Into<RegMem>>(
        &mut self,
        read: &T,
    ) -> asm::GprMem<PairedGpr, Gpr> {
        match read.clone().into() {
            RegMem::Reg { reg } => asm::GprMem::Gpr(
                *self
                    .convert_gpr_to_assembler_read_write_gpr(Gpr::new(reg).unwrap())
                    .as_ref(),
            ),
            RegMem::Mem { addr } => asm::GprMem::Mem(addr.into()),
        }
    }

    fn convert_gpr_mem_to_assembler_write_gpr_mem<T: Clone + Into<RegMem>>(
        &mut self,
        read: &T,
    ) -> asm::GprMem<WritableGpr, Gpr> {
        match read.clone().into() {
            RegMem::Reg { reg } => asm::GprMem::Gpr(WritableGpr::from_reg(Gpr::new(reg).unwrap())),
            RegMem::Mem { addr } => asm::GprMem::Mem(addr.into()),
        }
    }

    /// Helper used by code generated by the `cranelift-assembler-x64` crate.
    fn convert_amode_to_assembler_amode(&mut self, amode: &SyntheticAmode) -> asm::Amode<Gpr> {
        amode.clone().into()
    }
}

// Since x64 doesn't have 8x16 shifts and we must use a 16x8 shift instead, we
// need to fix up the bits that migrate from one half of the lane to the
// other. Each 16-byte mask is indexed by the shift amount: e.g. if we shift
// right by 0 (no movement), we want to retain all the bits so we mask with
// `0xff`; if we shift right by 1, we want to retain all bits except the MSB so
// we mask with `0x7f`; etc.

#[rustfmt::skip] // Preserve 16 bytes (i.e. one mask) per row.
const I8X16_ISHL_MASKS: [u8; 128] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe,
    0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc, 0xfc,
    0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
    0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0, 0xf0,
    0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0, 0xe0,
    0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0,
    0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
];

#[rustfmt::skip] // Preserve 16 bytes (i.e. one mask) per row.
const I8X16_USHR_MASKS: [u8; 128] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f,
    0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f, 0x3f,
    0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f, 0x1f,
    0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f, 0x0f,
    0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07, 0x07,
    0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
];

/// PLIRON (`PLIRON_ARGUEXT=1`, opt-in): enable the i32 call-arg
/// `uext` skip (`narrow_arg_uext_clean` / `arg_uext_skip_bits`).
pub(crate) fn arguext_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ARGUEXT").as_deref() == Ok("1"))
}

/// PLIRON (`PLIRON_ARGUEXT=1`): is the register of `v` (an i32 call
/// operand) already zero-extended through all 64 bits? Almost every
/// i32-typed CLIF result lowers to an x64 instruction that writes a
/// 32-bit GPR, and every 32-bit GPR write zero-extends the upper half
/// for free — so the dirty producers are the passthroughs (`ireduce`
/// of a wider value, `copy`/`black_box` aliases), blockparams, and
/// call results whose return slot doesn't declare `uext`.
pub(crate) fn arg_uext_clean32(lctx: &Lower<'_, MInst>, v: Value) -> bool {
    let dfg = lctx.dfg();
    let ty = dfg.value_type(v);
    ty.bits() == 32 && clean32(dfg, v, &mut 8)
}

fn clean32(dfg: &crate::ir::DataFlowGraph, v: Value, budget: &mut u32) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let v = dfg.resolve_aliases(v);
    let crate::ir::ValueDef::Result(inst, num) = dfg.value_def(v) else {
        // Blockparams and unions can carry dirty upper bits.
        return false;
    };
    match &dfg.insts[inst] {
        // `black_box` is a passthrough: keeps the source's cleanliness.
        InstructionData::Unary {
            opcode: Opcode::BlackBox,
            arg,
        } => clean32(dfg, *arg, budget),
        // `ireduce` keeps the wide register: clean only when the wide
        // source's upper half is already zero.
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => clean_upper32(dfg, *arg, budget),
        // A call result is clean only when this return slot's ABI
        // declares unsigned extension (`call_signature` covers
        // `call`, `call_indirect`, and the `try_call` pair).
        InstructionData::Call { .. }
        | InstructionData::CallIndirect { .. }
        | InstructionData::TryCall { .. }
        | InstructionData::TryCallIndirect { .. } => dfg
            .call_signature(inst)
            .and_then(|sig| dfg.signatures[sig].returns.get(num))
            .map(|p| p.extension == crate::ir::ArgumentExtension::Uext)
            .unwrap_or(false),
        // Every other i32 result lowers to a 32-bit-writing inst, and
        // a 32-bit dest write zero-extends to 64 bits on x64.
        _ => true,
    }
}

/// PLIRON: is `v` (an i64 value) zero through bit 32 — i.e. does its
/// register already hold a `uext` 32->64 value? Used for `ireduce`
/// sources; bounded by the same budget as `clean32`.
fn clean_upper32(dfg: &crate::ir::DataFlowGraph, v: Value, budget: &mut u32) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let v = dfg.resolve_aliases(v);
    let bits = dfg.value_type(v).bits();
    if bits == 32 {
        return clean32(dfg, v, budget);
    }
    if bits != 64 {
        return false;
    }
    let crate::ir::ValueDef::Result(inst, _) = dfg.value_def(v) else {
        return false;
    };
    match &dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => (imm.bits() as u64) <= u32::MAX as u64,
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => dfg.value_type(*arg).bits() <= 32,
        InstructionData::Unary {
            opcode: Opcode::BlackBox | Opcode::Ireduce,
            arg,
        } => clean_upper32(dfg, *arg, budget),
        InstructionData::Load {
            opcode: Opcode::Uload8 | Opcode::Uload16 | Opcode::Uload32,
            ..
        } => true,
        // `x & m` is clean when either operand is: a canonical
        // `band x, 0xffffffff` or a nested clean value both work.
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => {
            let [a, b] = *args;
            clean_upper32(dfg, a, budget) || clean_upper32(dfg, b, budget)
        }
        // `x | y` / `x ^ y` need both halves clean.
        InstructionData::Binary {
            opcode: Opcode::Bor | Opcode::Bxor,
            args,
        } => {
            let [a, b] = *args;
            clean_upper32(dfg, a, budget) && clean_upper32(dfg, b, budget)
        }
        // `x >> k` with k >= 32 leaves at most 32 live bits.
        InstructionData::Binary {
            opcode: Opcode::Ushr,
            args,
        } => {
            let [_, k] = *args;
            match dfg.value_def(k) {
                crate::ir::ValueDef::Result(inst, _) => match &dfg.insts[inst] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => (imm.bits() as u64) >= 32,
                    _ => false,
                },
                _ => false,
            }
        }
        _ => false,
    }
}

/// PLIRON (`PLIRON_X64_IMULEA`): `x·d` for `d ∈ {3,5,9}` lowers to one
/// `lea (x, x·(d-1))` — 1c vs `imul`'s 3c; LLVM's canonical
/// small-multiply form. The `·2^k` tail of `d·2^k` multipliers is
/// split off upstream (clifpeep `mulea_sweep`) into an `ishl` that
/// folds into a consuming `iadd`'s amode. Returns `log2(d-1)` — the
/// amode shift — when `c` is such a `d`. Default-on;
/// `PLIRON_X64_IMULEA=0` keeps `imul`.
pub(crate) fn imulea_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("PLIRON_X64_IMULEA").as_deref(), Ok("0")))
}

fn mul_lea_shift(c: u64) -> Option<u8> {
    imulea_enabled()
        .then(|| match c {
            3 => Some(1u8),
            5 => Some(2u8),
            9 => Some(3u8),
            _ => None,
        })?
}

/// PLIRON (`PLIRON_X64_SUAMODE`, default-on): `pliron_iadd_su_iconst`
/// requires the folded `iadd x, K` to have ≤1 direct use. `=0` = the
/// stock unconditional displacement fold.
fn su_amode_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("PLIRON_X64_SUAMODE").as_deref(), Ok("0")))
}

/// PLIRON (`PLIRON_X64_SUAMODE_LEA`, default-on since 2026-12-26, `=0` off):
/// see `pliron_amode_sum_materializes`.
fn su_amode_lea() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("PLIRON_X64_SUAMODE_LEA").as_deref(), Ok("0")))
}

#[inline]
fn pliron_x64_regmem_imm32() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLIRON_X64_REGMEM_IMM32").is_some_and(|v| v == "1"))
}

#[inline]
fn pliron_x64_sink_amode() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLIRON_X64_SINK_AMODE").is_none_or(|v| v != "0"))
}

#[inline]
fn pliron_x64_test_narrow() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLIRON_X64_TEST_NARROW").is_none_or(|v| v != "0"))
}

/// PLIRON (`PLIRON_X64_VPBROADCAST_CONST`, default on, `=0` off): constant-pool
/// byte amode for `vpbroadcastb ymm/xmm, byte ptr [rip+disp]` instead of
/// `mov r, imm; vmovq xmm, r; vpbroadcastb`.
fn pliron_x64_vpbroadcast_const_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLIRON_X64_VPBROADCAST_CONST").is_none_or(|v| v != "0"))
}

fn pliron_test_eff_mask(ty: Type, src: &GprMemImm) -> Option<u64> {
    if !pliron_x64_test_narrow() {
        return None;
    }
    let RegMemImm::Imm { simm32 } = src.clone().to_reg_mem_imm() else {
        return None;
    };
    let sext64 = (simm32 as i32 as i64) as u64;
    match ty {
        I8 => Some(sext64 & 0xff),
        I16 => Some(sext64 & 0xffff),
        I32 => Some(sext64 & 0xffff_ffff),
        I64 => Some(sext64),
        _ => None,
    }
}

/// PLIRON: does `mask` (16 byte lanes) reverse `eb`-byte elements, lane `i`
/// reading byte `want` of its source as `ok` decides?
fn pliron_rev_mask(mask: &VecMask, eb: u8, ok: impl Fn(usize, usize, usize) -> bool) -> bool {
    let eb = eb as usize;
    mask.len() == 16
        && (eb == 1 || eb == 2)
        && mask.iter().enumerate().all(|(i, &b)| {
            let (k, j) = (i / eb, i % eb);
            let want = (16 / eb - 1 - k) * eb + j;
            ok(i, want, b as usize)
        })
}
