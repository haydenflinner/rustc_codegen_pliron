//! This module exposes the machine-specific backend definition pieces.
//!
//! The MachInst infrastructure is the compiler backend, from CLIF
//! (ir::Function) to machine code. The purpose of this infrastructure is, at a
//! high level, to do instruction selection/lowering (to machine instructions),
//! register allocation, and then perform all the fixups to branches, constant
//! data references, etc., needed to actually generate machine code.
//!
//! The container for machine instructions, at various stages of construction,
//! is the `VCode` struct. We refer to a sequence of machine instructions organized
//! into basic blocks as "vcode". This is short for "virtual-register code".
//!
//! The compilation pipeline, from an `ir::Function` (already optimized as much as
//! you like by machine-independent optimization passes) onward, is as follows.
//!
//! ```plain
//!
//!     ir::Function                (SSA IR, machine-independent opcodes)
//!         |
//!         |  [lower]
//!         |
//!     VCode<arch_backend::Inst>   (machine instructions:
//!         |                        - mostly virtual registers.
//!         |                        - cond branches in two-target form.
//!         |                        - branch targets are block indices.
//!         |                        - in-memory constants held by insns,
//!         |                          with unknown offsets.
//!         |                        - critical edges (actually all edges)
//!         |                          are split.)
//!         |
//!         | [regalloc --> `regalloc2::Output`; VCode is unchanged]
//!         |
//!         | [binary emission via MachBuffer]
//!         |
//!     Vec<u8>                     (machine code:
//!         |                        - two-dest branches resolved via
//!         |                          streaming branch resolution/simplification.
//!         |                        - regalloc `Allocation` results used directly
//!         |                          by instruction emission code.
//!         |                        - prologue and epilogue(s) built and emitted
//!         |                          directly during emission.
//!         |                        - SP-relative offsets resolved by tracking
//!         |                          EmitState.)
//!
//! ```

use crate::binemit::{Addend, CodeInfo, CodeOffset, Reloc};
use crate::ir::{
    self, DynamicStackSlot, Endianness, RelSourceLoc, StackSlot, TrapCode, Type,
    function::FunctionParameters,
};
use crate::isa::FunctionAlignment;
use crate::result::CodegenResult;
use crate::settings;
use crate::value_label::ValueLabelsRanges;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::fmt::Debug;
use core::num::NonZeroU8;
use cranelift_control::ControlPlane;
use cranelift_entity::PrimaryMap;
use regalloc2::{PReg, VReg};
use smallvec::{SmallVec, smallvec};

#[cfg(feature = "enable-serde")]
use serde_derive::{Deserialize, Serialize};

/// Guaranteed to use "natural alignment" for the given type.
const BIT_ALIGNED: u16 = 1 << 0;

/// A load that reads data in memory that does not change for the
/// duration of the function's execution.
const BIT_READONLY: u16 = 1 << 1;

/// Load multi-byte values from memory in a little-endian format.
const BIT_LITTLE_ENDIAN: u16 = 1 << 2;

/// Load multi-byte values from memory in a big-endian format.
const BIT_BIG_ENDIAN: u16 = 1 << 3;

/// A volatile access: it happens exactly as written (once, with its own width,
/// in order with other volatile accesses), even when its result is unused.
const BIT_VOLATILE: u16 = 1 << 4;

/// PLIRON: an `atomic_store` whose source ordering is `Monotonic` or
/// `Release` (not `SeqCst`). Keeps `Opcode::AtomicStore` intact through all
/// CLIF passes while allowing TSO targets (x86-64) to omit `mfence`.
const BIT_NO_FENCE: u16 = 1 << 5;

/// Trap code, if any, for this memory operation.
const MASK_TRAP_CODE: u16 = ((1 << TRAP_CODE_BITS) - 1) << TRAP_CODE_OFFSET;
const TRAP_CODE_BITS: u16 = 8;
const TRAP_CODE_OFFSET: u16 = 7;

/// Whether this memory operation may be freely moved by the optimizer.
const BIT_CAN_MOVE: u16 = 1 << 15;

/// Backend memory-operation flags.
///
/// These are the bit-packed flags that backends operate on directly.
///
/// Unlike [`ir::MemFlagsData`], this does not carry alias-region metadata.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct MachMemFlags {
    // Bit layout:
    //
    // - Bit 0: aligned
    // - Bit 1: readonly
    // - Bit 2: little-endian
    // - Bit 3: big-endian
    // - Bit 4: volatile
    // - Bit 5: no_fence (PLIRON: non-SeqCst atomic_store on TSO)
    // - Bit 6: unused
    // - Bits 7..14: trap code
    // - Bit 15: can_move
    bits: u16,
}

impl MachMemFlags {
    /// Create a new empty set of flags.
    pub const fn new() -> Self {
        Self { bits: 0 }.with_trap_code(Some(TrapCode::HEAP_OUT_OF_BOUNDS))
    }

    /// Create a set of flags representing an access from a "trusted" address.
    pub const fn trusted() -> Self {
        Self::new().with_notrap().with_aligned(true)
    }

    const fn read_bit(self, bit: u16) -> bool {
        self.bits & bit != 0
    }

    const fn with_bit(mut self, bit: u16, enabled: bool) -> Self {
        if enabled {
            self.bits |= bit;
        } else {
            self.bits &= !bit;
        }
        self
    }

    /// Return endianness of the memory access.
    pub const fn endianness(self, native_endianness: Endianness) -> Endianness {
        if self.read_bit(BIT_LITTLE_ENDIAN) {
            Endianness::Little
        } else if self.read_bit(BIT_BIG_ENDIAN) {
            Endianness::Big
        } else {
            native_endianness
        }
    }

    /// Return endianness of the memory access, if explicitly specified.
    pub const fn explicit_endianness(self) -> Option<Endianness> {
        if self.read_bit(BIT_LITTLE_ENDIAN) {
            Some(Endianness::Little)
        } else if self.read_bit(BIT_BIG_ENDIAN) {
            Some(Endianness::Big)
        } else {
            None
        }
    }

    /// Set endianness of the memory access, returning new flags.
    pub const fn with_endianness(self, endianness: Endianness) -> Self {
        let res = match endianness {
            Endianness::Little => self.with_bit(BIT_LITTLE_ENDIAN, true),
            Endianness::Big => self.with_bit(BIT_BIG_ENDIAN, true),
        };
        assert!(!(res.read_bit(BIT_LITTLE_ENDIAN) && res.read_bit(BIT_BIG_ENDIAN)));
        res
    }

    /// Test if this memory access cannot trap.
    pub const fn notrap(self) -> bool {
        self.trap_code().is_none()
    }

    /// Set these flags to indicate this access does not trap.
    pub const fn with_notrap(self) -> Self {
        self.with_trap_code(None)
    }

    /// Test if the `can_move` flag is set.
    pub const fn can_move(self) -> bool {
        self.read_bit(BIT_CAN_MOVE)
    }

    /// Set or clear the `can_move` flag, returning new flags.
    pub const fn with_can_move(self, enabled: bool) -> Self {
        self.with_bit(BIT_CAN_MOVE, enabled)
    }

    /// Test if the `aligned` flag is set.
    pub const fn aligned(self) -> bool {
        self.read_bit(BIT_ALIGNED)
    }

    /// Set or clear the `aligned` flag, returning new flags.
    pub const fn with_aligned(self, enabled: bool) -> Self {
        self.with_bit(BIT_ALIGNED, enabled)
    }

