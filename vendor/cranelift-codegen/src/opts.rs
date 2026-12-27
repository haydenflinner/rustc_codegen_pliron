//! Optimization driver using ISLE rewrite rules on an egraph.

mod div_const;

use crate::egraph::{NewOrExistingInst, OptimizeCtx, inst_ctrl_type};
pub use crate::ir::condcodes::{FloatCC, IntCC};
use crate::ir::dfg::ValueDef;
pub use crate::ir::immediates::{Ieee16, Ieee32, Ieee64, Ieee128, Imm64, Offset32, Uimm8, V128Imm};
use crate::ir::instructions::InstructionFormat;
pub use crate::ir::types::*;
pub use crate::ir::{
    AtomicRmwOp, Block, BlockCall, Constant, DynamicStackSlot, Endianness, FuncRef, GlobalValue,
    Immediate, InstructionData, JumpTable, MemFlags, MemFlagsData, Opcode, StackSlot, TrapCode,
    Type, Value,
};
use crate::isle_common_prelude_methods;
use crate::machinst::isle::*;
use crate::trace;
use core::marker::PhantomData;
use cranelift_entity::packed_option::ReservedValue;
use smallvec::{SmallVec, smallvec};

pub type Unit = ();
pub type ValueArray2 = [Value; 2];
pub type ValueArray3 = [Value; 3];

const MAX_ISLE_RETURNS: usize = 8;

pub type ConstructorVec<T> = SmallVec<[T; MAX_ISLE_RETURNS]>;

fn pliron_band_eq_bit_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_BAND_EQ_BIT").as_deref() != Ok("0"))
}

type TypeAndInstructionData = (Type, InstructionData);

impl<T: smallvec::Array> generated_code::Length for SmallVec<T> {
    #[inline]
    fn len(&self) -> usize {
        SmallVec::len(self)
    }
}

pub(crate) mod generated_code;
use generated_code::{ContextIter, IntoContextIter};

pub(crate) struct IsleContext<'a, 'b, 'c> {
    pub(crate) ctx: &'a mut OptimizeCtx<'b, 'c>,
}

impl IsleContext<'_, '_, '_> {
    #[allow(dead_code, reason = "dead code, only on nightly rust at this time")]
    pub(crate) fn dfg(&self) -> &crate::ir::DataFlowGraph {
        &self.ctx.func.dfg
    }
}

pub(crate) struct InstDataEtorIter<'a, 'b, 'c> {
    stack: SmallVec<[Value; 8]>,
    _phantom1: PhantomData<&'a ()>,
    _phantom2: PhantomData<&'b ()>,
    _phantom3: PhantomData<&'c ()>,
}

impl Default for InstDataEtorIter<'_, '_, '_> {
    fn default() -> Self {
        InstDataEtorIter {
            stack: SmallVec::default(),
            _phantom1: PhantomData,
            _phantom2: PhantomData,
            _phantom3: PhantomData,
        }
    }
}

impl<'a, 'b, 'c> InstDataEtorIter<'a, 'b, 'c> {
    fn new(root: Value) -> Self {
        debug_assert_ne!(root, Value::reserved_value());
        trace!("new iter from root {root}");
        Self {
            stack: smallvec![root],
            _phantom1: PhantomData,
            _phantom2: PhantomData,
            _phantom3: PhantomData,
        }
    }
}

impl<'a, 'b, 'c> ContextIter for InstDataEtorIter<'a, 'b, 'c>
where
    'b: 'a,
    'c: 'b,
{
    type Context = IsleContext<'a, 'b, 'c>;
    type Output = (Type, InstructionData);

    fn next(&mut self, ctx: &mut IsleContext<'a, 'b, 'c>) -> Option<Self::Output> {
        while let Some(value) = self.stack.pop() {
            debug_assert!(ctx.ctx.func.dfg.value_is_real(value));
            trace!("iter: value {:?}", value);
            match ctx.ctx.func.dfg.value_def(value) {
                ValueDef::Union(x, y) => {
                    debug_assert_ne!(x, Value::reserved_value());
                    debug_assert_ne!(y, Value::reserved_value());
                    trace!(" -> {}, {}", x, y);
                    self.stack.push(x);
                    self.stack.push(y);
                    continue;
                }
                ValueDef::Result(inst, _) if ctx.ctx.func.dfg.inst_results(inst).len() == 1 => {
                    // Charge one unit of fuel per yielded match. When
                    // fuel is exhausted, terminate iteration early:
                    // returning no matches is always semantically valid
                    // (we just skip would-be rewrites) and bounds work
                    // per top-level ISLE invocation.
                    if ctx.ctx.extractor_fuel == 0 {
                        ctx.ctx.stats.rewrite_fuel_exhausted += 1;
                        trace!(" -> rewrite fuel exhausted");
                        return None;
                    }
                    ctx.ctx.extractor_fuel -= 1;
                    // The type we yield is the instruction's controlling
                    // type, matching what `make_inst` takes when a rule
                    // constructs an instruction. For most opcodes this is
                    // the result type, but e.g. `icmp`'s controlling type
                    // is the operand type while its result is `i8`.
                    let ty = inst_ctrl_type(&ctx.ctx.func.dfg, inst);
                    trace!(" -> controlling type {}", ty);
                    return Some((ty, ctx.ctx.func.dfg.insts[inst]));
                }
                _ => {}
            }
        }
        None
    }
}

impl<'a, 'b, 'c> IntoContextIter for InstDataEtorIter<'a, 'b, 'c>
where
    'b: 'a,
    'c: 'b,
{
    type Context = IsleContext<'a, 'b, 'c>;
    type Output = (Type, InstructionData);
    type IntoIter = Self;

    fn into_context_iter(self) -> Self {
        self
    }
}