    /// Test if the `readonly` flag is set.
    pub const fn readonly(self) -> bool {
        self.read_bit(BIT_READONLY)
    }

    /// Set or clear the `readonly` flag, returning new flags.
    pub const fn with_readonly(self, enabled: bool) -> Self {
        self.with_bit(BIT_READONLY, enabled)
    }

    /// Test if the `volatile` flag is set.
    pub const fn volatile(self) -> bool {
        self.read_bit(BIT_VOLATILE)
    }

    /// Set or clear the `volatile` flag, returning new flags.
    pub const fn with_volatile(self, enabled: bool) -> Self {
        self.with_bit(BIT_VOLATILE, enabled)
    }

    /// Test if the `no_fence` flag is set.
    pub const fn no_fence(self) -> bool {
        self.read_bit(BIT_NO_FENCE)
    }

    /// Set or clear the `no_fence` flag, returning new flags.
    pub const fn with_no_fence(self, enabled: bool) -> Self {
        self.with_bit(BIT_NO_FENCE, enabled)
    }

    /// Get the trap code to report if this memory access traps.
    pub const fn trap_code(self) -> Option<TrapCode> {
        let byte = ((self.bits & MASK_TRAP_CODE) >> TRAP_CODE_OFFSET) as u8;
        match NonZeroU8::new(byte) {
            Some(code) => Some(TrapCode::from_raw(code)),
            None => None,
        }
    }

    /// Configures these flags with the specified trap code `code`.
    pub const fn with_trap_code(mut self, code: Option<TrapCode>) -> Self {
        let bits = match code {
            Some(code) => code.as_raw().get() as u16,
            None => 0,
        };
        self.bits &= !MASK_TRAP_CODE;
        self.bits |= bits << TRAP_CODE_OFFSET;
        self
    }
}

impl fmt::Display for MachMemFlags {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.trap_code() {
            None => write!(f, " notrap")?,
            Some(TrapCode::HEAP_OUT_OF_BOUNDS) => {}
            Some(t) => write!(f, " {t}")?,
        }
        if self.aligned() {
            write!(f, " aligned")?;
        }
        if self.readonly() {
            write!(f, " readonly")?;
        }
        if self.can_move() {
            write!(f, " can_move")?;
        }
        if self.volatile() {
            write!(f, " volatile")?;
        }
        if self.no_fence() {
            write!(f, " no_fence")?;
        }
        if self.read_bit(BIT_BIG_ENDIAN) {
            write!(f, " big")?;
        }
        if self.read_bit(BIT_LITTLE_ENDIAN) {
            write!(f, " little")?;
        }
        Ok(())
    }
}

#[macro_use]
pub mod isle;

pub mod lower;
pub use lower::*;
pub mod vcode;
pub use vcode::*;
pub mod compile;
pub use compile::*;
pub mod blockorder;
/// PLIRON: chain-based block placement (`PLIRON_PLACE=1`).
pub mod placement;
pub use blockorder::*;
pub mod abi;
pub use abi::*;
pub mod buffer;
pub use buffer::*;
pub mod helpers;
pub use helpers::*;
pub mod valueregs;
pub use reg::*;
pub use valueregs::*;
pub mod reg;

/// PLIRON (`PLIRON_EDGEMERGE_INST=1`): canonical exact key for a pure,
/// side-effect-free, non-branching machine instruction in an edge block.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PlironEdgeInst {
    A64LoadGot(crate::ir::ExternalName, SmallVec<[regalloc2::Allocation; 2]>),
    A64LoadNear(crate::ir::ExternalName, i64, SmallVec<[regalloc2::Allocation; 2]>),
    A64MovWide(u8, u16, u8, u8, SmallVec<[regalloc2::Allocation; 2]>),
    A64MovK(u16, u8, u8, SmallVec<[regalloc2::Allocation; 2]>),
    A64Orr(u8, bool, bool, SmallVec<[regalloc2::Allocation; 3]>),
    A64Nop,
    X64LoadExt(crate::ir::ExternalName, i64, u8, SmallVec<[regalloc2::Allocation; 2]>),
    X64GprZeros(SmallVec<[regalloc2::Allocation; 2]>),
    X64XmmZeros(SmallVec<[regalloc2::Allocation; 2]>),
    X64MovImm(u8, u64, SmallVec<[regalloc2::Allocation; 2]>),
}

/// A machine instruction.
pub trait MachInst: Clone + Debug {
    /// The ABI machine spec for this `MachInst`.
    type ABIMachineSpec: ABIMachineSpec<I = Self>;

    /// Return the registers referenced by this machine instruction along with
    /// the modes of reference (use, def, modify).
    fn get_operands(&mut self, collector: &mut impl OperandVisitor);

    /// If this is a simple move, return the (source, destination) tuple of registers.
    fn is_move(&self) -> Option<(Writable<Reg>, Reg)>;

    /// PLIRON FLAGDUP: how this instruction interacts with the target's
    /// condition flags at emit time; see `FlagKind`. The default is
    /// `Other` (unknown flag effects), which makes the emit-time
    /// flag-recompute elision a no-op for targets that do not implement
    /// the query.
    fn flag_kind(&self) -> FlagKind {
        FlagKind::Other
    }

    /// PLIRON X64_ZERO_REUSE: real Int GPR fully zeroed by this instruction
    /// (with standard xor-zeroing flags: `ZF=1, CF=0, OF=0, SF=0, PF=1`).
    fn is_zero_def(&self) -> Option<PReg> {
        None
    }

    /// PLIRON X64_ZERO_REUSE: real Float XMM fully zeroed (flag-neutrally)
    /// by this instruction.
    fn is_xmm_zero_def(&self) -> Option<PReg> {
        None
    }

    /// PLIRON CLIF_UNDEF: zero-byte uninitialized register pseudo-def
    /// (`GprUninitializedValue`/`XmmUninitializedValue`).
    fn is_uninit_def(&self) -> bool {
        false
    }

    /// PLIRON X64_TWOADDR: summarize this instruction's condition-flag
    /// effect for a scan proving a producer's flags dead. The default is
    /// fully unknown, which conservatively prevents the transform.
    fn cond_flag_effect(&self) -> CondFlagEffect {
        CondFlagEffect::unknown()
    }

    /// PLIRON EDGEHOIST: the `(taken, not_taken)` labels of a
    /// two-target conditional branch, if this is one. Both edges carry
    /// their successor's blockparams; the emitter may hoist a pure
    /// edit block off the taken edge and retarget it.
    fn cond_br_targets(&self) -> Option<(MachLabel, MachLabel)> {
        None
    }

    /// PLIRON EDGEHOIST: retarget the taken label of a two-target
    /// conditional branch. Only called when `cond_br_targets` matched.
    fn set_cond_br_taken(&mut self, _taken: MachLabel) {}

    /// PLIRON EDGEHOIST: invert a conditional branch's sense and swap
    /// its targets (`b.cc T, F` becomes `b.!cc F, T`).
    fn invert_cond_br(&mut self) {}

    /// PLIRON EDGEHOIST: the target of an unconditional direct branch,
    /// if this is one.
    fn uncond_br_target(&self) -> Option<MachLabel> {
        None
    }

    /// PLIRON FLAGX: if this is a conditional branch on the target's
    /// flag register, the `(taken, not_taken)` labels plus the flag
    /// bits each edge proves, as `(mask, value)` pairs over the
    /// target's flag-bit numbering (x64: CF=1, ZF=2, SF=4, OF=8,
    /// PF=16). Used to propagate known flag state across a
    /// single-predecessor edge.
    fn flag_branch(&self) -> Option<FlagBranch> {
        None
    }

    /// PLIRON FLAGX: for a flag-reading conditional inst (cmov-class),
    /// evaluate its condition under the known flag bits `(mask, vals)`:
    /// `Some(outcome)` when the mask covers every flag the condition
    /// needs, `None` otherwise (or when this inst has no flag cc).
    fn flag_cc_eval(&self, _mask: u8, _vals: u8) -> Option<bool> {
        None
    }

    /// Is this a terminator (branch or ret)? If so, return its type
    /// (ret/uncond/cond) and target if applicable.
    fn is_term(&self) -> MachTerminator;

    /// Is this an unconditional trap?
    fn is_trap(&self) -> bool;

    /// Is this an "args" pseudoinst?
    fn is_args(&self) -> bool;

    /// Classify the type of call instruction this is.
    ///
    /// This enables more granular function type analysis and optimization.
    /// Returns `CallType::None` for non-call instructions, `CallType::Regular`
    /// for normal calls that return to the caller, and `CallType::TailCall`
    /// for tail calls that don't return to the caller.
    fn call_type(&self) -> CallType;

    /// PLIRON: FASTCC — for a tail call, the registers its callee may
    /// write, when known (see `VCode::pliron_written_regs`). `None`: not
    /// known, or not a tail call.
    fn pliron_tail_clobbers(&self) -> Option<regalloc2::PRegSet> {
        None
    }

    /// PLIRON (`PLIRON_A64_HALFCLOB`): registers a call clobbers only above
    /// their low 64 bits under the platform ABI (aarch64: `v8`-`v15`), so a
    /// value of at most 64 bits survives a call in them. Empty: none.
    fn pliron_call_half_clobbered() -> regalloc2::PRegSet {
        regalloc2::PRegSet::empty()
    }

    /// PLIRON (`PLIRON_EDGEMERGE_INST=1`): exact key for a pure,
    /// non-branching edge-block instruction. `None` excludes the inst.
    fn pliron_edge_inst_key(&self, _allocs: &[regalloc2::Allocation]) -> Option<PlironEdgeInst> {
        None
    }

    /// PLIRON: the trap code of an unconditional trap (`is_trap`), if the
    /// backend records one. Used to find `TrapCode::NORETURN_CALL` traps
    /// that emission may drop.
    fn trap_code(&self) -> Option<crate::ir::TrapCode> {
        None
    }

    /// PLIRON: if this is a `try_call` whose normal-return continuation is
    /// a lone `TrapCode::NORETURN_CALL` trap emitted inline after the call,
    /// mark it to emit nothing there instead and return true.
    fn elide_noreturn_continuation(&mut self) -> bool {
        false
    }

    /// PLIRON: the continuation label of a `try_call` whose normal-return
    /// destination is a lone `TrapCode::NORETURN_CALL` trap. That trap is
    /// emitted inline after the call (or elided), so the call never
    /// branches to the label: the edge is dead.
    fn noreturn_continuation(&self) -> Option<MachLabel> {
        None
    }

    /// Should this instruction's clobber-list be included in the
    /// clobber-set?
    fn is_included_in_clobbers(&self) -> bool;

    /// Does this instruction access memory?
    fn is_mem_access(&self) -> bool;

    /// Generate a move.
    fn gen_move(to_reg: Writable<Reg>, from_reg: Reg, ty: Type) -> Self;

    /// Generate a dummy instruction that will keep a value alive but
    /// has no other purpose.
    fn gen_dummy_use(reg: Reg) -> Self;

    /// Determine register class(es) to store the given Cranelift type, and the
    /// Cranelift type actually stored in the underlying register(s).  May return
    /// an error if the type isn't supported by this backend.
    ///
    /// If the type requires multiple registers, then the list of registers is
    /// returned in little-endian order.
    ///
    /// Note that the type actually stored in the register(s) may differ in the
    /// case that a value is split across registers: for example, on a 32-bit
    /// target, an I64 may be stored in two registers, each of which holds an
    /// I32. The actually-stored types are used only to inform the backend when
    /// generating spills and reloads for individual registers.
    fn rc_for_type(ty: &Type) -> CodegenResult<(&[RegClass], &[Type])>;

    /// Get an appropriate type that can fully hold a value in a given
    /// register class. This may not be the only type that maps to
    /// that class, but when used with `gen_move()` or the ABI trait's
    /// load/spill constructors, it should produce instruction(s) that
    /// move the entire register contents.
    fn canonical_type_for_rc(rc: RegClass) -> Type;

    /// Generate a jump to another target. Used during lowering of
    /// control flow.
    fn gen_jump(target: MachLabel) -> Self;

    /// PLIRON: materialize integer zero in one register with the
    /// backend's preferred single-instruction zero idiom. This is used
    /// to re-materialize zero block/call operands close to their use
    /// rather than forcing one shared zero vreg through regalloc copies.
    /// Backends without such a form return `None`.
    fn gen_zero(_ty: Type, _dst: Writable<Reg>) -> Option<Self> {
        None
    }

    /// PLIRON (`PLIRON_X64_ZERO_FLAGS`): if `self` is a flag-preserving
    /// zero-immediate move (x64 `movl $0, %dst`), return the compact
    /// flag-clobbering zero idiom (`xorl %dst, %dst`) for use when emission
    /// proves condition flags are dead.
    fn zero_mov_to_flag_clobber(&self) -> Option<Self> {
        None
    }

    /// PLIRON (`PLIRON_X64_ZERO_FLAGS`): if `self` is a flag-clobbering
    /// zero idiom (x64 `Inst::GprZeros` -> `xorl %dst, %dst`) on an allocated
    /// physical register, return `(dst_preg, flag_preserving_mov_zero)` so
    /// emission can preserve a live `PLIRON_FLAGDUP` compare across the zero.
    fn flag_clobber_zero_to_mov(&self) -> Option<(PReg, Self)> {
        None
    }

    /// PLIRON (`PLIRON_X64_ALU_ZF_FLAGS`): exact mask of condition-code bits
    /// this instruction reads, or `None` if unknown/unclassified (conservatively
    /// treated as reading all bits). Used when eliding a `Cmp` against a
    /// `FlagKind::SetsPartialCmp` producer.
    fn flag_reads_exact(&self) -> Option<u8> {
        None
    }

    /// PLIRON (`PLIRON_X64_ALU_ZF_FLAGS`): if `self` is a flag-clobbering
    /// add/sub (or `lea` that `emit_lea` would shrink to `add`) on an allocated
    /// physical register that can be emitted as a flag-preserving `lea` without
    /// changing its data effect, return `(dst_preg, lea_inst)`. The emitter
    /// sets `PLIRON_KEEP_LEA` around `lea_inst` so `emit_lea` keeps it as `lea`.
    fn flag_clobber_add_to_lea(&self) -> Option<(PReg, Self)> {
        None
    }

    /// PLIRON (`PLIRON_X64_CAS_FLAGS`): effect of an emitted instruction on
    /// the tracked CAS accumulator (`rax`) expected value.
    fn cas_acc_effect(&self, _tracked: Option<(PReg, CasAccVal)>) -> CasAccEffect {
        CasAccEffect::Clear
    }