#[derive(Default)]
pub(crate) struct MaybeUnaryEtorIter<'a, 'b, 'c> {
    opcode: Option<Opcode>,
    inner: InstDataEtorIter<'a, 'b, 'c>,
    fallback: Option<Value>,
}

impl MaybeUnaryEtorIter<'_, '_, '_> {
    fn new(opcode: Opcode, value: Value) -> Self {
        debug_assert_eq!(opcode.format(), InstructionFormat::Unary);
        Self {
            opcode: Some(opcode),
            inner: InstDataEtorIter::new(value),
            fallback: Some(value),
        }
    }
}

impl<'a, 'b, 'c> ContextIter for MaybeUnaryEtorIter<'a, 'b, 'c>
where
    'b: 'a,
    'c: 'b,
{
    type Context = IsleContext<'a, 'b, 'c>;
    type Output = (Type, Value);

    fn next(&mut self, ctx: &mut IsleContext<'a, 'b, 'c>) -> Option<Self::Output> {
        debug_assert_ne!(self.opcode, None);
        while let Some((ty, inst_def)) = self.inner.next(ctx) {
            let InstructionData::Unary { opcode, arg } = inst_def else {
                continue;
            };
            if Some(opcode) == self.opcode {
                self.fallback = None;
                return Some((ty, arg));
            }
        }

        self.fallback.take().map(|value| {
            let ty = generated_code::Context::value_type(ctx, value);
            (ty, value)
        })
    }
}

impl<'a, 'b, 'c> IntoContextIter for MaybeUnaryEtorIter<'a, 'b, 'c>
where
    'b: 'a,
    'c: 'b,
{
    type Context = IsleContext<'a, 'b, 'c>;
    type Output = (Type, Value);
    type IntoIter = Self;

    fn into_context_iter(self) -> Self {
        self
    }
}

impl<'a, 'b, 'c> generated_code::Context for IsleContext<'a, 'b, 'c> {
    isle_common_prelude_methods!();

    fn zero_constant(&mut self, ty: Type) -> Constant {
        let data = vec![0; ty.bytes() as usize];
        self.ctx.func.dfg.constants.insert(data.into())
    }

    fn f16_zero(&mut self) -> Ieee16 {
        Ieee16::with_bits(0)
    }

    fn ty_vector(&mut self, ty: Type) -> Option<Type> {
        ty.is_vector().then_some(ty)
    }

    type inst_data_value_etor_returns = InstDataEtorIter<'a, 'b, 'c>;

    fn inst_data_value_etor(&mut self, eclass: Value, returns: &mut InstDataEtorIter<'a, 'b, 'c>) {
        *returns = InstDataEtorIter::new(eclass);
    }

    type inst_data_value_tupled_etor_returns = InstDataEtorIter<'a, 'b, 'c>;

    fn inst_data_value_tupled_etor(
        &mut self,
        eclass: Value,
        returns: &mut InstDataEtorIter<'a, 'b, 'c>,
    ) {
        // Literally identical to `inst_data_value_etor`, just a different nominal type in ISLE
        self.inst_data_value_etor(eclass, returns);
    }

    fn make_inst_ctor(&mut self, ty: Type, op: &InstructionData) -> Value {
        trace!("make_inst_ctor: creating {:?}", op);
        let value = self.ctx.insert_pure_enode(NewOrExistingInst::New(*op, ty));
        trace!("make_inst_ctor: {:?} -> {}", op, value);
        value
    }

    fn make_skeleton_inst_ctor(&mut self, data: &InstructionData) -> Inst {
        let inst = self.ctx.func.dfg.make_inst(*data);
        self.ctx
            .func
            .dfg
            .make_inst_results(inst, Default::default());
        inst
    }

    fn inst_data_etor(&mut self, inst: Inst) -> Option<InstructionData> {
        Some(self.ctx.func.dfg.insts[inst])
    }

    fn value_array_2_ctor(&mut self, arg0: Value, arg1: Value) -> ValueArray2 {
        [arg0, arg1]
    }

    fn value_array_3_ctor(&mut self, arg0: Value, arg1: Value, arg2: Value) -> ValueArray3 {
        [arg0, arg1, arg2]
    }

    #[inline]
    fn value_type(&mut self, val: Value) -> Type {
        self.ctx.func.dfg.value_type(val)
    }

    fn pliron_remat_saddr(&mut self) -> Option<()> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        ON.get_or_init(|| std::env::var("PLIRON_REMAT_SADDR").as_deref() != Ok("0"))
            .then_some(())
    }

    fn pliron_remat_call(&mut self) -> Option<()> {
        crate::egraph::elaborate::remat_call_on().then_some(())
    }

    fn resolve_jump_table_entry(&mut self, table: JumpTable, index: u64) -> BlockCall {
        let jt_data = &self.ctx.func.dfg.jump_tables[table];
        let entries = jt_data.as_slice();
        if let Ok(index) = usize::try_from(index)
            && index < entries.len()
        {
            entries[index]
        } else {
            jt_data.default_block()
        }
    }

    fn block_call_block(&mut self, block_call: BlockCall) -> Block {
        block_call.block(&self.ctx.func.dfg.value_lists)
    }

    fn just_trap_block(&mut self, block: &Block) -> Option<TrapCode> {
        self.ctx
            .branch_to_trap_analysis
            .analyze_block(self.ctx.func, *block)
    }

    fn iconst_sextend_etor(
        &mut self,
        (ty, inst_data): (Type, InstructionData),
    ) -> Option<(Type, i64)> {
        if let InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } = inst_data
        {
            Some((ty, self.i64_sextend_imm64(ty, imm)))
        } else {
            None
        }
    }

    fn all_zero_etor(&mut self, (ty, inst_data): (Type, InstructionData)) -> Option<Type> {
        let is_all_zero = match inst_data {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => imm.bits() == 0,
            InstructionData::UnaryIeee16 {
                opcode: Opcode::F16const,
                imm,
            } => imm.bits() == 0,
            InstructionData::UnaryIeee32 {
                opcode: Opcode::F32const,
                imm,
            } => imm.bits() == 0,
            InstructionData::UnaryIeee64 {
                opcode: Opcode::F64const,
                imm,
            } => imm.bits() == 0,
            InstructionData::UnaryConst {
                opcode: Opcode::F128const | Opcode::Vconst,
                constant_handle,
            } => {
                let constant = self.ctx.func.dfg.constants.get(constant_handle);
                constant.len() == ty.bytes() as usize && constant.iter().all(|&byte| byte == 0)
            }
            _ => false,
        };

        is_all_zero.then_some(ty)
    }

    /// PLIRON: remat is only profitable when the immediate encodes in a
    /// single instruction — `iconst.i64` can cost a `movz`+`movk` chain
    /// per use on aarch64, so rematerializing it inside a loop beats
    /// pinning a vreg only for tiny immediates. `u16` (movz) or
    /// sign-extended-`i16` (mov/movn) are one insn on every target.
    fn imm64_remat_cheap(&mut self, ty: Type, imm: Imm64) -> Option<()> {
        let v = self.i64_sextend_imm64(ty, imm);
        (v == i64::from(v as u16) || v == i64::from(v as i16)).then_some(())
    }

    /// PLIRON: remat only pays when the op+imm still lowers to one
    /// instruction — rematerializing `bxor v, 0x7465...` keeps the
    /// constant in a register *and* re-xors it per use, a strict loss
    /// versus keeping the result in a vreg. aarch64 add/sub take a
    /// 12-bit immediate, optionally shifted left 12 (negative is a
    /// sub-form swap); conservative for targets with wider immediate
    /// fields, which only lose a neutral remat.
    /// PLIRON: `opts/pliron.isle` rules (migrated clifpeep rewrites).
    /// Default since 11-04; `PLIRON_EGRAPH_RULES=0` disables.
    /// PLIRON (`PLIRON_MINCMP`, default on, `=0` off): `min(x, y) > y` and its
    /// mirrors fold to false (`opts/pliron.isle`).
    fn pliron_lowbits_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_LOWBITS").as_deref() != Ok("0"))
    }

    fn pliron_lowbits_mask(&mut self, k: u64, c: u64, m: u64) -> bool {
        let t = k.trailing_zeros();
        if k == 0 || t == 0 || t >= 64 {
            return false;
        }
        // `m` is `-(2^s)`: ones from bit `s` up.
        let s = m.trailing_zeros();
        if s == 0 || s > t || m != (!0u64) << s {
            return false;
        }
        c < (1u64 << s)
    }

    fn pliron_lowbits_nowrap(&mut self, k: u64, c: u64) -> bool {
        let t = k.trailing_zeros();
        k != 0 && t > 0 && t < 64 && c > 0 && c < (1u64 << t)
    }

    fn pliron_shl_factor(&mut self, sh: u64) -> u64 {
        if sh > 0 && sh < 64 { 1u64 << sh } else { 0 }
    }

    fn pliron_maskzx_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        crate::pliron_x64_knob(&ON, "PLIRON_MASKZX")
    }

    /// PLIRON (`PLIRON_WASM_DIV64`): false when this thread's function
    /// keeps i64 divisions by constants (`pliron_set_div64_keep`).
    fn pliron_div64_magic_ok(&mut self) -> bool {
        !crate::pliron_div64_keep()
    }

    /// PLIRON (`PLIRON_WASM_DIV32`): false when this thread's function
    /// keeps i32 and narrower divisions by constants (`pliron_set_div32_keep`).
    fn pliron_div32_magic_ok(&mut self) -> bool {
        !crate::pliron_div32_keep()
    }

    /// PLIRON (`PLIRON_MULHI_ONEUSE`, default on since 2026-12-22, `=0`
    /// off): the open-coded `mulhi`
    /// rules (arithmetic.isle) rewrite `(uext x * uext y) >> half` as
    /// `uextend (umulhi x y)` only when the wide product `w` has no other
    /// use. Extraction does not count sharing: where the low half of the same
    /// product is read too (`__multi3`'s partial products), `umulhi` is a
    /// second multiply next to the wide one, which stays live.
    fn pliron_mulhi_ok(&mut self, w: Value) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_MULHI_ONEUSE").as_deref() != Ok("0")) {
            return true;
        }
        pliron_eclass_single_use(&self.ctx.func.dfg, self.ctx.orig_use_count, w)
    }

    /// PLIRON: `ireduce` may be pushed through the op defining `w` (see
    /// extends.isle): always from 64 bits or less, from a wider source only
    /// when `w` has no other use (a live `i128` would run next to its
    /// narrow copy).
    fn pliron_reduce_push_ok(&mut self, w: Value) -> bool {
        let dfg = &self.ctx.func.dfg;
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        // Default `iadd` since 2026-12-26 (`=0` off, `=1` all ops, `=uextadd`).
        let mode = *MODE.get_or_init(|| match std::env::var("PLIRON_REDUCE_PUSH_ONEUSE").as_deref() {
            Ok("0") => 0,
            Ok("1") => 1,
            Ok("uextadd") => 3,
            _ => 2,
        });
        let wide = dfg.value_type(w).bits() > 64;
        let check = match mode {
            1 => true,
            2 => matches!(
                dfg.value_def(w).inst().map(|i| dfg.insts[i].opcode()),
                Some(crate::ir::Opcode::Iadd)
            ),
            3 => dfg.value_def(w).inst().is_some_and(|i| {
                matches!(
                    dfg.insts[i],
                    crate::ir::InstructionData::Binary {
                        opcode: crate::ir::Opcode::Iadd,
                        args,
                    } if args.iter().any(|&a| {
                        let a = dfg.resolve_aliases(a);
                        dfg.value_def(a).inst().is_some_and(|ai| {
                            matches!(
                                dfg.insts[ai].opcode(),
                                crate::ir::Opcode::Uextend | crate::ir::Opcode::Uload8 | crate::ir::Opcode::Uload16
                            )
                        })
                    })
                )
            }),
            _ => false,
        };
        if wide || check {
            return pliron_eclass_single_use(dfg, self.ctx.orig_use_count, w);
        }
        true
    }

    /// PLIRON (`PLIRON_LFTR_KEEP`, default on for x86-64 since 2026-12-22,
    /// `=0` off, `=1` on any target): false when `x == y` / `x != y`
    /// (both `iadd _ k`) is a loop test on a stepped register: one side has
    /// another use (the back-edge argument) and the other is used once and
    /// available in a block that strictly dominates the first's (a hoisted
    /// `n + k`). Cancelling `k` then saves only the hoisted add and keeps the
    /// unstepped register live next to the stepped one.
    fn pliron_cmp_cancel_ok(&mut self, x: Value, y: Value) -> bool {
        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if !crate::pliron_x64_knob(&ON, "PLIRON_LFTR_KEEP") {
            return true;
        }
        let dfg = &self.ctx.func.dfg;
        let cnt = &*self.ctx.orig_use_count;
        let (bx, by) = (self.ctx.available_block[x], self.ctx.available_block[y]);
        let hoisted = |stepped: Value, inv: Value, bs: Block, bi: Block| {
            bs != bi
                && self.ctx.domtree.block_dominates(bi, bs)
                && !pliron_eclass_single_use(dfg, cnt, stepped)
                && pliron_eclass_single_use(dfg, cnt, inv)
        };
        !(hoisted(x, y, bx, by) || hoisted(y, x, by, bx))
    }

    fn pliron_tstmask(&mut self, wty: Type, nty: Type, k: u64, r: Value, s: Value) -> Option<u64> {
        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if !crate::pliron_aarch64_knob(&ON, "PLIRON_TSTMASK") {
            return None;
        }
        let (dfg, cnt) = (&self.ctx.func.dfg, &*self.ctx.orig_use_count);
        if !pliron_eclass_single_use(dfg, cnt, r) || !pliron_eclass_single_use(dfg, cnt, s) {
            return None;
        }
        if !wty.is_int() || !nty.is_int() || !matches!(wty.bits(), 32 | 64) {
            return None;
        }
        let (wb, nb) = (u64::from(wty.bits()), u64::from(nty.bits()));
        if nb >= wb || k >= wb {
            return None;
        }
        let low = (1u64 << nb) - 1;
        let wmask = if wb == 64 { u64::MAX } else { (1u64 << wb) - 1 };
        let mask = (low << k) & wmask;
        if crate::pliron_x64_target() && wb == 64 && mask > 0x7fff_ffff {
            return None;
        }
        Some(mask)
    }

    fn pliron_vnot_ones_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        crate::pliron_aarch64_knob(&ON, "PLIRON_VNOT")
    }

    fn pliron_vnot_ones(&mut self, c: Constant) -> bool {
        self.pliron_vnot_ones_on()
            && self.ctx.func.dfg.constants.get(c).as_slice().iter().all(|&b| b == 0xff)
    }

    fn pliron_negnot_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_NEGNOT").as_deref() != Ok("0"))
    }

    fn pliron_xorsel_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_XORSEL").as_deref() != Ok("0"))
    }

    fn pliron_band_negbool_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_BAND_NEGBOOL").as_deref() != Ok("0"))
    }

    fn pliron_rotvar_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_ROTVAR").as_deref() != Ok("0"))
    }

    fn pliron_rotvar_k_ok(&mut self, ty: Type, k: u64) -> bool {
        let b = u64::from(ty.bits());
        ty.is_int() && b <= 64 && (k & (b - 1)) == 0
    }

    /// PLIRON (`PLIRON_I128_CONST_SHIFT=1`, opt-in): constant-fold
    /// `ishl.i128` / `ushr.i128` of a constant value by a constant amount into
    /// `iconcat (iconst.i64 lo), (iconst.i64 hi)` so backends do not emit a
    /// 22-instruction runtime variable shift (`httparse` `1u128 << 11` / `15`).
    fn pliron_i128_const_shift_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_I128_CONST_SHIFT").as_deref() != Ok("0"))
    }

    /// PLIRON (`PLIRON_I128_BAND_UEXT`, default on, `=0` off): narrow
    /// `band.i128` with a zero-upper-64 operand (`uextend.i128` or
    /// `iconcat lo, 0`) to a 64-bit `band.i64`, and cancel matching
    /// zero-upper-64 `eq`/`ne` comparisons.
    fn pliron_i128_band_uext_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_I128_BAND_UEXT").as_deref() != Ok("0"))
    }

    fn pliron_i128_shl_half(&mut self, lo: u64, hi: u64, amt: u64, want_hi: bool) -> u64 {
        let v = (u128::from(hi) << 64) | u128::from(lo);
        let r = v << (amt & 127);
        if want_hi { (r >> 64) as u64 } else { r as u64 }
    }

    fn pliron_i128_ushr_half(&mut self, lo: u64, hi: u64, amt: u64, want_hi: bool) -> u64 {
        let v = (u128::from(hi) << 64) | u128::from(lo);
        let r = v >> (amt & 127);
        if want_hi { (r >> 64) as u64 } else { r as u64 }
    }

    fn pliron_mask_ty_u64(&mut self, ty: Type, v: u64) -> u64 {
        let b = ty.bits();
        if b >= 64 {
            v
        } else {
            v & ((1u64 << b) - 1)
        }
    }

    /// PLIRON (`PLIRON_SHIFT_NEG`, default on since 2026-12-26, `=0` off): fold
    /// modulo-width shift-count arithmetic `(K - y) -> -y`,
    /// `((K - a) - b) -> -(a + b)`, `(K + y) -> y` on wrapping shifts/rotates
    /// whenever `K` is a non-zero multiple of `ty.bits()`.
    fn pliron_shift_neg_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_SHIFT_NEG").as_deref() != Ok("0"))
    }

    fn pliron_shift_neg_k_ok(&mut self, ty: Type, k: u64) -> bool {
        let b = u64::from(ty.bits());
        ty.is_int() && b <= 64 && k != 0 && (k & (b - 1)) == 0
    }

    /// PLIRON (`PLIRON_BAND_EQ_BIT=1`, opt-in): canonicalize
    /// `(x & m) == m` / `(x & m) != m` to `(x & m) != 0` / `(x & m) == 0`
    /// whenever `m` is guaranteed to be a single bit (`2^k` or `1 << b`).
    fn pliron_band_eq_bit_const(&mut self, ty: Type, m: u64, n: u64) -> bool {
        pliron_band_eq_bit_enabled()
            && ty.is_int()
            && ty.bits() <= 64
            && m == n
            && m.count_ones() == 1
            && (ty.bits() == 64 || m < (1u64 << ty.bits()))
    }

    fn pliron_band_eq_bit_same(&mut self, a: Value, b: Value) -> bool {
        pliron_band_eq_bit_enabled() && a == b
    }

    fn pliron_mincmp_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_MINCMP").as_deref() != Ok("0"))
    }

    fn pliron_rules_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_EGRAPH_RULES").as_deref() != Ok("0"))
    }

    /// PLIRON: `PLIRON_FCMPFOLD` (default on, `=0` off), the `fcmpfold`
    /// rules of `opts/pliron.isle`. This vendored crate cannot link
    /// `pliron-cfg`, so keep the default in sync with `DEFAULT_ON` there.
    fn pliron_fcmpfold_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_FCMPFOLD").as_deref() != Ok("0"))
    }

    /// PLIRON: `PLIRON_FMUL1` (default on, `=0` off), the `fmul1` rules;
    /// keep in sync with `pliron-cfg`'s `DEFAULT_ON`.
    fn pliron_fmul1_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_FMUL1").as_deref() != Ok("0"))
    }

    /// PLIRON: `PLIRON_XREDUCE` (on by default since 2026-11-26;
    /// `=0` disables), the `xreduce` rules of
    /// `opts/pliron.isle`: `ireduce` leftovers of the packed-field
    /// deposit/extract chains sroa leaves in scalarized key code.
    fn pliron_xreduce_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_XREDUCE").as_deref() != Ok("0"))
    }

    fn pliron_add_const_push_ok(
        &mut self,
        ty: Type,
        inner: Value,
        x: Value,
        y: Value,
        k_imm: Imm64,
    ) -> bool {
        if !pliron_add_reassoc_dom_on() {
            return false;
        }
        if i32::try_from(self.i64_sextend_imm64(ty, k_imm)).is_err() {
            return false;
        }
        let dfg = &self.ctx.func.dfg;
        if !pliron_eclass_single_use(dfg, self.ctx.orig_use_count, inner)
            || pliron_eclass_has_iconst(dfg, x)
            || pliron_eclass_has_iconst(dfg, y)
        {
            return false;
        }
        let bx = self.ctx.available_block[x];
        let by = self.ctx.available_block[y];
        !(bx != by && self.ctx.domtree.block_dominates(bx, by))
    }

    /// PLIRON (`PLIRON_ADD_REASSOC_DOM`, default on, `=0` off): given a
    /// three-term non-constant sum `(a + b) + c` whose inner `iadd` is
    /// single-use, if `c` and one of `{a, b}` are both available in blocks
    /// strictly dominating the remaining inner term `w`, return `(u, v, w)`
    /// with `u.as_u32() <= v.as_u32()` so `(u + v)` hoists to the earlier
    /// dominator block and GVN-deduplicates across commuted probes.
    fn pliron_add_reassoc_dom(
        &mut self,
        inner: Value,
        a: Value,
        b: Value,
        c: Value,
    ) -> Option<ValueArray3> {
        if !pliron_add_reassoc_dom_on() {
            return None;
        }
        let dfg = &self.ctx.func.dfg;
        if !pliron_eclass_single_use(dfg, self.ctx.orig_use_count, inner)
            || pliron_eclass_has_iconst(dfg, a)
            || pliron_eclass_has_iconst(dfg, b)
            || pliron_eclass_has_iconst(dfg, c)
        {
            return None;
        }
        let avail = &self.ctx.available_block;
        let dom = self.ctx.domtree;
        let strict_dom = |x: Value, y: Value| -> bool {
            let bx = avail[x];
            let by = avail[y];
            bx != by && dom.block_dominates(bx, by)
        };
        let (mut u, mut v, w) = if strict_dom(a, b) && strict_dom(c, b) {
            (a, c, b)
        } else if strict_dom(b, a) && strict_dom(c, a) {
            (b, c, a)
        } else {
            return None;
        };
        if u.as_u32() > v.as_u32() {
            core::mem::swap(&mut u, &mut v);
        }
        Some([u, v, w])
    }

    fn pliron_select_zero_eq_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_SELECT_ZERO_EQ").as_deref() != Ok("0"))
    }

    fn pliron_bitmux_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_BITMUX").as_deref() != Ok("0"))
    }

    fn pliron_vselect_mask_on(&mut self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_VSELECT_MASK").as_deref() == Ok("1"))
    }

    fn pliron_memflags_le(&mut self) -> MemFlags {
        self.ctx
            .func
            .dfg
            .mem_flags
            .insert(MemFlagsData::new().with_endianness(Endianness::Little))
            .expect("MemFlagsSet overflow")
    }

    fn pliron_value_known_nonzero(&mut self, v: Value) -> bool {
        pliron_known_nonzero(&self.ctx.func.dfg, v, 3)
    }

    fn pliron_composite_known_nonzero(&mut self, v: Value) -> bool {
        let dfg = &self.ctx.func.dfg;
        !pliron_eclass_has_iconst(dfg, v) && pliron_known_nonzero(dfg, v, 3)
    }

    fn pliron_niche_select_arm_ok(&mut self, sel: Value, arm: Value) -> bool {
        let dfg = &self.ctx.func.dfg;
        pliron_eclass_single_use(dfg, self.ctx.orig_use_count, sel)
            && pliron_can_collapse_zero_select(dfg, self.ctx.orig_use_count, arm, 2)
    }

    /// `x << k` keeps no bit below `n` when the effective shift — the
    /// amount modulo the word width, CLIF's masking semantics — is at
    /// least `n`.
    fn pliron_ishl_clears(&mut self, n: u64, sbits: u64, k: u64) -> bool {
        sbits > 0 && n > 0 && n <= sbits && k % sbits >= n
    }

    /// `x & m` keeps no bit below `n` when `m` clears them all.
    fn pliron_band_clears(&mut self, n: u64, m: u64) -> bool {
        n > 0 && n < 64 && m & ((1u64 << n) - 1) == 0
    }

    /// `(x & m) | (y << k)` reads as `y` alone in `[k, k+n)` when `m`
    /// clears that window and it lies inside the `sbits`-wide word (a
    /// wider window would have lost `y`'s top bits at the `ishl`).
    fn pliron_field_clear(&mut self, n: u64, k: u64, m: u64, sbits: u64) -> bool {
        if n == 0 || k >= sbits || sbits > 64 || k + n > sbits {
            return false;
        }
        m & (((1u128 << n) - 1) << k) as u64 == 0
    }

    fn f32_cmp_fold(&mut self, cc: &FloatCC, a: Ieee32, b: Ieee32) -> u64 {
        pliron_fcmp(
            *cc,
            f64::from(f32::from_bits(a.bits())),
            f64::from(f32::from_bits(b.bits())),
        )
    }

    fn f64_cmp_fold(&mut self, cc: &FloatCC, a: Ieee64, b: Ieee64) -> u64 {
        pliron_fcmp(*cc, f64::from_bits(a.bits()), f64::from_bits(b.bits()))
    }

    fn imm64_addsub_imm(&mut self, ty: Type, imm: Imm64) -> Option<()> {
        let v = self.i64_sextend_imm64(ty, imm).unsigned_abs();
        (v <= 0xfff || (v & 0xfff == 0 && v <= 0xfff_000)).then_some(())
    }

    /// PLIRON: aarch64 logical-immediate encodability — the value must
    /// be a replicated `e`-bit pattern (`e` a power of two up to the
    /// type width) that is one cyclic run of set bits (a run of ones,
    /// possibly rotated). All-ones is unencodable; all-zero folds
    /// earlier. Vector and >64-bit types reject: their `band`/`bxor`
    /// with a materialized constant is never a single instruction.
    fn imm64_logic_imm(&mut self, ty: Type, imm: Imm64) -> Option<()> {
        if !ty.is_int() || ty.is_vector() || ty.bits() > 64 {
            return None;
        }
        let w = ty.bits();
        let v = if w == 64 {
            self.i64_sextend_imm64(ty, imm) as u64
        } else {
            (self.i64_sextend_imm64(ty, imm) as u64) & ((1u64 << w) - 1)
        };
        for e in [2u32, 4, 8, 16, 32, 64] {
            if e > w {
                break;
            }
            let (p, rep) = if e == 64 {
                (v, v)
            } else {
                let m = (1u64 << e) - 1;
                let p = v & m;
                // Replicate `p` across `w` bits.
                let mut rep = 0u64;
                for _ in 0..(w / e) {
                    rep = (rep << e) | p;
                }
                (p, rep)
            };
            if rep != v {
                continue;
            }
            // One cyclic run of set bits: exactly two 0<->1
            // transitions in the ring.
            let rot = if e == 64 {
                v.rotate_left(1)
            } else {
                let m = (1u64 << e) - 1;
                ((p << 1) & m) | (p >> (e - 1))
            };
            if (p ^ rot).count_ones() == 2 {
                return Some(());
            }
        }
        None
    }

    fn remat(&mut self, value: Value) -> Value {
        trace!("remat: {}", value);
        self.ctx.remat_values.insert(value);
        self.ctx.stats.remat += 1;
        value
    }

    fn subsume(&mut self, value: Value) -> Value {
        trace!("subsume: {}", value);
        self.ctx.subsume_values.insert(value);
        self.ctx.stats.subsume += 1;
        value
    }

    fn splat64(&mut self, val: u64) -> Constant {
        let val = u128::from(val);
        let val = val | (val << 64);
        let imm = V128Imm(val.to_le_bytes());
        self.ctx.func.dfg.constants.insert(imm.into())
    }

    fn scalar_to_vector_const64(&mut self, val: u64) -> Constant {
        let imm = V128Imm(u128::from(val).to_le_bytes());
        self.ctx.func.dfg.constants.insert(imm.into())
    }

    type sextend_maybe_etor_returns = MaybeUnaryEtorIter<'a, 'b, 'c>;
    fn sextend_maybe_etor(&mut self, value: Value, returns: &mut Self::sextend_maybe_etor_returns) {
        *returns = MaybeUnaryEtorIter::new(Opcode::Sextend, value);
    }

    type uextend_maybe_etor_returns = MaybeUnaryEtorIter<'a, 'b, 'c>;
    fn uextend_maybe_etor(&mut self, value: Value, returns: &mut Self::uextend_maybe_etor_returns) {
        *returns = MaybeUnaryEtorIter::new(Opcode::Uextend, value);
    }

    // NB: Cranelift's defined semantics for `fcvt_from_{s,u}int` match Rust's
    // own semantics for converting an integer to a float, so these are all
    // implemented with `as` conversions in Rust.
    fn f32_from_uint(&mut self, n: u64) -> Ieee32 {
        Ieee32::with_float(n as f32)
    }

    fn f64_from_uint(&mut self, n: u64) -> Ieee64 {
        Ieee64::with_float(n as f64)
    }

    fn f32_from_sint(&mut self, n: i64) -> Ieee32 {
        Ieee32::with_float(n as f32)
    }

    fn f64_from_sint(&mut self, n: i64) -> Ieee64 {
        Ieee64::with_float(n as f64)
    }

    fn u64_bswap16(&mut self, n: u64) -> u64 {
        (n as u16).swap_bytes() as u64
    }

    fn u64_bswap32(&mut self, n: u64) -> u64 {
        (n as u32).swap_bytes() as u64
    }

    fn u64_bswap64(&mut self, n: u64) -> u64 {
        n.swap_bytes()
    }

    fn ieee128_constant_extractor(&mut self, n: Constant) -> Option<Ieee128> {
        self.ctx.func.dfg.constants.get(n).try_into().ok()
    }

    fn ieee128_constant(&mut self, n: Ieee128) -> Constant {
        self.ctx.func.dfg.constants.insert(n.into())
    }

    fn div_const_magic_u32(&mut self, d: u32) -> generated_code::DivConstMagicU32 {
        let div_const::MU32 {
            mul_by,
            do_add,
            shift_by,
        } = div_const::magic_u32(d);
        generated_code::DivConstMagicU32::U32 {
            mul_by,
            do_add,
            shift_by: shift_by.try_into().unwrap(),
        }
    }

    fn div_const_magic_u64(&mut self, d: u64) -> generated_code::DivConstMagicU64 {
        let div_const::MU64 {
            mul_by,
            do_add,
            shift_by,
        } = div_const::magic_u64(d);
        generated_code::DivConstMagicU64::U64 {
            mul_by,
            do_add,
            shift_by: shift_by.try_into().unwrap(),
        }
    }

    fn div_const_magic_s32(&mut self, d: i32) -> generated_code::DivConstMagicS32 {
        let div_const::MS32 { mul_by, shift_by } = div_const::magic_s32(d);
        generated_code::DivConstMagicS32::S32 {
            mul_by,
            shift_by: shift_by.try_into().unwrap(),
        }
    }

    fn div_const_magic_s64(&mut self, d: i64) -> generated_code::DivConstMagicS64 {
        let div_const::MS64 { mul_by, shift_by } = div_const::magic_s64(d);
        generated_code::DivConstMagicS64::S64 {
            mul_by,
            shift_by: shift_by.try_into().unwrap(),
        }
    }
}