    /// PLIRON (`PLIRON_X64_CAS_FLAGS`): returns whether a `FlagKind::Cmp`
    /// `(key, a, b)` matches a tracked CAS `ZF`-only state `(sk, sa, sb, vm)`
    /// (allowing symmetric operand order and `rm`/`mr` or `mi`/`mi_sxb` variants
    /// of the exact same width).
    fn cas_zf_cmp_matches(
        _sk: u64,
        _sa: PReg,
        _sb: PReg,
        _vm: u8,
        _key: u64,
        _a: PReg,
        _b: PReg,
    ) -> bool {
        false
    }

    /// PLIRON XZRFOLD: whether this instruction is a single-instruction
    /// integer-zero materialization whose result register the emission
    /// sweep may drop once every read of it has been rewritten to the
    /// architectural zero register (`orr xN, xzr, xzr` / `movz xN, #0`
    /// on aarch64). Any width: a 32-bit zero-def still leaves the whole
    /// 64-bit register zero on targets where the zero register reads as
    /// either width. Conservative default.
    fn pliron_zero_def(&self) -> bool {
        false
    }

    /// PLIRON XZRFOLD: the architectural integer zero register, if the
    /// target has one usable as the data operand of a plain integer
    /// store (aarch64 xzr). `None` where no such register exists (x64):
    /// the zero-store fold does not apply.
    fn pliron_zero_reg() -> Option<PReg> {
        None
    }

    /// PLIRON XZRFOLD: the data-operand register(s) of a plain integer
    /// store — one for `str`, two for `stp` — or `None` for anything
    /// else. Only forms whose data operand may be the architectural
    /// zero register with unchanged semantics: no atomics, no
    /// writeback/pre/post-index forms, no FP/vector stores. The value
    /// substitution is bit-exact (zero for zero), so memory flags do
    /// not affect validity. Post-regalloc scan use: the vreg(s) in the
    /// data fields, matched against operand vregs.
    fn pliron_int_store_data(&self) -> Option<(Reg, Option<Reg>)> {
        None
    }

    /// Generate a store of an immediate 64-bit integer to a register. Used by
    /// the control plane to generate random instructions.
    fn gen_imm_u64(_value: u64, _dst: Writable<Reg>) -> Option<Self> {
        None
    }

    /// Generate a store of an immediate 64-bit integer to a register. Used by
    /// the control plane to generate random instructions. The tmp register may
    /// be used by architectures which don't support writing immediate values to
    /// floating point registers directly.
    fn gen_imm_f64(_value: f64, _tmp: Writable<Reg>, _dst: Writable<Reg>) -> SmallVec<[Self; 2]> {
        SmallVec::new()
    }

    /// Generate a NOP. The `preferred_size` parameter allows the caller to
    /// request a NOP of that size, or as close to it as possible. The machine
    /// backend may return a NOP whose binary encoding is smaller than the
    /// preferred size, but must not return a NOP that is larger. However,
    /// the instruction must have a nonzero size if preferred_size is nonzero.
    fn gen_nop(preferred_size: usize) -> Self;

    /// The various kinds of NOP, with size, sorted in ascending-size
    /// order.
    fn gen_nop_units() -> Vec<Vec<u8>>;

    /// Align a basic block offset (from start of function).  By default, no
    /// alignment occurs.
    fn align_basic_block(offset: CodeOffset) -> CodeOffset {
        offset
    }

    /// PLIRON: a copy of this instruction writing `dst` instead, if it is
    /// a cheap, side-effect-free, single-instruction definition with no
    /// register inputs (a constant or a symbol address). Emission uses it
    /// to rematerialize a spilled value at a reload instead of loading it
    /// from its spill slot (regalloc2 cannot rematerialize).
    fn rematerialize(&self, _dst: Writable<Reg>) -> Option<Self> {
        None
    }

    /// PLIRON: whether a rematerializable def is cheap enough for the
    /// spill-*weight* discount (`PLIRON_RA2_REMATW` / `is_remat`). LLVM's
    /// `isTriviallyReMaterializable`, Go's rematerializeable, and GCC
    /// LRA all restrict this to constants / FP-relative forms — not GOT
    /// or near symbol loads (those are still rematted on reload via
    /// `rematerialize`, but must not look "free" to the allocator).
    /// Default off; backends that rematerialize override.
    fn rematerialize_cheap(&self) -> bool {
        false
    }

    /// PLIRON: whether this instruction can run before the callee saves
    /// and frame allocation (shrink-wrapping): it touches no stack slot,
    /// `sp`, `fp` or `lr`, and is not a call. Conservative default.
    fn pliron_frame_free(&self) -> bool {
        false
    }

    /// PLIRON: whether this ISA's `ReturnCall` emitter honors
    /// `vcode::PLIRON_SW_RETCALL_MODE` (skipping callee-save and/or
    /// frame-record teardown for tail calls outside shrink-wrapping's
    /// save region).
    fn pliron_supports_sw_retcall() -> bool {
        false
    }

    /// PLIRON: the size of every instruction when the encoding is fixed
    /// (aarch64: 4), so emission can estimate a loop's byte size from its
    /// instruction count. `None` for variable-length encodings.
    fn fixed_inst_size() -> Option<CodeOffset> {
        None
    }

    /// What is the worst-case instruction size emitted by this instruction type?
    fn worst_case_size() -> CodeOffset;

    /// Worst-case growth, in bytes, that emitting a single `MachInst`
    /// instruction may add to the `MachBuffer`'s pending-island state
    /// (constants, deferred traps, and worst-case veneers for new
    /// fixups).
    ///
    /// `MachBuffer` treats one instruction emission as the atomic
    /// "commit unit" and uses `worst_case_size() +
    /// worst_case_island_growth()` as the per-instruction lookahead
    /// bound when deciding whether to flush an island. Backends whose
    /// label-use kinds always have wide enough range that islands are
    /// never required may leave this at zero.
    fn worst_case_island_growth() -> CodeOffset;

    /// Is this a safepoint?
    fn is_safepoint(&self) -> bool;

    /// Generate an instruction that must appear at the beginning of a basic
    /// block, if any. Note that the return value must not be subject to
    /// register allocation.
    fn gen_block_start(
        _is_indirect_branch_target: bool,
        _is_forward_edge_cfi_enabled: bool,
    ) -> Option<Self> {
        None
    }

    /// Returns a description of the alignment required for functions for this
    /// architecture.
    fn function_alignment() -> FunctionAlignment;

    /// Is this a low-level, one-way branch, not meant for use in a
    /// VCode body? These instructions are meant to be used only when
    /// directly emitted, i.e. when `MachInst` is used as an assembler
    /// library.
    fn is_low_level_branch(&self) -> bool {
        false
    }

    /// A label-use kind: a type that describes the types of label references that
    /// can occur in an instruction.
    type LabelUse: MachInstLabelUse;

    /// Byte representation of a trap opcode which is inserted by `MachBuffer`
    /// during its `defer_trap` method.
    const TRAP_OPCODE: &'static [u8];
}

/// A descriptor of a label reference (use) in an instruction set.
pub trait MachInstLabelUse: Clone + Copy + Debug + Eq {
    /// Required alignment for any veneer. Usually the required instruction
    /// alignment (e.g., 4 for a RISC with 32-bit instructions, or 1 for x86).
    const ALIGN: CodeOffset;