/// PLIRON: `fcmp cc, a, b` on two constants (f32 operands widened, which
/// is exact), with `FloatCC`'s semantics: an unordered pair satisfies
/// exactly the `Unordered*` codes, `Unordered` and `NotEqual`.
fn pliron_fcmp(cc: FloatCC, a: f64, b: f64) -> u64 {
    use core::cmp::Ordering::*;
    let o = a.partial_cmp(&b);
    u64::from(match cc {
        FloatCC::Ordered => o.is_some(),
        FloatCC::Unordered => o.is_none(),
        FloatCC::Equal => o == Some(Equal),
        FloatCC::NotEqual => o != Some(Equal),
        FloatCC::OrderedNotEqual => matches!(o, Some(Less | Greater)),
        FloatCC::UnorderedOrEqual => matches!(o, None | Some(Equal)),
        FloatCC::LessThan => o == Some(Less),
        FloatCC::LessThanOrEqual => matches!(o, Some(Less | Equal)),
        FloatCC::GreaterThan => o == Some(Greater),
        FloatCC::GreaterThanOrEqual => matches!(o, Some(Greater | Equal)),
        FloatCC::UnorderedOrLessThan => matches!(o, None | Some(Less)),
        FloatCC::UnorderedOrLessThanOrEqual => matches!(o, None | Some(Less | Equal)),
        FloatCC::UnorderedOrGreaterThan => matches!(o, None | Some(Greater)),
        FloatCC::UnorderedOrGreaterThanOrEqual => matches!(o, None | Some(Greater | Equal)),
    })
}

#[inline]
fn pliron_add_reassoc_dom_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_ADD_REASSOC_DOM").as_deref() != Ok("0"))
}

fn pliron_eclass_single_use(
    dfg: &crate::ir::DataFlowGraph,
    orig_use_count: &cranelift_entity::SecondaryMap<Value, u8>,
    root: Value,
) -> bool {
    let mut stack: SmallVec<[Value; 8]> = smallvec![root];
    let mut seen: SmallVec<[Value; 8]> = SmallVec::new();
    let mut total = 0u8;
    let mut budget = 16usize;
    while let Some(v) = stack.pop() {
        if budget == 0 {
            return false;
        }
        budget -= 1;
        if seen.contains(&v) {
            continue;
        }
        seen.push(v);
        total = total.saturating_add(orig_use_count[v]);
        if total > 1 {
            return false;
        }
        if let ValueDef::Union(x, y) = dfg.value_def(v) {
            stack.push(x);
            stack.push(y);
        }
    }
    true
}

fn pliron_eclass_has_zero_iconst(dfg: &crate::ir::DataFlowGraph, root: Value) -> bool {
    let ty = dfg.value_type(root);
    if !ty.is_int() || ty.bits() > 64 {
        return false;
    }
    let mask = if ty.bits() == 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    let mut stack: SmallVec<[Value; 8]> = smallvec![root];
    let mut budget = 8usize;
    while let Some(v) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        match dfg.value_def(v) {
            ValueDef::Union(x, y) => {
                stack.push(x);
                stack.push(y);
            }
            ValueDef::Result(inst, _) => {
                if let InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } = dfg.insts[inst]
                    && (imm.bits() as u64) & mask == 0
                {
                    return true;
                }
            }
            ValueDef::Param(..) => {}
        }
    }
    false
}