    /// What is the maximum PC-relative range (positive)? E.g., if `1024`, a
    /// label-reference fixup at offset `x` is valid if the label resolves to `x
    /// + 1024`.
    fn max_pos_range(self) -> CodeOffset;
    /// What is the maximum PC-relative range (negative)? This is the absolute
    /// value; i.e., if `1024`, then a label-reference fixup at offset `x` is
    /// valid if the label resolves to `x - 1024`.
    fn max_neg_range(self) -> CodeOffset;
    /// What is the size of code-buffer slice this label-use needs to patch in
    /// the label's value?
    fn patch_size(self) -> CodeOffset;
    /// Perform a code-patch, given the offset into the buffer of this label use
    /// and the offset into the buffer of the label's definition.
    /// It is guaranteed that, given `delta = offset - label_offset`, we will
    /// have `offset >= -self.max_neg_range()` and `offset <=
    /// self.max_pos_range()`.
    fn patch(self, buffer: &mut [u8], use_offset: CodeOffset, label_offset: CodeOffset);
    /// Can the label-use be patched to a veneer that supports a longer range?
    /// Usually valid for jumps (a short-range jump can jump to a longer-range
    /// jump), but not for e.g. constant pool references, because the constant
    /// load would require different code (one more level of indirection).
    fn supports_veneer(self) -> bool;
    /// How many bytes are needed for a veneer?
    fn veneer_size(self) -> CodeOffset;
    /// What's the largest possible veneer that may be generated?
    fn worst_case_veneer_size() -> CodeOffset;
    /// Generate a veneer. The given code-buffer slice is `self.veneer_size()`
    /// bytes long at offset `veneer_offset` in the buffer. The original
    /// label-use will be patched to refer to this veneer's offset.  A new
    /// (offset, LabelUse) is returned that allows the veneer to use the actual
    /// label. For veneers to work properly, it is expected that the new veneer
    /// has a larger range; on most platforms this probably means either a
    /// "long-range jump" (e.g., on ARM, the 26-bit form), or if already at that
    /// stage, a jump that supports a full 32-bit range, for example.
    fn generate_veneer(self, buffer: &mut [u8], veneer_offset: CodeOffset) -> (CodeOffset, Self);

    /// Returns the corresponding label-use for the relocation specified.
    ///
    /// This returns `None` if the relocation doesn't have a corresponding
    /// representation for the target architecture.
    fn from_reloc(reloc: Reloc, addend: Addend) -> Option<Self>;

    /// PLIRON: if this label-use is a relaxable long branch (x64 `jmp rel32` or
    /// `jcc rel32`), return its branch kind so `MachBuffer::finish` can shrink
    /// in-range branches to 2-byte `rel8` encodings.
    fn short_branch_kind(self) -> Option<ShortBranchKind> {
        None
    }

    /// PLIRON: the corresponding 1-byte `rel8` label-use after shrinking.
    fn to_short_rel8(self) -> Option<Self> {
        None
    }
}

/// PLIRON: branch encoding families eligible for `MachBuffer` short-branch
/// relaxation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortBranchKind {
    /// x86-64 `E9 rel32` (5 B) -> `EB rel8` (2 B), shrinks by 3 B.
    X64Jmp,
    /// x86-64 `0F 8x rel32` (6 B) -> `7x rel8` (2 B), shrinks by 4 B.
    X64Jcc,
}

/// PLIRON FLAGDUP: how an instruction interacts with the target's
/// condition flags at emit time. `VCode::emit` uses this to elide a
/// compare/test whose identical flag state is still live: the compare
/// was emitted earlier in the block, only flag-preserving insts
/// intervened, and none of its operand pregs were rewritten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagKind {
    /// Establishes the condition flags by comparing operands identified
    /// by `key` (which encodes the operation's form and any immediates)
    /// over the operand pregs `a` and `b` (`a == b` for one-operand
    /// forms). A later `Cmp` with the same `key` and unchanged `a`/`b`
    /// recomputes these exact flags and may be elided.
    Cmp { key: u64, a: PReg, b: PReg },
    /// Side-effecting instruction (e.g. aarch64 `AtomicCASLoop`) that
    /// leaves the condition flags equal to `Cmp { key, a, b }` on exit,
    /// but must NEVER itself be elided as a duplicate compare.
    SetsCmp { key: u64, a: PReg, b: PReg },
    /// Side-effecting instruction (e.g. x64 `add`/`sub`, or `lea` shrunk to
    /// `add` by `emit_lea`) that leaves ONLY the condition-code bits in
    /// `valid_mask` (e.g. `ZF | SF | PF`) equal to `Cmp { key, a, b }`,
    /// while other flags (`CF`, `OF`) differ from `Cmp`. Must NEVER itself be
    /// elided; a subsequent `Cmp` may only be elided against it when every
    /// reachable flag reader before the remaining flags are overwritten reads
    /// strictly within `valid_mask`.
    SetsPartialCmp {
        key: u64,
        a: PReg,
        b: PReg,
        valid_mask: u8,
    },
    /// Provably does not write condition flags (moves, loads, lea,
    /// cmov, setcc, nops, ...). It may still rewrite a compare's
    /// operand pregs, which the emitter checks separately.
    Neutral,
    /// May write flags (arithmetic, unmodelled cmp/test forms) or makes
    /// flag state unknowable (calls, block boundaries, terminators).
    /// Conservatively the default for every target and inst.
    Other,
}

/// PLIRON (`PLIRON_X64_CAS_FLAGS`): tracked expected value sitting in the CAS
/// accumulator register (`rax`) before `lock cmpxchg`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CasAccVal {
    /// Full-width copy from another GPR.
    Reg(PReg),
    /// Known 64-bit constant bit pattern.
    Imm(u64),
}

/// PLIRON (`PLIRON_X64_CAS_FLAGS`): effect of an emitted instruction on the
/// tracked CAS accumulator (`rax`) expected-value state.
#[derive(Clone, Copy, Debug)]
pub enum CasAccEffect {
    /// Writes neither the accumulator nor the tracked source register.
    Keep,
    /// Sets `acc` to a copy of `src`.
    SetReg(PReg, PReg),
    /// Sets `acc` to a known 64-bit constant bit pattern.
    SetImm(PReg, u64),
    /// Executes `lock cmpxchg` on `acc`: sets `ZF = (old == expected)`.
    Cas {
        acc: PReg,
        cmp_rm: u64,
        test_tag: u64,
        cmp_mi: u64,
        valid_mask: u8,
        width_bytes: u8,
    },
    /// Clobbers `acc` or tracked `src`, or has unknown register effects.
    Clear,
}

/// PLIRON X64_TWOADDR: a conservative summary of how an instruction
/// affects condition-code bits, for a bounded scan that proves a
/// producer's flags dead. Bit numbering is target-specific (x64 uses
/// CF=1, ZF=2, SF=4, OF=8, PF=16, matching `FlagBranch`).
///
/// `writes` is deliberately an under-approximation: a bit may be set
/// there only when the instruction is known to overwrite/clobber it on
/// every execution. `reads` is an over-approximation. `unknown` means
/// the instruction was not classified and the scan must stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CondFlagEffect {
    /// Bits in the target's condition-code representation.
    pub valid: u8,
    /// Condition-code bits this instruction may read.
    pub reads: u8,
    /// Condition-code bits this instruction definitely overwrites.
    pub writes: u8,
    /// Whether the instruction's flag behavior is unknown.
    pub unknown: bool,
}

impl CondFlagEffect {
    /// A fully unclassified instruction.
    pub const fn unknown() -> Self {
        Self {
            valid: 0,
            reads: 0,
            writes: 0,
            unknown: true,
        }
    }

    /// A classified instruction over the target-valid bits `valid`.
    pub const fn classified(valid: u8, reads: u8, writes: u8) -> Self {
        Self {
            valid,
            reads,
            writes,
            unknown: false,
        }
    }
}