fn pliron_can_collapse_zero_select(
    dfg: &crate::ir::DataFlowGraph,
    orig_use_count: &cranelift_entity::SecondaryMap<Value, u8>,
    root: Value,
    depth: u8,
) -> bool {
    if !pliron_eclass_single_use(dfg, orig_use_count, root) {
        return false;
    }
    let mut stack: SmallVec<[Value; 8]> = smallvec![root];
    let mut budget = 8usize;
    while let Some(v) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        match dfg.value_def(v) {
            ValueDef::Union(x, y) => {
                stack.push(x);
                stack.push(y);
            }
            ValueDef::Result(inst, _) => {
                if let InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [_, x, y],
                } = dfg.insts[inst]
                {
                    let x_zero = pliron_eclass_has_zero_iconst(dfg, x);
                    let y_zero = pliron_eclass_has_zero_iconst(dfg, y);
                    let x_nz = !x_zero && pliron_known_nonzero(dfg, x, 3);
                    let y_nz = !y_zero && pliron_known_nonzero(dfg, y, 3);
                    if (x_zero && y_nz) || (x_nz && y_zero) {
                        return true;
                    }
                    if depth > 0
                        && ((y_nz
                            && pliron_can_collapse_zero_select(
                                dfg,
                                orig_use_count,
                                x,
                                depth - 1,
                            ))
                            || (x_nz
                                && pliron_can_collapse_zero_select(
                                    dfg,
                                    orig_use_count,
                                    y,
                                    depth - 1,
                                )))
                    {
                        return true;
                    }
                }
            }
            ValueDef::Param(..) => {}
        }
    }
    false
}

fn pliron_eclass_has_iconst(dfg: &crate::ir::DataFlowGraph, root: Value) -> bool {
    let mut stack: SmallVec<[Value; 8]> = smallvec![root];
    let mut budget = 8usize;
    while let Some(v) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        match dfg.value_def(v) {
            ValueDef::Union(x, y) => {
                stack.push(x);
                stack.push(y);
            }
            ValueDef::Result(inst, _) => {
                if matches!(
                    dfg.insts[inst],
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        ..
                    }
                ) {
                    return true;
                }
            }
            ValueDef::Param(..) => {}
        }
    }
    false
}

fn pliron_known_nonzero(dfg: &crate::ir::DataFlowGraph, root: Value, depth: u8) -> bool {
    let ty = dfg.value_type(root);
    if !ty.is_int() || ty.bits() > 64 {
        return false;
    }
    let mask = if ty.bits() == 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    let mut stack: SmallVec<[Value; 8]> = smallvec![root];
    let mut budget = 8usize;
    while let Some(v) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        match dfg.value_def(v) {
            ValueDef::Union(x, y) => {
                stack.push(x);
                stack.push(y);
            }
            ValueDef::Result(inst, _) => match dfg.insts[inst] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    if (imm.bits() as u64) & mask != 0 {
                        return true;
                    }
                }
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [_, x, y],
                } if depth > 0 => {
                    if pliron_known_nonzero(dfg, x, depth - 1)
                        && pliron_known_nonzero(dfg, y, depth - 1)
                    {
                        return true;
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Bor,
                    args: [x, y],
                } if depth > 0 => {
                    if pliron_known_nonzero(dfg, x, depth - 1)
                        || pliron_known_nonzero(dfg, y, depth - 1)
                    {
                        return true;
                    }
                }
                InstructionData::Unary {
                    opcode: Opcode::Uextend | Opcode::Sextend,
                    arg,
                } if depth > 0 => {
                    if pliron_known_nonzero(dfg, arg, depth - 1) {
                        return true;
                    }
                }
                _ => {}
            },
            ValueDef::Param(..) => {}
        }
    }
    false
}