/// PLIRON FLAGX: a flag-register conditional branch and the flag bits
/// each of its outgoing edges proves, as `(mask, value)` pairs (x64
/// bits: CF=1, ZF=2, SF=4, OF=8, PF=16). A successor entered through
/// `taken` has `taken_bits` proven; through `not_taken`, `fall_bits`.
#[derive(Clone, Copy, Debug)]
pub struct FlagBranch {
    /// The branch-taken target.
    pub taken: MachLabel,
    /// The fallthrough/not-taken target.
    pub not_taken: MachLabel,
    /// `(mask, value)` flag bits proven on the taken edge.
    pub taken_bits: (u8, u8),
    /// `(mask, value)` flag bits proven on the not-taken edge.
    pub fall_bits: (u8, u8),
}

/// Classification of call instruction types for granular analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallType {
    /// Not a call instruction.
    None,
    /// Regular call that returns to the caller.
    Regular,
    /// Tail call that doesn't return to the caller.
    TailCall,
}

/// Function classification based on call patterns.
///
/// This enum classifies functions based on their calling behavior to enable
/// targeted optimizations. Functions are categorized as:
/// - `None`: No calls at all (can use simplified calling conventions)
/// - `TailOnly`: Only tail calls (may skip frame setup in some cases)
/// - `Regular`: Has regular calls (requires full calling convention support)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FunctionCalls {
    /// Function makes no calls at all.
    #[default]
    None,
    /// Function only makes tail calls (no regular calls).
    TailOnly,
    /// Function makes at least one regular call (may also have tail calls).
    Regular,
}

impl FunctionCalls {
    /// Update the function classification based on a new call instruction.
    ///
    /// This method implements the merge logic for accumulating call patterns:
    /// - Any regular call makes the function Regular
    /// - Tail calls upgrade None to TailOnly
    /// - Regular always stays Regular
    pub fn update(&mut self, call_type: CallType) {
        *self = match (*self, call_type) {
            // No call instruction - state unchanged
            (current, CallType::None) => current,
            // Regular call always results in Regular classification
            (_, CallType::Regular) => FunctionCalls::Regular,
            // Tail call: None becomes TailOnly, others unchanged
            (FunctionCalls::None, CallType::TailCall) => FunctionCalls::TailOnly,
            (current, CallType::TailCall) => current,
        };
    }
}

/// Describes a block terminator (not call) in the VCode.
///
/// Actual targets are not included: the single-source-of-truth for
/// those is the VCode itself, which holds, for each block, successors
/// and outgoing branch args per successor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachTerminator {
    /// Not a terminator.
    None,
    /// A return instruction.
    Ret,
    /// A tail call.
    RetCall,
    /// A branch.
    Branch,
}

/// A trait describing the ability to encode a MachInst into binary machine code.
pub trait MachInstEmit: MachInst {
    /// Persistent state carried across `emit` invocations.
    type State: MachInstEmitState<Self>;

    /// Constant information used in `emit` invocations.
    type Info;

    /// Emit the instruction.
    fn emit(&self, code: &mut MachBuffer<Self>, info: &Self::Info, state: &mut Self::State);

    /// Pretty-print the instruction.
    fn pretty_print_inst(&self, state: &mut Self::State) -> String;

    /// PLIRON: whether this ISA implements `fold_reload_operand`.
    const SUPPORTS_RELOADFOLD: bool = false;

    /// PLIRON: whether `fuse_with_next` pairs spill/reload edits
    /// (`PLIRON_EDITPAIR_SORT` sorts their runs only then).
    const PLIRON_PAIRS_EDITS: bool = false;

    /// PLIRON x64 reload folding: rewrite the read-only register operand
    /// currently allocated to `reg` into the spill slot at `spill_offset`
    /// (a `StackAMode::SpillSlot` offset). Called after register allocation;
    /// implementations must return false without mutation unless the operand
    /// is the instruction's only use of `reg`, is read-only, and the instruction
    /// does not already have a memory operand.
    fn fold_reload_operand(&mut self, _reg: Reg, _spill_offset: i32) -> bool {
        false
    }

    /// Attempt to fuse this instruction with a following instruction
    /// into a single instruction (e.g., an `ldp`/`stp` register pair).
    /// Called during emission with lookahead; both instructions carry
    /// allocated registers at that point. On `Some`, the caller replaces
    /// this instruction with the result and squashes the partner to a
    /// zero-size nop. `state` gives access to the finalized frame
    /// layout so virtual stack addressing modes can be resolved to
    /// concrete `[sp/fp + imm]` offsets.
    fn fuse_with_next(&self, _next: &Self, _state: &Self::State) -> Option<Self> {
        None
    }

    /// PLIRON X64_TWOADDR: attempt to replace a register-allocation copy
    /// (`self`) plus the following two-address arithmetic instruction
    /// (`next`) with one three-address instruction. Both instructions
    /// carry allocated registers. The caller first proves that any flags
    /// written by `next` are dead within the block, so implementations
    /// only need to recognize the dataflow shape.
    fn fuse_ra_move_with_next(&self, _next: &Self, _state: &Self::State) -> Option<Self> {
        None
    }

    /// Whether a pair-fused load/store may be emitted before this
    /// instruction — pure register dataflow with no memory access,
    /// control flow, trap, call or other hidden state. Register
    /// read/write hazards are checked separately by the caller.
    fn pair_fusion_crossable(&self) -> bool {
        false
    }

    /// If this is a load/store on a signed-offset register base,
    /// return `(base, byte_offset, access_ty)` describing the memory
    /// access a post-indexed rewrite would replace.
    fn mem_signed_offset(&self) -> Option<(Reg, i64, Type)> {
        None
    }

    /// Whether `wb` bytes is encodable as this instruction's post-index
    /// writeback immediate.
    fn post_index_imm_ok(&self, _wb: i64) -> bool {
        false
    }

    /// Rewrite this instruction to access `[base]` and write back
    /// `base + wb` bytes (post-indexed addressing). `wb` must have been
    /// validated by the caller.
    fn set_post_index(&mut self, _wb: i64) {}

    /// PLIRON: whether this load/store (a `mem_signed_offset` access)
    /// can be re-addressed to `[base + off]` with no helper
    /// instructions — the post-index sweep runs after register
    /// allocation, so an offset that would need a scratch register is
    /// refused.
    fn mem_offset_ok(&self, _off: i64) -> bool {
        false
    }

    /// PLIRON: re-address this load/store to `[base + off]`. `off` must
    /// have passed `mem_offset_ok`.
    fn set_mem_offset(&mut self, _off: i64) {}

    /// PLIRON: re-address this load/store to `[new_base + off]`, changing
    /// the base register as well as the immediate. `off` must have passed
    /// `mem_offset_ok`.
    fn set_mem_base_offset(&mut self, _new_base: Reg, _off: i64) {}

    /// If this instruction is `add rd, rn, #imm` with `rd == rn`,
    /// return `(rn, imm)`.
    fn self_add_imm(&self) -> Option<(Reg, i64)> {
        None
    }

    /// PLIRON: if this instruction is a 64-bit `sub rd, rn, #imm` with
    /// `rd != rn` and no flags result, return `(rd, rn, imm)`.
    fn sub_imm(&self) -> Option<(Reg, Reg, i64)> {
        None
    }

    /// PLIRON: this instruction computes a value whose flags a later
    /// instruction might recompute (see `flag_twin`).
    fn flag_twin_candidate(&self) -> bool {
        false
    }

    /// PLIRON: if `later` sets exactly the flags this instruction's
    /// operation would set, on the same operands, and writes no
    /// register, the flag-setting form of this instruction (which then
    /// replaces both). Register hazards are checked by the caller.
    fn flag_twin(&self, _later: &Self) -> Option<Self> {
        None
    }

    /// PLIRON: if this instruction is `madd rd, a, b, c` (the
    /// `iadd (imul a, b), c` fusion), return `(a, b, c)` — the
    /// multiplicands and the addend — for the madd+carry twin.
    fn madd_mul_operands(&self) -> Option<(Reg, Reg, Reg)> {
        None
    }

    /// PLIRON: if this instruction is `mul rd, a, b` with `{a, b} ==
    /// {rn, rm}` (either order), return `rd` — for the madd+carry twin.
    fn mul_def_with_operands(&self, _rn: Reg, _rm: Reg) -> Option<Reg> {
        None
    }

    /// PLIRON: this is `madd rd, a, b, c` and `later` is
    /// `cmn {mulres, c}` where `mulres`'s def is a `mul` on the same
    /// multiplicands (the caller proves both): `adds rd, mulres, c`
    /// computes the same sum and the same flags the `cmn` set.
    fn flag_twin_madd(&self, _later: &Self, _mulres: Reg) -> Option<Self> {
        None
    }

    /// PLIRON: this instruction is a conditional branch or conditional
    /// trap that tests a register for zero/nonzero (`cbz`/`cbnz`-family
    /// — the shape a materialized flag takes when nothing keeps the
    /// machine condition). Return the tested register.
    fn flag_tested_reg(&self) -> Option<Reg> {
        None
    }

    /// PLIRON: `self` is a `flag_tested_reg` branch/trap and `cs` is
    /// `rd = cset{,m} cc` (a flag materialized into a register) whose
    /// `rd` is exactly the tested register: return the form that tests
    /// the machine condition directly (`b.cc` / conditional trap on
    /// `cc`, inverted where the register test was). The caller proves
    /// nzcv survives unchanged from `cs` to `self`.
    fn flag_test_on_cset(&self, _cs: &Self) -> Option<Self> {
        None
    }

    /// PLIRON: this instruction is a conditional branch or conditional
    /// trap that tests the target's condition flags directly (`b.cc`).
    fn flag_cc_branch(&self) -> bool {
        false
    }

    /// PLIRON: this instruction sets the condition flags by testing a
    /// register for nonzero-ness (`tst`/`cmp #0` forms): return the
    /// tested register. The produced Z flag is `reg == 0`.
    fn flag_zero_test(&self) -> Option<Reg> {
        None
    }

    /// PLIRON: `self` is a `flag_cc_branch`, `s` is a `flag_zero_test`
    /// of `cs`'s dest where `cs` is `rd = cset{,m} cc`: return the
    /// branch that tests `cc` directly — the zero test and the
    /// materialization collapse into the flag `cs` sampled. The caller
    /// proves nothing on (cs, branch) writes flags besides `s` and
    /// that `rd` still holds `cs`'s value.
    fn flag_branch_cset_fuse(&self, _s: &Self, _cs: &Self) -> Option<Self> {
        None
    }

    /// PLIRON: this instruction neither reads nor writes the condition
    /// flags, and has no control flow (conservative: `false`).
    fn nzcv_free(&self) -> bool {
        false
    }
}

/// A trait describing the emission state carried between MachInsts when
/// emitting a function body.
pub trait MachInstEmitState<I: VCodeInst>: Default + Clone + Debug {
    /// Create a new emission state given the ABI object.
    fn new(abi: &Callee<I::ABIMachineSpec>, ctrl_plane: ControlPlane) -> Self;

    /// Update the emission state before emitting an instruction that is a
    /// safepoint.
    fn pre_safepoint(&mut self, user_stack_map: Option<ir::UserStackMap>);

    /// The emission state holds ownership of a control plane, so it doesn't
    /// have to be passed around explicitly too much. `ctrl_plane_mut` may
    /// be used if temporary access to the control plane is needed by some
    /// other function that doesn't have access to the emission state.
    fn ctrl_plane_mut(&mut self) -> &mut ControlPlane;

    /// Used to continue using a control plane after the emission state is
    /// not needed anymore.
    fn take_ctrl_plane(self) -> ControlPlane;

    /// A hook that triggers when first emitting a new block.
    /// It is guaranteed to be called before any instructions are emitted.
    fn on_new_block(&mut self) {}

    /// A hook called immediately after emitting an instruction.
    fn on_inst_emitted(&mut self, _inst: &I) {}

    /// The [`FrameLayout`] for the function currently being compiled.
    fn frame_layout(&self) -> &FrameLayout;
}

/// The result of a `MachBackend::compile_function()` call. Contains machine
/// code (as bytes) and a disassembly, if requested.
#[derive(PartialEq, Debug, Clone)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct CompiledCode {
    /// Machine code.
    pub buffer: MachBufferFinalized,
    /// Disassembly, if requested.
    pub vcode: Option<String>,
    /// Debug info: value labels to registers/stackslots at code offsets.
    pub value_labels_ranges: ValueLabelsRanges,
    /// Basic-block layout info: block start offsets.
    ///
    /// This info is generated only if the `machine_code_cfg_info`
    /// flag is set.
    pub bb_starts: Vec<CodeOffset>,
    /// Basic-block layout info: block edges. Each edge is `(from,
    /// to)`, where `from` and `to` are basic-block start offsets of
    /// the respective blocks.
    ///
    /// This info is generated only if the `machine_code_cfg_info`
    /// flag is set.
    pub bb_edges: Vec<(CodeOffset, CodeOffset)>,
}

/// Result of compiling a `FunctionStencil`, before applying `FunctionParameters` onto it.
///
/// Only used internally, in a transient manner, for the incremental compilation cache.
#[derive(PartialEq, Debug, Clone)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct CompiledCodeStencil(pub(crate) CompiledCode);

impl CompiledCodeStencil {
    /// Apply function parameters to finalize a stencil into its final form.
    pub fn apply_params(mut self, params: &FunctionParameters) -> CompiledCode {
        self.0.buffer.apply_base_srcloc(params.base_srcloc());
        self.0
    }
}

impl CompiledCode {
    /// Get a `CodeInfo` describing section sizes from this compilation result.
    pub fn code_info(&self) -> CodeInfo {
        CodeInfo {
            total_size: self.buffer.total_size(),
        }
    }

    /// Returns a reference to the machine code generated for this function compilation.
    pub fn code_buffer(&self) -> &[u8] {
        self.buffer.data()
    }

    /// Get the disassembly of the buffer, using the given capstone context.
    #[cfg(feature = "disas")]
    pub fn disassemble(
        &self,
        params: Option<&crate::ir::function::FunctionParameters>,
        cs: &capstone::Capstone,
    ) -> Result<String, anyhow::Error> {
        use core::fmt::Write;

        let mut buf = String::new();

        let relocs = self.buffer.relocs();
        let traps = self.buffer.traps();
        let mut patchables = self.buffer.patchable_call_sites().peekable();

        // Normalize the block starts to include an initial block of offset 0.
        let mut block_starts = Vec::new();
        if self.bb_starts.first().copied() != Some(0) {
            block_starts.push(0);
        }
        block_starts.extend_from_slice(&self.bb_starts);
        block_starts.push(self.buffer.data().len() as u32);

        // Iterate over block regions, to ensure that we always produce block labels
        for (n, (&start, &end)) in block_starts
            .iter()
            .zip(block_starts.iter().skip(1))
            .enumerate()
        {
            writeln!(buf, "block{n}: ; offset 0x{start:x}")?;

            let buffer = &self.buffer.data()[start as usize..end as usize];
            let insns = cs.disasm_all(buffer, start as u64).map_err(map_caperr)?;
            for i in insns.iter() {
                write!(buf, "  ")?;

                let op_str = i.op_str().unwrap_or("");
                if let Some(s) = i.mnemonic() {
                    write!(buf, "{s}")?;
                    if !op_str.is_empty() {
                        write!(buf, " ")?;
                    }
                }

                write!(buf, "{op_str}")?;

                let end = i.address() + i.bytes().len() as u64;
                let contains = |off| i.address() <= off && off < end;

                for reloc in relocs.iter().filter(|reloc| contains(reloc.offset as u64)) {
                    write!(
                        buf,
                        " ; reloc_external {} {} {}",
                        reloc.kind,
                        reloc.target.display(params),
                        reloc.addend,
                    )?;
                }

                if let Some(trap) = traps.iter().find(|trap| contains(trap.offset as u64)) {
                    write!(buf, " ; trap: {}", trap.code)?;
                }

                if let Some(patchable) = patchables.peek()
                    && patchable.ret_addr == end as u32
                {
                    write!(
                        buf,
                        " ; patchable call: NOP out last {} bytes",
                        patchable.len
                    )?;
                    patchables.next();
                }

                writeln!(buf)?;
            }

            // `disasm_all` stops at the first instruction it cannot decode and
            // reports success rather than an error, so without this the rest of
            // the block would silently vanish from the listing. That matters
            // most for `precise-output` filetests, whose expectations would
            // then assert nothing at all about those bytes. Print them as
            // `.byte` directives instead, the same form capstone itself
            // produces for undecodable s390x instructions.
            let decoded: usize = insns.iter().map(|i| i.bytes().len()).sum();
            for (chunk_idx, chunk) in buffer[decoded..].chunks(8).enumerate() {
                let addr = start as u64 + decoded as u64 + (chunk_idx * 8) as u64;
                let chunk_end = addr + chunk.len() as u64;
                let contains = |off| addr <= off && off < chunk_end;

                write!(buf, "  .byte ")?;
                for (i, byte) in chunk.iter().enumerate() {
                    if i > 0 {
                        write!(buf, ", ")?;
                    }
                    write!(buf, "{byte:#04x}")?;
                }

                for reloc in relocs.iter().filter(|reloc| contains(reloc.offset as u64)) {
                    write!(
                        buf,
                        " ; reloc_external {} {} {}",
                        reloc.kind,
                        reloc.target.display(params),
                        reloc.addend,
                    )?;
                }

                if let Some(trap) = traps.iter().find(|trap| contains(trap.offset as u64)) {
                    write!(buf, " ; trap: {}", trap.code)?;
                }

                writeln!(buf)?;
            }
        }

        return Ok(buf);

        fn map_caperr(err: capstone::Error) -> anyhow::Error {
            anyhow::format_err!("{err}")
        }
    }

    /// If available, return information about the code layout in the
    /// final machine code: the offsets (in bytes) of each basic-block
    /// start, and all basic-block edges.
    pub fn get_code_bb_layout(&self) -> (Vec<usize>, Vec<(usize, usize)>) {
        (
            self.bb_starts.iter().map(|&off| off as usize).collect(),
            self.bb_edges
                .iter()
                .map(|&(from, to)| (from as usize, to as usize))
                .collect(),
        )
    }

    /// Creates unwind information for the function.
    ///
    /// Returns `None` if the function has no unwind information.
    #[cfg(feature = "unwind")]
    pub fn create_unwind_info(
        &self,
        isa: &dyn crate::isa::TargetIsa,
    ) -> CodegenResult<Option<crate::isa::unwind::UnwindInfo>> {
        use crate::isa::unwind::UnwindInfoKind;
        let unwind_info_kind = match isa.triple().operating_system {
            target_lexicon::OperatingSystem::Windows => UnwindInfoKind::Windows,
            _ => UnwindInfoKind::SystemV,
        };
        self.create_unwind_info_of_kind(isa, unwind_info_kind)
    }

    /// Creates unwind information for the function using the supplied
    /// "kind". Supports cross-OS (but not cross-arch) generation.
    ///
    /// Returns `None` if the function has no unwind information.
    #[cfg(feature = "unwind")]
    pub fn create_unwind_info_of_kind(
        &self,
        isa: &dyn crate::isa::TargetIsa,
        unwind_info_kind: crate::isa::unwind::UnwindInfoKind,
    ) -> CodegenResult<Option<crate::isa::unwind::UnwindInfo>> {
        isa.emit_unwind_info(self, unwind_info_kind)
    }
}

/// An object that can be used to create the text section of an executable.
///
/// This primarily handles resolving relative relocations at
/// text-section-assembly time rather than at load/link time. This
/// architecture-specific logic is sort of like a linker, but only for one
/// object file at a time.
pub trait TextSectionBuilder {
    /// Appends `data` to the text section with the `align` specified.
    ///
    /// If `labeled` is `true` then this also binds the appended data to the
    /// `n`th label for how many times this has been called with `labeled:
    /// true`. The label target can be passed as the `target` argument to
    /// `resolve_reloc`.
    ///
    /// This function returns the offset at which the data was placed in the
    /// text section.
    fn append(
        &mut self,
        labeled: bool,
        data: &[u8],
        align: u32,
        ctrl_plane: &mut ControlPlane,
    ) -> u64;

    /// Attempts to resolve a relocation for this function.
    ///
    /// The `offset` is the offset of the relocation, within the text section.
    /// The `reloc` is the kind of relocation.
    /// The `addend` is the value to add to the relocation.
    /// The `target` is the labeled function that is the target of this
    /// relocation.
    ///
    /// Labeled functions are created with the `append` function above by
    /// setting the `labeled` parameter to `true`.
    ///
    /// If this builder does not know how to handle `reloc` then this function
    /// will return `false`. Otherwise this function will return `true` and this
    /// relocation will be resolved in the final bytes returned by `finish`.
    fn resolve_reloc(&mut self, offset: u64, reloc: Reloc, addend: Addend, target: usize) -> bool;

    /// A debug-only option which is used to for
    fn force_veneers(&mut self);

    /// Write the `data` provided at `offset`, for example when resolving a
    /// relocation.
    fn write(&mut self, offset: u64, data: &[u8]);

    /// Completes this text section, filling out any final details, and returns
    /// the bytes of the text section.
    fn finish(&mut self, ctrl_plane: &mut ControlPlane) -> Vec<u8>;
}

/// PLIRON: `PLIRON_PLACE_PHASE=<bytes>` (a measurement aid, default 0 =
/// off; a multiple of 4 below 64, anything else is 0). Every function is
/// placed `bytes` past a 64-byte boundary (`cranelift-object` pads ahead of
/// its symbol; the pad is never executed) and the emitter aligns loop
/// heads, the 64-byte loop rule and constants on those real addresses. The
/// code is the default's, laid out as if `bytes` of code preceded it: the
/// loop pads (executed `nop`s on fall-through entries) and every cache-line
/// crossing change, nothing else. `harness/placement.py` builds copies of
/// a program under several phases to measure what placement alone moves.
pub fn pliron_place_phase() -> u32 {
    static P: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        std::env::var("PLIRON_PLACE_PHASE")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v % 4 == 0 && v < 64)
            .unwrap_or(0)
    })
}
