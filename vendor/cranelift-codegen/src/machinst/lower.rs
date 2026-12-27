//! This module implements lowering (instruction selection) from Cranelift IR
//! to machine instructions with virtual registers. This is *almost* the final
//! machine code, except for register allocation.

// TODO: separate the IR-query core of `Lower` from the lowering logic built on
// top of it, e.g. the side-effect/coloring analysis and the scan support.

use crate::entity::SecondaryMap;
use crate::inst_predicates::{
    has_lowering_side_effect, is_constant_64bit, must_lower_even_if_unused,
};
use crate::ir::{
    ArgumentPurpose, Block, BlockArg, Constant, ConstantData, DataFlowGraph, ExternalName,
    Function, GlobalValue, GlobalValueData, Immediate, Inst, InstructionData, Opcode, RelSourceLoc, SigRef,
    Signature, Type, Value, ValueDef, ValueLabelAssignments, ValueLabelStart,
};
use crate::machinst::valueregs::InvalidSentinel;
use crate::machinst::{
    ABIMachineSpec, BackwardsInsnIndex, BlockIndex, BlockLoweringOrder, CallArgList, CallInfo,
    CallRetList, Callee, InsnIndex, LoweredBlock, MachLabel, MachMemFlags, Reg, Sig, SigSet,
    TryCallInfo, VCode, VCodeBuilder, VCodeConstant, VCodeConstantData, VCodeConstants, VCodeInst,
    ValueRegs, Writable, writable_value_regs,
};
use crate::settings::Flags;
use crate::{CodegenError, CodegenResult, trace};
use crate::{FxHashMap, FxHashSet};
use alloc::vec::Vec;
use core::fmt::Debug;
use cranelift_control::ControlPlane;
use smallvec::{SmallVec, smallvec};

use super::{VCodeBuildDirection, VRegAllocator};

/// A vector of ValueRegs, used to represent the outputs of an instruction.
pub type InstOutput = SmallVec<[ValueRegs<Reg>; 2]>;

/// An "instruction color" partitions CLIF instructions by side-effecting ops.
/// All instructions with the same "color" are guaranteed not to be separated by
/// any side-effecting op (for this purpose, loads are also considered
/// side-effecting, to avoid subtle questions w.r.t. the memory model), and
/// furthermore, it is guaranteed that for any two instructions A and B such
/// that color(A) == color(B), either A dominates B and B postdominates A, or
/// vice-versa. (For now, in practice, only ops in the same basic block can ever
/// have the same color, trivially providing the second condition.) Intuitively,
/// this means that the ops of the same color must always execute "together", as
/// part of one atomic contiguous section of the dynamic execution trace, and
/// they can be freely permuted (modulo true dataflow dependencies) without
/// affecting program behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct InstColor(u32);
impl InstColor {
    fn new(n: u32) -> InstColor {
        InstColor(n)
    }

    /// Get an arbitrary index representing this color. The index is unique
    /// *within a single function compilation*, but indices may be reused across
    /// functions.
    pub fn get(self) -> u32 {
        self.0
    }
}

/// A representation of all of the ways in which a value is available, aside
/// from as a direct register.
///
/// - An instruction, if it would be allowed to occur at the current location
///   instead (see [Lower::get_input_as_source_or_const()] for more details).
///
/// - A constant, if the value is known to be a constant.
#[derive(Clone, Copy, Debug)]
pub struct NonRegInput {
    /// An instruction produces this value (as the given output), and its
    /// computation (and side-effect if applicable) could occur at the
    /// current instruction's location instead.
    ///
    /// If this instruction's operation is merged into the current instruction,
    /// the backend must call [Lower::sink_inst()].
    ///
    /// This enum indicates whether this use of the source instruction
    /// is unique or not.
    pub inst: InputSourceInst,
    /// The value is a known constant.
    pub constant: Option<u64>,
}

/// When examining an input to an instruction, this enum provides one
/// of several options: there is or isn't a single instruction (that
/// we can see and merge with) that produces that input's value, and
/// we are or aren't the single user of that instruction.
#[derive(Clone, Copy, Debug)]
pub enum InputSourceInst {
    /// The input in question is the single, unique use of the given
    /// instruction and output index, and it can be sunk to the
    /// location of this input.
    UniqueUse(Inst, usize),
    /// The input in question is one of multiple uses of the given
    /// instruction. It can still be sunk to the location of this
    /// input.
    Use(Inst, usize),
    /// We cannot determine which instruction produced the input, or
    /// it is one of several instructions (e.g., due to a control-flow
    /// merge and blockparam), or the source instruction cannot be
    /// allowed to sink to the current location due to side-effects.
    None,
}

impl InputSourceInst {
    /// Get the instruction and output index for this source, whether
    /// we are its single or one of many users.
    pub fn as_inst(&self) -> Option<(Inst, usize)> {
        match self {
            &InputSourceInst::UniqueUse(inst, output_idx)
            | &InputSourceInst::Use(inst, output_idx) => Some((inst, output_idx)),
            &InputSourceInst::None => None,
        }
    }
}

/// A machine backend.
pub trait LowerBackend {
    /// The machine instruction type.
    type MInst: VCodeInst;

    /// Lower a single instruction.
    ///
    /// For a branch, this function should not generate the actual branch
    /// instruction. However, it must force any values it needs for the branch
    /// edge (block-param actuals) into registers, because the actual branch
    /// generation (`lower_branch()`) happens *after* any possible merged
    /// out-edge.
    ///
    /// Returns `None` if no lowering for the instruction was found.
    fn lower(&self, ctx: &mut Lower<Self::MInst>, inst: Inst) -> Option<InstOutput>;

    /// Lower a block-terminating group of branches (which together can be seen
    /// as one N-way branch), given a vcode MachLabel for each target.
    ///
    /// Returns `None` if no lowering for the branch was found.
    fn lower_branch(
        &self,
        ctx: &mut Lower<Self::MInst>,
        inst: Inst,
        targets: &[MachLabel],
    ) -> Option<()>;

    /// A bit of a hack: give a fixed register that always holds the result of a
    /// `get_pinned_reg` instruction, if known.  This allows elision of moves
    /// into the associated vreg, instead using the real reg directly.
    fn maybe_pinned_reg(&self) -> Option<Reg> {
        None
    }

    /// PLIRON: does the register of narrow (i8/i16) return operand `val`
    /// already hold its zero-extended form, so a `uext` return slot needs
    /// no extension instruction? Default: never.
    fn narrow_ret_uext_clean(&self, _ctx: &mut Lower<Self::MInst>, _val: Value) -> bool {
        false
    }

    /// PLIRON: does the register of narrow (i8/i16) call operand `val`
    /// already hold its zero-extended form, so a `uext` arg slot needs
    /// no extension instruction? Default: never.
    fn narrow_arg_uext_clean(&self, _ctx: &mut Lower<Self::MInst>, _val: Value) -> bool {
        false
    }

    /// PLIRON: widest integer call-arg width (in bits) that
    /// `narrow_arg_uext_clean` may be consulted for. Default 16 (the
    /// original narrow scope); x64 raises it to 32 because every
    /// 32-bit-writing producer zero-extends the register for free.
    fn arg_uext_skip_bits(&self) -> u32 {
        16
    }
}

/// Machine-independent lowering driver / machine-instruction container. Maintains a correspondence
/// from original Inst to MachInsts.
pub struct Lower<'func, I: VCodeInst> {
    /// The function to lower.
    pub(crate) f: &'func Function,

    /// Lowered machine instructions.
    vcode: VCodeBuilder<I>,

    /// VReg allocation context, given to the vcode field at build time to finalize the vcode.
    vregs: VRegAllocator<I>,

    /// Mapping from `Value` (SSA value in IR) to virtual register.
    value_regs: SecondaryMap<Value, ValueRegs<Reg>>,

    /// sret registers, if needed.
    sret_reg: Option<ValueRegs<Reg>>,

    /// Instruction colors at block exits. From this map, we can recover all
    /// instruction colors by scanning backward from the block end and
    /// decrementing on any color-changing (side-effecting) instruction.
    block_end_colors: SecondaryMap<Block, InstColor>,

    /// Instruction colors at side-effecting ops. This is the *entry* color,
    /// i.e., the version of global state that exists before an instruction
    /// executes.  For each side-effecting instruction, the *exit* color is its
    /// entry color plus one.
    ///
    /// The current color is incremented to at least 1 before any instruction is
    /// processed, so every side-effecting instruction has a color `>= 1`, and
    /// the default `InstColor::new(0)` serves as a "not side-effecting"
    /// sentinel.
    side_effect_inst_entry_colors: SecondaryMap<Inst, InstColor>,

    /// Current color as we scan during lowering. While we are lowering an
    /// instruction, this is equal to the color *at entry to* the instruction.
    cur_scan_entry_color: Option<InstColor>,

    /// Current instruction as we scan during lowering.
    cur_inst: Option<Inst>,

    /// Use-counts per SSA value, as counted in the input IR. These
    /// are "coarsened", in the abstract-interpretation sense: we only
    /// care about "0, 1, many" states, as this is all we need and
    /// this lets us do an efficient fixpoint analysis.
    ///
    /// See doc comment on `ValueUseState` for more details.
    value_ir_uses: SecondaryMap<Value, ValueUseState>,

    /// PLIRON: direct use-counts per SSA value (0, 1, or 2+ saturated), as
    /// counted in the input IR. Unlike `value_ir_uses`, this is *not*
    /// coarsened by the transitive `Multiple` propagation: a value with
    /// exactly one direct use stays `1` here even if a transitive consumer
    /// is multi-used. The side-effect sinking path uses this: an effectful
    /// inst with a single direct use can always be fused into that consumer,
    /// since it is emitted exactly once either way.
    value_direct_uses: SecondaryMap<Value, u8>,

    /// PLIRON: per SSA value, `true` when at least one use cannot fold
    /// into a memory addressing mode — anything but the address operand
    /// of a plain load/store. A value needed as a value keeps its
    /// register live regardless of amode choice.
    value_non_amode_use: SecondaryMap<Value, bool>,

    /// PLIRON: as `value_non_amode_use`, but a use as `iadd v, iconst`
    /// does not count either: the backend folds `v` into that add's own
    /// `lea` (`lea k(a, b)` for `v = a + b`), so `v` needs no register for
    /// it. Read by x64's `PLIRON_X64_SUAMODE_LEA`.
    value_reg_use: SecondaryMap<Value, bool>,

    /// PLIRON: per SSA value, the highest live-in count of any block
    /// the value is defined or used in — a register-pressure proxy.
    /// Keeping a base whole in an amode spans its register across
    /// those blocks; in high-pressure blocks the decomposed reg+reg
    /// amode is the cheaper choice.
    value_max_pressure: SecondaryMap<Value, u32>,

    /// Actual uses of each SSA value so far, incremented while lowering.
    value_lowered_uses: SecondaryMap<Value, u32>,

    /// "Opportunistic defs" of values: when lowering an instruction that
    /// incidentally computes another value (e.g., a branch that directly
    /// consumes the flags of an `uadd_overflow` also computes the sum), we
    /// record that value here, along with the regs it was computed into and
    /// the use-count at the time of registration.
    ///
    /// When the scan reaches the actual definition of such a value, if its
    /// use-count has not grown (i.e., no further uses were found while
    /// scanning up), then the definition can be skipped and the value can be
    /// aliased to the opportunistically-computed regs instead.
    ///
    /// The key is (block, value): the opportunistic def is only usable when
    /// the actual definition is in the same block as the registration site,
    /// further up in the scan.
    opportunistic_defs: FxHashMap<(Block, Value), (ValueRegs<Reg>, u32)>,

    /// Effectful instructions that have been sunk; they are not codegen'd at
    /// their original locations.
    inst_sunk: FxHashSet<Inst>,

    /// Instructions collected for the CLIF inst in progress, in forward order.
    ir_insts: Vec<I>,

    /// Try-call block arg normal-return values, indexed by instruction.
    try_call_rets: FxHashMap<Inst, SmallVec<[ValueRegs<Writable<Reg>>; 2]>>,

    /// Try-call block arg exceptional-return payloads, indexed by
    /// instruction. Payloads are carried in registers per the ABI and
    /// can only be one register each.
    try_call_payloads: FxHashMap<Inst, SmallVec<[Writable<Reg>; 2]>>,

    /// The register to use for GetPinnedReg, if any, on this architecture.
    pinned_reg: Option<Reg>,

    /// PLIRON: pending post-indexed load/store to emit at an earlier
    /// inst's position; see `set_pending_postindex`.
    pending_postindex: Option<(Inst, I, InstOutput)>,

    /// PLIRON: detach movs queued by `out_detach` (PLIRON_OUTCOPY);
    /// appended to `ir_insts` by `finish_ir_inst` so they land right
    /// after the call they copy results out of.
    pending_out_movs: SmallVec<[I; 4]>,

    /// PLIRON: lazy CFG shared by small lowering-time control-flow
    /// analyses (post-index's dominator query and the x64 nonzero-`ctz`
    /// guard proof).
    analysis_cfg: Option<crate::flowgraph::ControlFlowGraph>,

    /// PLIRON: lazy domtree for post-index's dominator-bound-use
    /// relaxation (`try_postindex` in the aarch64 lower).
    postindex_dt: Option<crate::dominator_tree::DominatorTree>,

    /// PLIRON (`PLIRON_X64_TWOADDR_DEFBLK`): lazy per-block loop depth
    /// (`LoopAnalysis::loop_level`), computed only when an in-block single-use
    /// commutative operand meets a cross-block operand.
    block_loop_depth: Option<SecondaryMap<Block, u8>>,

    /// PLIRON: lazily-built set of blockparams whose every incoming
    /// blockcall arg is provably narrow-clean (aarch64
    /// `narrow_uext_clean`; built by `clean_blockparams` there).
    /// `Rc` so the ISLE context can hold the set while also borrowing
    /// `self` immutably for the cleanliness walk.
    narrow_clean_params: Option<alloc::rc::Rc<FxHashSet<Value>>>,

    /// Compilation flags.
    flags: Flags,
}

/// How is a value used in the IR?
///
/// This can be seen as a coarsening of an integer count. We only need
/// distinct states for zero, one, or many.
///
/// This analysis deserves further explanation. The basic idea is that
/// we want to allow instruction lowering to know whether a value that
/// an instruction references is *only* referenced by that one use, or
/// by others as well. This is necessary to know when we might want to
/// move a side-effect: we cannot, for example, duplicate a load, so
/// we cannot let instruction lowering match a load as part of a
/// subpattern and potentially incorporate it.
///
/// Note that a lot of subtlety comes into play once we have
/// *indirect* uses. The classical example of this in our development
/// history was the x86 compare instruction, which is incorporated
/// into flags users (e.g. `selectif`, `trueif`, branches) and can
/// subsequently incorporate loads, or at least we would like it
/// to. However, danger awaits: the compare might be the only user of
/// a load, so we might think we can just move the load (and nothing
/// is duplicated -- success!), except that the compare itself is
/// codegen'd in multiple places, where it is incorporated as a
/// subpattern itself.
///
/// So we really want a notion of "unique all the way along the
/// matching path". Rust's `&T` and `&mut T` offer a partial analogy
/// to the semantics that we want here: we want to know when we've
/// matched a unique use of an instruction, and that instruction's
/// unique use of another instruction, etc, just as `&mut T` can only
/// be obtained by going through a chain of `&mut T`. If one has a
/// `&T` to a struct containing `&mut T` (one of several uses of an
/// instruction that itself has a unique use of an instruction), one
/// can only get a `&T` (one can only get a "I am one of several users
/// of this instruction" result).
///
/// We could track these paths, either dynamically as one "looks up the operand
/// tree" or precomputed. But the former requires state and means that the
/// `Lower` API carries that state implicitly, which we'd like to avoid if we
/// can. And the latter implies O(n^2) storage: it is an all-pairs property (is
/// inst `i` unique from the point of view of `j`).
///
/// To make matters even a little more complex still, a value that is
/// not uniquely used when initially viewing the IR can *become*
/// uniquely used, at least as a root allowing further unique uses of
/// e.g. loads to merge, if no other instruction actually merges
/// it. To be more concrete, if we have `v1 := load; v2 := op v1; v3
/// := op v2; v4 := op v2` then `v2` is non-uniquely used, so from the
/// point of view of lowering `v4` or `v3`, we cannot merge the load
/// at `v1`. But if we decide just to use the assigned register for
/// `v2` at both `v3` and `v4`, then we only actually codegen `v2`
/// once, so it *is* a unique root at that point and we *can* merge
/// the load.
///
/// Note also that the color scheme is not sufficient to give us this
/// information, for various reasons: reasoning about side-effects
/// does not tell us about potential duplication of uses through pure
/// ops.
///
/// To keep things simple and avoid error-prone lowering APIs that
/// would extract more information about whether instruction merging
/// happens or not (we don't have that info now, and it would be
/// difficult to refactor to get it and make that refactor 100%
/// correct), we give up on the above "can become unique if not
/// actually merged" point. Instead, we compute a
/// transitive-uniqueness. That is what this enum represents.
///
/// Note that this analysis is fundamentally about *instructions*
/// being codegen'd more than once, even though it is tracked per
/// value. For an instruction with multiple results, a use of any
/// result is a use of the instruction: a lowering that merges the
/// instruction by matching on one of its results (e.g., a `brif` that
/// directly consumes the flags produced by a `uadd_overflow`)
/// generates the whole instruction, including its operands.  We
/// account for this by treating a use of any result as a use of every
/// result: as soon as a second result of the same instruction becomes
/// used, all of its used results (and, transitively, its operand
/// tree) become `Multiple`.
///
/// To define `ValueUseState` more plainly: a value is `Unused` if no references
/// exist to it; `Once` if only one other op refers to it, *and* that other op
/// is `Unused` or `Once`, *and* no other result of the same instruction is
/// used; and `Multiple` otherwise. In
/// other words, `Multiple` is contagious: even if an op's result value is
/// directly used only once in the CLIF, that value is `Multiple` if the op
/// that uses it is itself used multiple times (hence could be codegen'd
/// multiple times). In brief, this analysis tells us whether, if every op
/// merged all of its operand tree, a given op could be codegen'd in more than
/// one place.
///
/// To compute this, we first consider direct uses. At this point
/// `Unused` answers are correct, `Multiple` answers are correct, but
/// some `Once`s may change to `Multiple`s. Then we propagate
/// `Multiple` transitively using a workqueue/fixpoint algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValueUseState {
    /// Not used at all.
    Unused,
    /// Used exactly once.
    Once,
    /// Used multiple times.
    Multiple,
}

impl ValueUseState {
    /// Add one use.
    fn inc(&mut self) {
        let new = match self {
            Self::Unused => Self::Once,
            Self::Once | Self::Multiple => Self::Multiple,
        };
        *self = new;
    }
}

/// Notion of "relocation distance". This gives an estimate of how far away a symbol will be from a
/// reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelocDistance {
    /// Target of relocation is "nearby". The threshold for this is fuzzy but should be interpreted
    /// as approximately "within the compiled output of one module"; e.g., within AArch64's +/-
    /// 128MB offset. If unsure, use `Far` instead.
    Near,
    /// Target of relocation could be anywhere in the address space.
    Far,
}

impl<'func, I: VCodeInst> Lower<'func, I> {
    /// Prepare a new lowering context for the given IR function.
    pub fn new(
        f: &'func Function,
        abi: Callee<I::ABIMachineSpec>,
        emit_info: I::Info,
        block_order: BlockLoweringOrder,
        sigs: SigSet,
        flags: Flags,
    ) -> CodegenResult<Self> {
        let constants = VCodeConstants::with_capacity(f.dfg.constants.len());
        let vcode = VCodeBuilder::new(
            sigs,
            abi,
            emit_info,
            block_order,
            constants,
            VCodeBuildDirection::Backward,
            flags.log2_min_function_alignment(),
        );

        // We usually need two VRegs per instruction result, plus extras for
        // various temporaries, but two per Value is a good starting point.
        let mut vregs = VRegAllocator::with_capacity(f.dfg.num_values() * 2);

        let mut value_regs = SecondaryMap::with_default(ValueRegs::invalid());
        let mut try_call_rets = FxHashMap::default();
        let mut try_call_payloads = FxHashMap::default();

        // Assign a vreg to each block param, each inst result, and
        // each edge-defined block-call arg.
        for bb in f.layout.blocks() {
            for &param in f.dfg.block_params(bb) {
                let ty = f.dfg.value_type(param);
                if value_regs[param].is_invalid() {
                    let regs = vregs.alloc(ty)?;
                    value_regs[param] = regs;
                    trace!("bb {} param {}: regs {:?}", bb, param, regs);
                }
            }
            for inst in f.layout.block_insts(bb) {
                for &result in f.dfg.inst_results(inst) {
                    let ty = f.dfg.value_type(result);
                    if value_regs[result].is_invalid() && !ty.is_invalid() {
                        let regs = vregs.alloc(ty)?;
                        value_regs[result] = regs;
                        trace!(
                            "bb {} inst {} ({:?}): result {} regs {:?}",
                            bb, inst, f.dfg.insts[inst], result, regs,
                        );
                    }
                }

                if let Some(et) = f.dfg.insts[inst].exception_table() {
                    let exdata = &f.dfg.exception_tables[et];
                    let sig = &f.dfg.signatures[exdata.signature()];

                    let mut rets = smallvec![];
                    for ty in sig.returns.iter().map(|ret| ret.value_type) {
                        rets.push(vregs.alloc(ty)?.map(|r| Writable::from_reg(r)));
                    }
                    try_call_rets.insert(inst, rets);

                    let mut payloads = smallvec![];
                    // Note that this is intentionally using the calling
                    // convention of the callee to determine what payload types
                    // are available. The callee defines that, not the calling
                    // convention of the caller.
                    for &ty in sig
                        .call_conv
                        .exception_payload_types(I::ABIMachineSpec::word_type())
                    {
                        payloads.push(Writable::from_reg(vregs.alloc(ty)?.only_reg().unwrap()));
                    }
                    try_call_payloads.insert(inst, payloads);
                }
            }
        }

        // Find the sret register, if it's used.
        let mut sret_param = None;
        for ret in vcode.abi().signature().returns.iter() {
            if ret.purpose == ArgumentPurpose::StructReturn {
                let entry_bb = f.stencil.layout.entry_block().unwrap();
                for (&param, sig_param) in f
                    .dfg
                    .block_params(entry_bb)
                    .iter()
                    .zip(vcode.abi().signature().params.iter())
                {
                    if sig_param.purpose == ArgumentPurpose::StructReturn {
                        assert!(sret_param.is_none());
                        sret_param = Some(param);
                    }
                }

                assert!(sret_param.is_some());
            }
        }

        let sret_reg = sret_param.map(|param| {
            let regs = value_regs[param];
            assert!(regs.len() == 1);
            regs
        });

        // Compute instruction colors and find instructions with side-effects.
        let mut cur_color = 0;
        let mut block_end_colors = SecondaryMap::with_default(InstColor::new(0));
        let mut side_effect_inst_entry_colors = SecondaryMap::with_default(InstColor::new(0));
        for bb in f.layout.blocks() {
            cur_color += 1;
            for inst in f.layout.block_insts(bb) {
                let side_effect = has_lowering_side_effect(f, inst);

                trace!("bb {} inst {} has color {}", bb, inst, cur_color);
                if side_effect {
                    side_effect_inst_entry_colors[inst] = InstColor::new(cur_color);
                    trace!(" -> side-effecting; incrementing color for next inst");
                    cur_color += 1;
                }
            }

            block_end_colors[bb] = InstColor::new(cur_color);
        }

        let (value_ir_uses, value_direct_uses, value_non_amode_use, value_reg_use, value_max_pressure) =
            compute_use_states(f, sret_param);

        Ok(Lower {
            f,
            vcode,
            vregs,
            value_regs,
            sret_reg,
            block_end_colors,
            side_effect_inst_entry_colors,
            value_ir_uses,
            value_direct_uses,
            value_non_amode_use,
            value_reg_use,
            value_max_pressure,
            value_lowered_uses: SecondaryMap::default(),
            opportunistic_defs: FxHashMap::default(),
            inst_sunk: FxHashSet::default(),
            cur_scan_entry_color: None,
            cur_inst: None,
            ir_insts: vec![],
            try_call_rets,
            try_call_payloads,
            pinned_reg: None,
            pending_postindex: None,
            pending_out_movs: smallvec![],
            analysis_cfg: None,
            postindex_dt: None,
            block_loop_depth: None,
            narrow_clean_params: None,
            flags,
        })
    }

    pub fn sigs(&self) -> &SigSet {
        self.vcode.sigs()
    }

    pub fn sigs_mut(&mut self) -> &mut SigSet {
        self.vcode.sigs_mut()
    }

    fn gen_arg_setup(&mut self) {
        if let Some(entry_bb) = self.f.layout.entry_block() {
            trace!(
                "gen_arg_setup: entry BB {} args are:\n{:?}",
                entry_bb,
                self.f.dfg.block_params(entry_bb)
            );

            for (i, param) in self.f.dfg.block_params(entry_bb).iter().enumerate() {
                if self.value_use_state(*param) == ValueUseState::Unused {
                    continue;
                }
                let regs = writable_value_regs(self.value_regs[*param]);
                for insn in self
                    .vcode
                    .vcode
                    .abi
                    .gen_copy_arg_to_regs(&self.vcode.vcode.sigs, i, regs, &mut self.vregs)
                    .into_iter()
                {
                    self.emit(insn);
                }
            }
            if let Some(insn) = self
                .vcode
                .vcode
                .abi
                .gen_retval_area_setup(&self.vcode.vcode.sigs, &mut self.vregs)
            {
                self.emit(insn);
            }

            // The `args` instruction below must come first. Finish
            // the current "IR inst" (with a default source location,
            // as for other special instructions inserted during
            // lowering) and continue the scan backward.
            self.finish_ir_inst(Default::default());

            if let Some(insn) = self.vcode.vcode.abi.take_args() {
                self.emit(insn);
            }
        }
    }

    /// Generate the return instruction.
    ///
    /// PLIRON: `uext_clean(self, v)` answers whether narrow return operand
    /// `v`'s register is already zero-extended (`LowerBackend::
    /// narrow_ret_uext_clean`); such operands skip the slot's `uext`
    /// extension.
    pub fn gen_return(
        &mut self,
        rets: &[ValueRegs<Reg>],
        uext_clean: &mut dyn FnMut(&mut Self, Value) -> bool,
    ) {
        let mut out_rets = vec![];

        let mut rets = rets.into_iter();
        // PLIRON: the `return` inst's operands, paired with each non-sret
        // signature return. Used to decide which return values get a
        // detached copy (see `ret_detach`).
        let ret_args: &[Value] = self
            .cur_inst
            .map(|i| self.f.dfg.inst_args(i))
            .unwrap_or(&[]);
        let mut arg_idx = 0usize;
        for (i, ret) in self
            .abi()
            .signature()
            .returns
            .clone()
            .into_iter()
            .enumerate()
        {
            let val = (ret.purpose != ArgumentPurpose::StructReturn)
                .then(|| ret_args.get(arg_idx).copied())
                .flatten();
            let mut regs = if ret.purpose == ArgumentPurpose::StructReturn {
                // PLIRON (`PLIRON_SW_SRET`): inside the shrink-wrap region
                // the pointer is the split block's copy of the parameter.
                let copy = self
                    .cur_inst
                    .and_then(|i| self.f.layout.inst_block(i))
                    .and_then(|b| {
                        crate::machinst::vcode::PLIRON_SPLIT_SRET.with(|c| {
                            c.borrow()
                                .as_ref()
                                .and_then(|(v, blocks)| blocks.contains(&b).then_some(*v))
                        })
                    })
                    // Still a block parameter: nothing replaced it since.
                    .filter(|&v| {
                        self.f.dfg.value_is_real(v)
                            && matches!(self.f.dfg.value_def(v), crate::ir::ValueDef::Param(..))
                    });
                match copy {
                    Some(v) => self.value_regs[v],
                    None => self.sret_reg.unwrap(),
                }
            } else {
                arg_idx += 1;
                *rets.next().unwrap()
            };
            // PLIRON: detach loop-carried/shared return values from the
            // fixed-return-reg constraint (see `ret_detach`).
            if self.ret_detach(val) {
                regs = self.ret_copy_regs(regs, val.unwrap());
            }

            let skip_uext = match val {
                Some(v)
                    if ret.extension == crate::ir::ArgumentExtension::Uext
                        && ret.value_type.is_int()
                        && ret.value_type.bits() <= 16 =>
                {
                    uext_clean(self, v)
                }
                _ => false,
            };
            let (regs, insns) = self.vcode.abi().gen_copy_regs_to_retval(
                self.vcode.sigs(),
                i,
                regs,
                &mut self.vregs,
                skip_uext,
            );
            out_rets.extend(regs);
            for insn in insns {
                self.emit(insn);
            }
        }

        // Hack: generate a virtual instruction that uses vmctx in
        // order to keep it alive for the duration of the function,
        // for the benefit of debuginfo.
        if self.f.dfg.values_labels.is_some() {
            if let Some(vmctx_val) = self.f.special_param(ArgumentPurpose::VMContext) {
                if self.value_use_state(vmctx_val) != ValueUseState::Unused {
                    let vmctx_reg = self.value_regs[vmctx_val].only_reg().unwrap();
                    self.emit(I::gen_dummy_use(vmctx_reg));
                }
            }
        }

        let inst = self.abi().gen_rets(out_rets);
        self.emit(inst);
    }

    /// PLIRON: should `v` (a `return` operand) be copied through a fresh
    /// vreg before the rets pseudo?
    ///
    /// The RetPair's `FixedReg` operand constraint lands directly on the
    /// returned vreg. regalloc2 merges a `return` operand's bundle with
    /// every blockparam in-edge and computes a *single* requirement for
    /// the whole bundle, so one fixed-reg use pins every range of the
    /// bundle to the return register — including ranges that must cross
    /// calls (which then split out into callee-saved regs, paying edge
    /// `mov`s at every region boundary; seen in count_alpha's inner
    /// loop). Copying through a fresh minimal-range vreg confines the
    /// constraint and costs exactly the one move the constraint would
    /// have forced anyway.
    ///
    /// Applied only when the return value's bundle plausibly spans more
    /// than the return itself — block params (merged with every in-edge)
    /// and values with other uses — so single-use non-param values keep
    /// the original (mov-free) path. `PLIRON_RETCOPY=0` disables.
    fn ret_detach(&self, val: Option<Value>) -> bool {
        static RETCOPY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*RETCOPY
            .get_or_init(|| std::env::var_os("PLIRON_RETCOPY").is_none_or(|v| v != "0"))
        {
            return false;
        }
        let Some(v) = val else { return false };
        let v = self.f.dfg.resolve_aliases(v);
        match self.f.dfg.value_def(v) {
            ValueDef::Param(..) => true,
            ValueDef::Result(..) => self.value_ir_uses[v] == ValueUseState::Multiple,
            _ => false,
        }
    }

    /// PLIRON: the call-side twin of `ret_detach`. A call argument whose
    /// value has other uses is copied into a fresh vreg, so the ABI's
    /// fixed-register use binds only the copy. Without it regalloc2 merges
    /// the value into a bundle that *requires* that register everywhere
    /// (`compute_requirement` -> `FixedReg`), the register is clobbered by
    /// every call, and the bundle splits into minimal pieces with the gaps
    /// on the stack: serde_json's escape scan stored and reloaded its
    /// string base every byte because the base was also `memcpy`'s `x1`.
    /// LLVM gets the same effect from a `COPY` into the physical register
    /// at the call. `PLIRON_ARGCOPY=0` disables.
    fn arg_detach(&mut self, args: &[ValueRegs<Reg>]) -> Option<Vec<ValueRegs<Reg>>> {
        self.arg_detach_inner(args, false)
    }

    fn arg_detach_inner(
        &mut self,
        args: &[ValueRegs<Reg>],
        passthrough_tail: bool,
    ) -> Option<Vec<ValueRegs<Reg>>> {
        static ARGCOPY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ARGCOPY.get_or_init(|| std::env::var_os("PLIRON_ARGCOPY").is_none_or(|v| v != "0")) {
            return None;
        }
        let inst = self.cur_inst?;
        let mut multi: SmallVec<[Reg; 8]> = smallvec![];
        let mut tys: SmallVec<[(Reg, Value); 8]> = smallvec![];
        let tail_sig = if passthrough_tail {
            match self.f.dfg.insts[inst] {
                InstructionData::Call { func_ref, .. } => {
                    Some((self.f.dfg.ext_funcs[func_ref].signature, 0usize))
                }
                InstructionData::CallIndirect { sig_ref, .. } => Some((sig_ref, 1usize)),
                _ => None,
            }
        } else {
            None
        };
        // PLIRON (`PLIRON_ARGDIRECT=0` restores the old test): a value
        // used only by this call dies at the call — its fixed-arg pin
        // is free — so detach only on *direct* multi-use
        // (`value_direct_uses`), not the transitive `Multiple` mark a
        // multiply-used consumer's producer cone picks up: fib's
        // `isub` arg is single-use but inherits `Multiple` via the
        // accumulator the call result feeds, and the detach copy costs
        // a `movl` per call. Read per call inst so tests can toggle it
        // within one process.
        let argdirect = std::env::var("PLIRON_ARGDIRECT").as_deref() != Ok("0");
        for (pos, &v) in self.f.dfg.inst_args(inst).iter().enumerate() {
            let v = self.f.dfg.resolve_aliases(v);
            let multi_use = match self.f.dfg.value_def(v) {
                ValueDef::Result(..) => {
                    if argdirect {
                        self.value_direct_uses[v] > 1
                    } else {
                        self.value_ir_uses[v] == ValueUseState::Multiple
                    }
                }
                // Block params are live from the block start: detach them
                // too (as `ret_detach` does).
                // PLIRON (`PLIRON_ARGPARAM=1`): except a parameter of this
                // call's block used only by this call with no other call
                // before it in the block: its range ends here without
                // crossing a clobber, and its fixed def / fixed use
                // conflict is split by regalloc2 with the other arguments'
                // moves in one parallel move. The detach copies are
                // instructions in sequence: a wrapper passing `(0, a, b,
                // c, d)` on to a callee went through scratch registers and
                // overwrote `x0` twice (9 moves for 5).
                ValueDef::Param(b, pidx) => {
                    let passthrough = tail_sig.is_some_and(|(sig_ref, off)| {
                        pos >= off && {
                            let arg_idx = pos - off;
                            let csig = &self.f.dfg.signatures[sig_ref];
                            self.f.layout.entry_block() == Some(b)
                                && pidx == arg_idx
                                && self.f.signature.call_conv == csig.call_conv
                                && self.f.signature.params.len() > arg_idx
                                && csig.params.len() > arg_idx
                                && self.f.signature.params[..=arg_idx] == csig.params[..=arg_idx]
                        }
                    });
                    !passthrough
                        && !(argparam_mode() != 0
                            && self.value_direct_uses[v] == 1
                            && self.f.layout.inst_block(inst) == Some(b)
                            && (argparam_mode() == 2 || self.f.layout.entry_block() == Some(b))
                            && !self
                                .f
                                .layout
                                .block_insts(b)
                                .take_while(|&i| i != inst)
                                .any(|i| self.f.dfg.insts[i].opcode().is_call()))
                }
                _ => false,
            };
            if multi_use {
                for &r in self.value_regs[v].regs() {
                    multi.push(r);
                    tys.push((r, v));
                }
            }
        }
        if multi.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(args.len());
        for regs in args {
            if !regs.regs().iter().any(|r| multi.contains(r)) {
                out.push(*regs);
                continue;
            }
            let v = tys.iter().find(|(r, _)| regs.regs().contains(r)).unwrap().1;
            out.push(self.ret_copy_regs(*regs, v));
        }
        Some(out)
    }

    /// PLIRON: the result-side twin of `arg_detach`. A call result's
    /// `FixedReg` *def* pins its whole bundle to the return register:
    /// `compute_requirement` merges all uses of all ranges, and the
    /// blockparam-merged chain of a long-lived result then requires
    /// the clobbered preg everywhere it is live — splitting at every
    /// later call into spill+fill pieces (`BrotliCreateHqZopfli...`'s
    /// `v448`-family bundle: one call result pinned to x0 across the
    /// whole walk loop). Substituting fresh vregs into `defs` confines
    /// the pin to the tmp's minimal range and emits one `mov` after
    /// the call — the same shape LLVM's `COPY`s produce.
    ///
    /// Applied only to multi-use results: a single-use result's pin is
    /// free (its range ends at its only use) while the detach would add
    /// a `mov` the constraint never forced. `PLIRON_OUTCOPY=1` enables
    /// (opt-in); try_call results are delivered on edges and are
    /// already short-range, so `gen_try_call_rets` is untouched.
    fn out_detach(&mut self, outputs: &[ValueRegs<Reg>]) -> Option<Vec<ValueRegs<Reg>>> {
        static OUTCOPY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*OUTCOPY.get_or_init(|| std::env::var_os("PLIRON_OUTCOPY").is_some_and(|v| v == "1")) {
            return None;
        }
        let inst = self.cur_inst?;
        let results = self.f.dfg.inst_results(inst);
        let mut out = Vec::with_capacity(outputs.len());
        let mut any = false;
        for (i, regs) in outputs.iter().enumerate() {
            let multi = results
                .get(i)
                .is_some_and(|&v| self.value_ir_uses[v] == ValueUseState::Multiple);
            if !multi {
                out.push(*regs);
                continue;
            }
            any = true;
            let val = results[i];
            let ty = self.f.dfg.value_type(val);
            let (_, tys) = I::rc_for_type(&ty).unwrap_or_default();
            let mut detached: SmallVec<[Reg; 2]> = smallvec![];
            for (j, &r) in regs.regs().iter().enumerate() {
                let reg_ty = tys.get(j).copied().unwrap_or(ty);
                let tmp = self.vregs.alloc_with_deferred_error(reg_ty).only_reg().unwrap();
                self.pending_out_movs
                    .push(I::gen_move(Writable::from_reg(r), tmp, reg_ty));
                detached.push(tmp);
            }
            out.push(match detached.len() {
                1 => ValueRegs::one(detached[0]),
                2 => ValueRegs::two(detached[0], detached[1]),
                _ => panic!("Value must reside in 1 or 2 registers"),
            });
        }
        any.then_some(out)
    }

    /// PLIRON: the type of `val` when it is an integer `iconst 0` of at
    /// most 64 bits.
    fn zero_iconst_type(&self, val: Value) -> Option<Type> {
        let val = self.f.dfg.resolve_aliases(val);
        let ValueDef::Result(inst, 0) = self.f.dfg.value_def(val) else {
            return None;
        };
        let InstructionData::UnaryImm { opcode, imm } = &self.f.dfg.insts[inst] else {
            return None;
        };
        if *opcode != crate::ir::Opcode::Iconst || imm.bits() != 0 {
            return None;
        }
        let ty = self.f.dfg.value_type(val);
        (ty.is_int() && ty.bits() <= 64).then_some(ty)
    }

    /// PLIRON (`PLIRON_ZFRESH`): if `val` is an integer `iconst 0`,
    /// materialize a fresh zero in a new vreg at the current lowering
    /// point instead of reading the value's shared vreg. `bitmask`
    /// selects the use class: bit 0 is branch/blockparam arguments and
    /// bit 1 is call arguments. Constants are pure, so this is always
    /// semantics-preserving; whether it is profitable depends on whether
    /// the shared vreg would otherwise be copied into a fixed or phi
    /// register. The default is 3 (both classes); `PLIRON_ZFRESH=0`
    /// disables it.
    pub(crate) fn fresh_zero_in_regs(
        &mut self,
        val: Value,
        bitmask: u64,
    ) -> Option<ValueRegs<Reg>> {
        static MODE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| {
            std::env::var("PLIRON_ZFRESH")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(3)
        });
        if mode & bitmask == 0 {
            return None;
        }

        let ty = self.zero_iconst_type(val)?;
        let dst = self.alloc_tmp(ty).only_reg()?;
        let mi = I::gen_zero(ty, dst)?;
        self.emit(mi);
        Some(ValueRegs::one(dst.to_reg()))
    }

    /// PLIRON: copy `regs` into fresh vregs, emitting the moves. Gives
    /// `ret_detach`d return operands a minimal-range vreg so the
    /// fixed-return-reg constraint stays local to the copy.
    fn ret_copy_regs(&mut self, regs: ValueRegs<Reg>, val: Value) -> ValueRegs<Reg> {
        let val = self.f.dfg.resolve_aliases(val);
        let ty = self.f.dfg.value_type(val);
        let (_, tys) = I::rc_for_type(&ty).unwrap_or_default();
        let mut out: SmallVec<[Reg; 2]> = smallvec![];
        for (i, &r) in regs.regs().iter().enumerate() {
            let reg_ty = tys.get(i).copied().unwrap_or(ty);
            let dst =
                writable_value_regs(self.vregs.alloc_with_deferred_error(reg_ty))
                    .only_reg()
                    .unwrap();
            self.emit(I::gen_move(dst, r, reg_ty));
            out.push(dst.to_reg());
        }
        match out.len() {
            1 => ValueRegs::one(out[0]),
            2 => ValueRegs::two(out[0], out[1]),
            _ => panic!("Value must reside in 1 or 2 registers"),
        }
    }

    /// Generate list of registers to hold the output of a call with
    /// signature `sig`.
    pub fn gen_call_output(&mut self, sig: &Signature) -> InstOutput {
        let mut rets = smallvec![];
        for ty in sig.returns.iter().map(|ret| ret.value_type) {
            rets.push(self.vregs.alloc_with_deferred_error(ty));
        }
        rets
    }

    /// Likewise, but for a `SigRef` instead.
    pub fn gen_call_output_from_sig_ref(&mut self, sig_ref: SigRef) -> InstOutput {
        self.gen_call_output(&self.f.dfg.signatures[sig_ref])
    }

    /// PLIRON: for each `args[i]`, whether its source register already
    /// holds the operand zero-extended to its narrow (i8/i16) width, so a
    /// `uext` arg slot needs no extension instruction — the call-side
    /// twin of the `skip_uext` flag in `gen_return`. The flag is computed
    /// from the current instruction's operands (`put_in_regs*` keeps the
    /// `value_regs` mapping for them), so it must run before `arg_detach`
    /// substitutes fresh vregs; flags stay positional either way.
    pub(crate) fn call_arg_uext_skips(
        &mut self,
        args: &[ValueRegs<Reg>],
        max_bits: u32,
        uext_clean: &mut dyn FnMut(&mut Self, Value) -> bool,
    ) -> Option<Vec<bool>> {
        let inst = self.cur_inst?;
        let mut by_reg: FxHashMap<Reg, Value> = FxHashMap::default();
        for &v in self.f.dfg.inst_args(inst) {
            let v = self.f.dfg.resolve_aliases(v);
            let ty = self.f.dfg.value_type(v);
            if ty.is_int() && ty.bits() <= max_bits {
                for &r in self.value_regs[v].regs() {
                    by_reg.insert(r, v);
                }
            }
        }
        if by_reg.is_empty() {
            return None;
        }
        let mut out = None;
        for (i, regs) in args.iter().enumerate() {
            let v = regs
                .regs()
                .first()
                .and_then(|r| by_reg.get(r))
                .copied();
            if let Some(v) = v {
                if uext_clean(self, v) {
                    out.get_or_insert_with(|| vec![false; args.len()])[i] = true;
                }
            }
        }
        out
    }

    /// Set up arguments values `args` for a call with signature `sig`.
    ///
    /// PLIRON: `skip_uext[i]` marks `args[i]` as already zero-extended
    /// (see `call_arg_uext_skips`); pass `&[]` when unknown.
    pub fn gen_call_args(
        &mut self,
        sig: Sig,
        args: &[ValueRegs<Reg>],
        skip_uext: &[bool],
    ) -> CallArgList {
        let copied = self.arg_detach(args);
        let args: &[ValueRegs<Reg>] = copied.as_deref().unwrap_or(args);
        let (uses, insts) = self.vcode.abi().gen_call_args(
            self.vcode.sigs(),
            sig,
            args,
            /* is_tail_call */ false,
            &self.flags,
            &mut self.vregs,
            skip_uext,
        );
        for insn in insts {
            self.emit(insn);
        }
        uses
    }

    /// Likewise, but for a `return_call`.
    ///
    /// PLIRON (`PLIRON_TAILARGCOPY`, default on, `=0` off): `arg_detach` for tail calls
    /// too. lol_html's tag scanner state functions loop over the input and
    /// leave through `return_call next(self, input, len)` (`x1`, `x2`) and
    /// calls taking the same values in `x2`, `x3`: the input's whole-function
    /// bundle carried both fixed requirements, split at the tail call inside
    /// the loop, and the pieces moved the pointer and length through scratch
    /// registers on every byte (`tag_name_state`: 9 instructions per byte
    /// against LLVM's 3).
    pub fn gen_return_call_args(
        &mut self,
        sig: Sig,
        args: &[ValueRegs<Reg>],
        skip_uext: &[bool],
    ) -> CallArgList {
        static TAILARGCOPY: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let mode = *TAILARGCOPY.get_or_init(|| match std::env::var("PLIRON_TAILARGCOPY").as_deref() {
            Ok("0") => 0,
            Ok("1") => 1,
            _ => 2,
        });
        let copied = match mode {
            0 => None,
            2 => self.arg_detach_inner(args, true),
            _ => self.arg_detach(args),
        };
        let args: &[ValueRegs<Reg>] = copied.as_deref().unwrap_or(args);
        let (uses, insts) = self.vcode.abi().gen_call_args(
            self.vcode.sigs(),
            sig,
            args,
            /* is_tail_call */ true,
            &self.flags,
            &mut self.vregs,
            skip_uext,
        );
        for insn in insts {
            self.emit(insn);
        }
        uses
    }

    /// Set up return values `outputs` for a call with signature `sig`.
    pub fn gen_call_rets(&mut self, sig: Sig, outputs: &[ValueRegs<Reg>]) -> CallRetList {
        // PLIRON: detach multi-use results so the fixed-return-reg def
        // binds only the tmp (`out_detach`); the copy back is queued in
        // `pending_out_movs` and lands after the call.
        let detached = self.out_detach(outputs);
        let outputs: &[ValueRegs<Reg>] = detached.as_deref().unwrap_or(outputs);
        self.vcode
            .abi()
            .gen_call_rets(self.vcode.sigs(), sig, outputs, None, &mut self.vregs)
    }

    /// Likewise, but for a `try_call`.
    pub fn gen_try_call_rets(&mut self, sig: Sig) -> CallRetList {
        let ir_inst = self.cur_inst.unwrap();
        let mut outputs: SmallVec<[ValueRegs<Reg>; 2]> = smallvec![];
        for return_def in self.try_call_rets.get(&ir_inst).unwrap() {
            outputs.push(return_def.map(|r| r.to_reg()));
        }
        let payloads = Some(&self.try_call_payloads.get(&ir_inst).unwrap()[..]);

        self.vcode
            .abi()
            .gen_call_rets(self.vcode.sigs(), sig, &outputs, payloads, &mut self.vregs)
    }

    /// Populate a `CallInfo` for a call with signature `sig`.
    pub fn gen_call_info<T>(
        &mut self,
        sig: Sig,
        dest: T,
        uses: CallArgList,
        defs: CallRetList,
        try_call_info: Option<TryCallInfo>,
        patchable: bool,
    ) -> CallInfo<T> {
        self.vcode.abi().gen_call_info(
            self.vcode.sigs(),
            sig,
            dest,
            uses,
            defs,
            try_call_info,
            patchable,
        )
    }

    /// Has this instruction been sunk to a use-site (i.e., away from its
    /// original location)?
    pub fn is_inst_sunk(&self, inst: Inst) -> bool {
        self.inst_sunk.contains(&inst)
    }

    // Is any result of this instruction needed?
    fn is_any_inst_result_needed(&self, inst: Inst) -> bool {
        self.f
            .dfg
            .inst_results(inst)
            .iter()
            .any(|&result| self.value_lowered_uses[result] > 0)
    }

    /// Record an "opportunistic def" of `val` into `regs` at the current scan
    /// position.
    ///
    /// The lowering that is currently being generated (e.g., a branch that
    /// directly consumes the flags produced by an `uadd_overflow`) also
    /// computes `val`'s value as a byproduct, and does so in `regs`. If, when
    /// the scan reaches the actual definition of `val` (which must be in the
    /// current block, further up), no further uses of `val` are found (i.e.,
    /// the use-count matches the one recorded here), then that definition can
    /// be skipped entirely and `val` can be aliased to `regs` instead.
    ///
    /// If further uses *are* found, then this opportunistic def is discarded
    /// and the actual definition is lowered as usual (this is safe because
    /// the value is still computed by the current lowering, just unused).
    pub fn opportunistic_def(&mut self, val: Value, regs: ValueRegs<Reg>) {
        trace!("opportunistic_def: val {val} regs {regs:?}");

        if self.value_lowered_uses[val] == 0 {
            trace!(" -> no uses so far; ignoring");
            return;
        }

        // The actual definition of `val` must be in the same block as the
        // current scan position, further up. Otherwise the regs computed here
        // cannot possibly dominate all uses of `val` (and in particular the
        // use-count check below is meaningless across blocks), so ignore.
        let cur_block = match self
            .cur_inst
            .and_then(|inst| self.f.layout.inst_block(inst))
        {
            Some(block) => block,
            None => {
                trace!(" -> no current inst/block; ignoring");
                return;
            }
        };
        let def_block = match self.f.dfg.value_def(val) {
            ValueDef::Result(src_inst, _) => self.f.layout.inst_block(src_inst),
            _ => None,
        };
        if def_block != Some(cur_block) {
            trace!(" -> def not in current block; ignoring");
            return;
        }

        let uses = self.value_lowered_uses[val];
        // Note that a later registration for the same (block, value)
        // overwrites an earlier one: the later one is higher in the block
        // (closer to the definition), so its defs dominate those of the
        // earlier one, and it is strictly more useful.
        self.opportunistic_defs
            .insert((cur_block, val), (regs, uses));
        trace!(" -> recorded with {uses} uses so far");
    }

    /// Attempt to commit to the opportunistic defs recorded for the results
    /// of `inst` (whose definition is at the current scan position in
    /// `block`).
    ///
    /// Returns `true` if we were able to use the opportunistic defs
    /// and can skip this lowering.
    fn try_use_opportunistic_defs(&mut self, block: Block, inst: Inst) -> bool {
        let results = self.f.dfg.inst_results(inst);

        // To skip the lowering and use the opportunistic defs, every
        // result of `inst` that has uses must have a registered
        // opportunistic def whose recorded use-count matches the
        // current one.
        for &result in results {
            if self.value_lowered_uses[result] == 0 {
                continue;
            }
            match self.opportunistic_defs.get(&(block, result)) {
                Some(&(_, recorded_uses)) if recorded_uses == self.value_lowered_uses[result] => {}
                _ => {
                    trace!(
                        "opportunistic defs: not committing for inst {inst}: \
                         result {result} has {} uses but no matching opportunistic def",
                        self.value_lowered_uses[result]
                    );
                    return false;
                }
            }
        }

        // Commit: set aliases for every result that has an opportunistic def
        // (by the check above, this is exactly the set of results with uses),
        // and clear the entries.
        for &result in results {
            if let Some(&(regs, _)) = self.opportunistic_defs.get(&(block, result)) {
                let dsts = self.value_regs[result];
                debug_assert_eq!(dsts.len(), regs.len());
                for (&dst, &src) in dsts.regs().iter().zip(regs.regs().iter()) {
                    trace!(
                        "set vreg alias (opportunistic def): {result:?} = {dst:?}, \
                         lowering = {src:?}"
                    );
                    self.vregs.set_vreg_alias(dst, src);
                }
                self.opportunistic_defs.remove(&(block, result));
            }
        }

        true
    }

    fn lower_clif_block<B: LowerBackend<MInst = I>>(
        &mut self,
        backend: &B,
        block: Block,
        ctrl_plane: &mut ControlPlane,
    ) -> CodegenResult<()> {
        static LOWER_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let lower_debug =
            *LOWER_DEBUG.get_or_init(|| std::env::var_os("PLIRON_LOWER_DEBUG").is_some());
        self.cur_scan_entry_color = Some(self.block_end_colors[block]);
        // Lowering loop:
        // - For each non-branch instruction, in reverse order:
        //   - If side-effecting (load, store, branch/call/return,
        //     possible trap), or if used outside of this block, or if
        //     demanded by another inst, then lower.
        //
        // That's it! Lowering of side-effecting ops will force all *needed*
        // (live) non-side-effecting ops to be lowered at the right places, via
        // the `use_input_reg()` callback on the `Lower` (that's us). That's
        // because `use_input_reg()` sets the eager/demand bit for any insts
        // whose result registers are used.
        //
        // We set the VCodeBuilder to "backward" mode, so we emit
        // blocks in reverse order wrt the BlockIndex sequence, and
        // emit instructions in reverse order within blocks.  Because
        // the machine backend calls `ctx.emit()` in forward order, we
        // collect per-IR-inst lowered instructions in `ir_insts`,
        // then reverse these and append to the VCode at the end of
        // each IR instruction.
        for inst in self.f.layout.block_insts(block).rev() {
            let data = &self.f.dfg.insts[inst];
            // A non-zero entry color marks a side-effecting instruction (see the
            // field's doc comment).
            let entry_color = self.side_effect_inst_entry_colors[inst];
            let has_side_effect = entry_color.get() != 0;

            // If  inst has been sunk to another location, skip it.
            if self.is_inst_sunk(inst) {
                // PLIRON: if a pending post-index fusion claimed this
                // inst, the fused inst still has to emit so that its
                // writeback result is defined. The sunk copy already
                // produced the load/store's value for its user, so the
                // fused inst's own result regs are dead here.
                if let Some((mi, _out)) = self.take_pending_postindex(inst) {
                    self.emit(mi);
                    let loc = self.srcloc(inst);
                    self.finish_ir_inst(loc);
                }
                continue;
            }

            // Are any outputs used at least once?
            let value_needed = self.is_any_inst_result_needed(inst);

            // Do we have to emit this instruction even though nothing uses its
            // results? Note that this is not the same question as
            // `has_side_effect` above: loads are colored as side-effecting so
            // that load merging cannot move one across a store, but a load that
            // is defined not to trap can simply be dropped when it is dead.
            let must_lower = must_lower_even_if_unused(self.f, inst);

            trace!(
                "lower_clif_block: {block}, {inst}, ({data:?}), is_branch {}, \
                 has_side_effect {has_side_effect}, must_lower {must_lower}, \
                 value_needed {value_needed}",
                data.opcode().is_branch(),
            );

            // Update scan state to color prior to this inst (as we are scanning
            // backward).
            self.cur_inst = Some(inst);
            if has_side_effect {
                self.cur_scan_entry_color = Some(entry_color);
            }

            // Skip lowering branches; these are handled separately
            // (see `lower_clif_branches()` below).
            if self.f.dfg.insts[inst].opcode().is_branch() {
                continue;
            }

            // Value defined by "inst" becomes live after it in normal
            // order, and therefore **before** in reversed order.
            // Only emit value label aliases if the instruction will be lowered
            // (otherwise we want to keep using the earlier label instead).
            self.emit_value_label_live_range_start_for_inst(inst, must_lower || value_needed);

            if lower_debug {
                if matches!(
                    self.f.dfg.insts[inst].opcode(),
                    crate::ir::Opcode::Iadd | crate::ir::Opcode::Isub
                ) {
                    eprintln!(
                        "lower {} {inst}@{block:?}: {} side_effect={} needed={} sunk={}",
                        self.f.name,
                        self.f.dfg.display_inst(inst),
                        has_side_effect,
                        value_needed,
                        self.is_inst_sunk(inst)
                    );
                }
            }
            // Normal instruction: codegen if the instruction is side-effecting
            // or any of its outputs is used.
            if must_lower || value_needed {
                if !has_side_effect && !must_lower && self.try_use_opportunistic_defs(block, inst) {
                    trace!(
                        "lowering: inst {}: {}: using opportunistic defs; skipping",
                        inst,
                        self.f.dfg.display_inst(inst)
                    );
                    continue;
                }

                trace!("lowering: inst {}: {}", inst, self.f.dfg.display_inst(inst));
                let temp_regs = match backend.lower(self, inst) {
                    Some(regs) => regs,
                    None => {
                        let ty = if self.num_outputs(inst) > 0 {
                            Some(self.output_ty(inst, 0))
                        } else {
                            None
                        };
                        return Err(CodegenError::Unsupported(format!(
                            "should be implemented in ISLE: inst = `{}`, type = `{:?}`",
                            self.f.dfg.display_inst(inst),
                            ty
                        )));
                    }
                };

                // The ISLE generated code emits its own registers to define
                // the instruction's lowered values in. However, other
                // instructions that use this SSA value will be lowered
                // assuming that the value is generated into a
                // pre-assigned, different, register.
                //
                // To connect the two, we set up "aliases" in the
                // VCodeBuilder that apply when it is building the Operand
                // table for the regalloc to use. These aliases effectively
                // rewrite any use of the pre-assigned register to the
                // register that was returned by the ISLE lowering logic.
                let results = self.f.dfg.inst_results(inst);
                debug_assert_eq!(temp_regs.len(), results.len());
                for (regs, &result) in temp_regs.iter().zip(results) {
                    let dsts = self.value_regs[result];
                    let mut regs = regs.regs().iter();
                    for &dst in dsts.regs().iter() {
                        let temp = regs.next().copied().unwrap_or(Reg::invalid_sentinel());
                        trace!("set vreg alias: {result:?} = {dst:?}, lowering = {temp:?}");
                        self.vregs.set_vreg_alias(dst, temp);
                    }
                }
            } else if let Some((mi, _out)) = self.take_pending_postindex(inst) {
                // PLIRON: this inst is the cand of a pending post-index
                // fusion; its normal lowering is skipped as dead, but
                // the fused inst still has to emit to define the
                // writeback result.
                self.emit(mi);
            }

            let start = self.vcode.vcode.num_insts();
            let loc = self.srcloc(inst);
            self.finish_ir_inst(loc);

            // If the instruction had a user stack map, forward it from the CLIF
            // to the vcode.
            if let Some(entries) = self.f.dfg.user_stack_map_entries(inst) {
                let end = self.vcode.vcode.num_insts();
                debug_assert!(end > start);
                debug_assert_eq!(
                    (start..end)
                        .filter(|i| self.vcode.vcode[InsnIndex::new(*i)].is_safepoint())
                        .count(),
                    1
                );
                for i in start..end {
                    let iix = InsnIndex::new(i);
                    if self.vcode.vcode[iix].is_safepoint() {
                        trace!(
                            "Adding user stack map from clif\n\n\
                                 {inst:?} `{}`\n\n\
                             to vcode\n\n\
                                 {iix:?} `{}`",
                            self.f.dfg.display_inst(inst),
                            &self.vcode.vcode[iix].pretty_print_inst(&mut Default::default()),
                        );
                        self.vcode
                            .add_user_stack_map(BackwardsInsnIndex::new(iix.index()), entries);
                        break;
                    }
                }
            }

            // If the CLIF instruction had debug tags, copy them to
            // the VCode. Place on all VCode instructions lowered from
            // this CLIF instruction.
            let debug_tags = self.f.debug_tags.get(inst);
            if !debug_tags.is_empty() && self.vcode.vcode.num_insts() > 0 {
                let end = self.vcode.vcode.num_insts();
                for i in start..end {
                    let backwards_index = BackwardsInsnIndex::new(i);
                    log::trace!(
                        "debug tags on {inst}; associating {debug_tags:?} with {backwards_index:?}"
                    );
                    self.vcode.add_debug_tags(backwards_index, debug_tags);
                }
            }

            // maybe insert random instruction
            if ctrl_plane.get_decision() {
                if ctrl_plane.get_decision() {
                    let imm: u64 = ctrl_plane.get_arbitrary();
                    let reg = self.alloc_tmp(crate::ir::types::I64).regs()[0];
                    I::gen_imm_u64(imm, reg).map(|inst| self.emit(inst));
                } else {
                    let imm: f64 = ctrl_plane.get_arbitrary();
                    let tmp = self.alloc_tmp(crate::ir::types::I64).regs()[0];
                    let reg = self.alloc_tmp(crate::ir::types::F64).regs()[0];
                    for inst in I::gen_imm_f64(imm, tmp, reg) {
                        self.emit(inst);
                    }
                }
            }
        }

        // Add the block params to this block.
        self.add_block_params(block)?;

        self.cur_scan_entry_color = None;
        Ok(())
    }

    fn add_block_params(&mut self, block: Block) -> CodegenResult<()> {
        for &param in self.f.dfg.block_params(block) {
            for &reg in self.value_regs[param].regs() {
                let vreg = reg.to_virtual_reg().unwrap();
                self.vcode.add_block_param(vreg);
            }
        }
        Ok(())
    }

    fn get_value_labels<'a>(&'a self, val: Value, depth: usize) -> Option<&'a [ValueLabelStart]> {
        if let Some(ref values_labels) = self.f.dfg.values_labels {
            debug_assert!(self.f.dfg.value_is_real(val));
            trace!(
                "get_value_labels: val {} -> {:?}",
                val,
                values_labels.get(&val)
            );
            match values_labels.get(&val) {
                Some(&ValueLabelAssignments::Starts(ref list)) => Some(&list[..]),
                Some(&ValueLabelAssignments::Alias { value, .. }) if depth < 10 => {
                    self.get_value_labels(value, depth + 1)
                }
                _ => None,
            }
        } else {
            None
        }
    }

    fn emit_value_label_marks_for_value(&mut self, val: Value, allow_alias: bool) {
        let regs = self.value_regs[val];
        if regs.len() > 1 {
            return;
        }
        let reg = regs.only_reg().unwrap();

        if let Some(label_starts) = self.get_value_labels(val, if allow_alias { 0 } else { !0 }) {
            let labels = label_starts
                .iter()
                .map(|&ValueLabelStart { label, .. }| label)
                .collect::<FxHashSet<_>>();
            for label in labels {
                trace!(
                    "value labeling: defines val {:?} -> reg {:?} -> label {:?}",
                    val, reg, label,
                );
                self.vcode.add_value_label(reg, label);
            }
        }
    }

    fn emit_value_label_live_range_start_for_inst(&mut self, inst: Inst, allow_alias: bool) {
        if self.f.dfg.values_labels.is_none() {
            return;
        }

        trace!(
            "value labeling: srcloc {}: inst {}",
            self.srcloc(inst),
            inst
        );
        for &val in self.f.dfg.inst_results(inst) {
            self.emit_value_label_marks_for_value(val, allow_alias);
        }
    }

    fn emit_value_label_live_range_start_for_block_args(&mut self, block: Block) {
        if self.f.dfg.values_labels.is_none() {
            return;
        }

        trace!("value labeling: block {}", block);
        for &arg in self.f.dfg.block_params(block) {
            self.emit_value_label_marks_for_value(arg, true);
        }
        self.finish_ir_inst(Default::default());
    }

    fn finish_ir_inst(&mut self, loc: RelSourceLoc) {
        // The VCodeBuilder builds in reverse order (and reverses at
        // the end), but `ir_insts` is in forward order, so reverse
        // it.
        // PLIRON: detach movs queued by `out_detach` belong at the end
        // of this IR-inst's emitted sequence — after the call whose
        // `defs` write the tmp vregs they copy out of.
        self.ir_insts.extend(self.pending_out_movs.drain(..));
        for inst in self.ir_insts.drain(..).rev() {
            self.vcode.push(inst, loc);
        }
    }

    fn finish_bb(&mut self) {
        self.vcode.end_bb();
    }

    fn lower_clif_branch<B: LowerBackend<MInst = I>>(
        &mut self,
        backend: &B,
        // Lowered block index:
        bindex: BlockIndex,
        // Original CLIF block:
        block: Block,
        branch: Inst,
        targets: &[MachLabel],
    ) -> CodegenResult<()> {
        trace!(
            "lower_clif_branch: block {} branch {:?} targets {:?}",
            block, branch, targets,
        );
        // When considering code-motion opportunities, consider the current
        // program point to be this branch.
        self.cur_inst = Some(branch);
        // PLIRON: the branch is itself a side-effecting instruction, so its
        // entry color describes the program point at which it executes.
        // Without this, `cur_scan_entry_color` is stale/`None` here and
        // `get_value_as_source_or_const` can never classify a load
        // immediately feeding the branch (e.g. `brif (icmp (load ..) x)`) as
        // sinkable, so `cmp reg, [mem]` folding never fires at branches.
        self.cur_scan_entry_color = Some(self.side_effect_inst_entry_colors[branch]);

        // Lower the branch in ISLE.
        backend
            .lower_branch(self, branch, targets)
            .unwrap_or_else(|| {
                panic!(
                    "should be implemented in ISLE: branch = `{}`",
                    self.f.dfg.display_inst(branch),
                )
            });
        let loc = self.srcloc(branch);
        self.finish_ir_inst(loc);
        // Add block param outputs for current block.
        self.lower_branch_blockparam_args(bindex);
        // PLIRON (`PLIRON_ZFRESH` bit 0): fresh zero materializations
        // emitted while collecting edge arguments were pushed after the
        // branch in the backwards builder, so they land before the branch
        // in final forward order. Flush them separately rather than
        // mixing them into the branch's own emission group.
        self.finish_ir_inst(loc);
        Ok(())
    }

    fn lower_branch_blockparam_args(&mut self, block: BlockIndex) {
        let mut branch_arg_vregs: SmallVec<[Reg; 16]> = smallvec![];

        // TODO: why not make `block_order` public?
        let (branch, succs) = self.vcode.block_order().succ_indices(block);
        let n_succs = succs.len();
        let is_table = branch.is_some_and(|i| self.f.dfg.insts[i].opcode() == crate::ir::Opcode::BrTable);
        // PLIRON: deduplicated `br_table` edges (`PLIRON_EDGEDEDUP`) repeat
        // a split-edge successor; regalloc2 must see each CFG edge once (a
        // repeated one reads as a critical edge). Such successors carry no
        // args — those sit on the edge block's own jump.
        let mut seen_succs: Option<FxHashSet<BlockIndex>> = (is_table
            && crate::machinst::blockorder::edge_dedup_enabled())
        .then(FxHashSet::default);
        for succ_idx in 0..n_succs {
            if let Some(seen) = seen_succs.as_mut() {
                let succ = self.vcode.block_order().succ_indices(block).1[succ_idx];
                if !seen.insert(succ) {
                    continue;
                }
            }
            branch_arg_vregs.clear();
            let (succ, args) = self.collect_block_call(block, succ_idx, &mut branch_arg_vregs);
            self.vcode.add_succ(succ, args);
        }
    }

    fn collect_branch_and_targets(
        &self,
        bindex: BlockIndex,
        _bb: Block,
        targets: &mut SmallVec<[MachLabel; 2]>,
    ) -> Option<Inst> {
        targets.clear();
        let (opt_inst, succs) = self.vcode.block_order().succ_indices(bindex);
        targets.extend(succs.iter().map(|succ| MachLabel::from_block(*succ)));
        opt_inst
    }

    /// Collect the outgoing block-call arguments for a given edge out
    /// of a lowered block.
    fn collect_block_call<'a>(
        &mut self,
        block: BlockIndex,
        succ_idx: usize,
        buffer: &'a mut SmallVec<[Reg; 16]>,
    ) -> (BlockIndex, &'a [Reg]) {
        let block_order = self.vcode.block_order();
        let (_, succs) = block_order.succ_indices(block);
        let succ = succs[succ_idx];
        let this_lb = block_order.lowered_order()[block.index()];
        let succ_lb = block_order.lowered_order()[succ.index()];

        let (branch_inst, succ_idx) = match (this_lb, succ_lb) {
            (_, LoweredBlock::CriticalEdge { .. }) => {
                // The successor is a split-critical-edge block. In this
                // case, this block-call has no arguments, and the
                // arguments go on the critical edge block's unconditional
                // branch instead.
                return (succ, &[]);
            }
            (LoweredBlock::CriticalEdge { pred, succ_idx, .. }, _) => {
                // This is a split-critical-edge block. In this case, our
                // block-call has the arguments that in the CLIF appear in
                // the predecessor's branch to this edge.
                let branch_inst = self.f.layout.last_inst(pred).unwrap();
                (branch_inst, succ_idx as usize)
            }

            (this, _) => {
                let block = this.orig_block().unwrap();
                // Ordinary block, with an ordinary block as
                // successor. Take the arguments from the branch.
                let branch_inst = self.f.layout.last_inst(block).unwrap();
                (branch_inst, succ_idx)
            }
        };

        let block_call = self.f.dfg.insts[branch_inst]
            .branch_destination(&self.f.dfg.jump_tables, &self.f.dfg.exception_tables)[succ_idx];
        for arg in block_call.args(&self.f.dfg.value_lists) {
            match arg {
                BlockArg::Value(arg) => {
                    debug_assert!(self.f.dfg.value_is_real(arg));
                    let regs = if let Some(regs) = self.fresh_zero_in_regs(arg, 1) {
                        regs
                    } else {
                        self.put_value_in_regs(arg)
                    };
                    buffer.extend_from_slice(regs.regs());
                }
                BlockArg::TryCallRet(i) => {
                    let regs = self.try_call_rets.get(&branch_inst).unwrap()[i as usize]
                        .map(|r| r.to_reg());
                    buffer.extend_from_slice(regs.regs());
                }
                BlockArg::TryCallExn(i) => {
                    let reg =
                        self.try_call_payloads.get(&branch_inst).unwrap()[i as usize].to_reg();
                    buffer.push(reg);
                }
            }
        }
        (succ, &buffer[..])
    }

    /// Lower the function.
    pub fn lower<B: LowerBackend<MInst = I>>(
        mut self,
        backend: &B,
        ctrl_plane: &mut ControlPlane,
    ) -> CodegenResult<VCode<I>> {
        trace!("about to lower function: {:?}", self.f);

        self.vcode.init_retval_area(&mut self.vregs)?;

        // Get the pinned reg here (we only parameterize this function on `B`,
        // not the whole `Lower` impl).
        self.pinned_reg = backend.maybe_pinned_reg();

        self.vcode.set_entry(BlockIndex::new(0));

        // Reused vectors for branch lowering.
        let mut targets: SmallVec<[MachLabel; 2]> = SmallVec::new();

        // Main lowering loop over lowered blocks.
        let num_blocks = self.vcode.block_order().lowered_order().len();
        for i in (0..num_blocks).rev() {
            // We index into the (immutable) lowered order one block at a time,
            // copying the block out, so that the immutable borrow of
            // `self.vcode` ends immediately and leaves `&mut self` free for
            // lowering below.
            let bindex = BlockIndex::new(i);
            let lb = self.vcode.block_order().lowered_order()[i];

            // Lower the block body in reverse order (see comment in
            // `lower_clif_block()` for rationale).

            // End branch.
            if let Some(bb) = lb.orig_block() {
                if let Some(branch) = self.collect_branch_and_targets(bindex, bb, &mut targets) {
                    let branch_start = self.vcode.vcode.num_insts();
                    self.lower_clif_branch(backend, bindex, bb, branch, &targets)?;
                    self.finish_ir_inst(self.srcloc(branch));

                    // Branch instructions like try_call can also be safepoints
                    // that need stack maps. Forward the stack map from the CLIF
                    // branch to the VCode safepoint, just like we do for
                    // non-branch instructions in `lower_clif_block`.
                    if let Some(entries) = self.f.dfg.user_stack_map_entries(branch) {
                        let branch_end = self.vcode.vcode.num_insts();
                        for i in branch_start..branch_end {
                            let iix = InsnIndex::new(i);
                            if self.vcode.vcode[iix].is_safepoint() {
                                self.vcode.add_user_stack_map(
                                    BackwardsInsnIndex::new(iix.index()),
                                    entries,
                                );
                                break;
                            }
                        }
                    }

                    // Likewise forward debug tags on the CLIF branch (e.g.
                    // a `try_call`) to the VCode call instruction(s) it was
                    // lowered to. Skip the non-call instructions (jumps to
                    // the normal-return block) so that tags are not
                    // duplicated at the call's return address.
                    let debug_tags = self.f.debug_tags.get(branch);
                    if !debug_tags.is_empty() {
                        let branch_end = self.vcode.vcode.num_insts();
                        for i in branch_start..branch_end {
                            let iix = InsnIndex::new(i);
                            if self.vcode.vcode[iix].call_type() == crate::machinst::CallType::None
                            {
                                continue;
                            }
                            let backwards_index = BackwardsInsnIndex::new(i);
                            log::trace!(
                                "debug tags on {branch}; associating {debug_tags:?} with {backwards_index:?}"
                            );
                            self.vcode.add_debug_tags(backwards_index, debug_tags);
                        }
                    }
                }
            } else {
                // If no orig block, this must be a pure edge block;
                // get the successor and emit a jump. This block has
                // no block params; and this jump's block-call args
                // will be filled in by
                // `lower_branch_blockparam_args`.
                let succ = self.vcode.block_order().succ_indices(bindex).1[0];
                self.emit(I::gen_jump(MachLabel::from_block(succ)));
                self.finish_ir_inst(Default::default());
                self.lower_branch_blockparam_args(bindex);
                // PLIRON: as in `lower_clif_branch`, flush any fresh-zero
                // materializations emitted while collecting this edge's
                // block arguments before the block boundary.
                self.finish_ir_inst(Default::default());
            }

            // Original block body.
            if let Some(bb) = lb.orig_block() {
                self.lower_clif_block(backend, bb, ctrl_plane)?;
                self.emit_value_label_live_range_start_for_block_args(bb);
            }

            if bindex.index() == 0 {
                // Set up the function with arg vreg inits.
                self.gen_arg_setup();
                self.finish_ir_inst(Default::default());
            }

            self.finish_bb();

            // Check for any deferred vreg-temp allocation errors, and
            // bubble one up at this time if it exists.
            if let Some(e) = self.vregs.take_deferred_error() {
                return Err(e);
            }
        }

        // PLIRON: `PLIRON_VREGMAP=<substr>` dumps the CLIF Value -> vcode
        // vreg map (correlates `PLIRON_RA2_EDITS` decisions back to CLIF
        // vregs); `all` matches every function.
        if std::env::var("PLIRON_VREGMAP")
            .ok()
            .map(|pat| {
                pat == "all" || (!pat.is_empty() && format!("{}", self.f.name).contains(&pat))
            })
            .unwrap_or(false)
        {
            let mut out = alloc::string::String::new();
            for (v, regs) in self.value_regs.iter() {
                if regs.is_invalid() {
                    continue;
                }
                out.push_str(&format!("{}:", v));
                for r in regs.regs() {
                    out.push_str(&format!(" {:?}", r));
                }
                out.push('\n');
            }
            eprintln!("==== vregmap {} ====\n{}", self.f.name, out);
        }

        // Now that we've emitted all instructions into the
        // VCodeBuilder, let's build the VCode.
        trace!(
            "built vcode:\n{:?}Backwards {:?}",
            &self.vregs, &self.vcode.vcode
        );
        let vcode = self.vcode.build(self.vregs);

        Ok(vcode)
    }

    fn value_use_state(&self, val: Value) -> ValueUseState {
        let val = map_to_first_result(self.f, val);
        self.value_ir_uses[val]
    }

    pub fn value_is_unused(&self, val: Value) -> bool {
        self.value_lowered_uses[val] == 0
    }

    /// PLIRON: the number of direct uses of `val` in the input IR (0, 1,
    /// or 2 for two or more), without the transitive `Multiple` mark that
    /// `value_ir_uses` gives every producer under a multiply-used
    /// consumer (a loop accumulator passed on the back edge and returned).
    pub fn value_direct_use_count(&self, val: Value) -> u8 {
        self.value_direct_uses[self.f.dfg.resolve_aliases(val)]
    }

    /// Does this value still have uses to serve at the current point in the
    /// lowering scan? If not, a lowering may be elided.
    pub(crate) fn value_lowered_used(&self, val: Value) -> bool {
        self.value_lowered_uses[val] > 0
    }

    pub fn block_successor_label(&self, block: Block, succ: usize) -> MachLabel {
        trace!("block_successor_label: block {block} succ {succ}");
        let lowered = self
            .vcode
            .block_order()
            .lowered_index_for_block(block)
            .expect("Unreachable block");
        trace!(" -> lowered block {lowered:?}");
        let (_, succs) = self.vcode.block_order().succ_indices(lowered);
        trace!(" -> succs {succs:?}");
        let succ_block = *succs.get(succ).expect("Successor index out of range");
        MachLabel::from_block(succ_block)
    }
}

/// Map any `Value` to the first `Value` defined by its defining
/// instruction. (Leaves values defined by blockparams
/// identity-mapped.)
fn map_to_first_result(f: &Function, val: Value) -> Value {
    match f.dfg.value_def(val) {
        ValueDef::Result(_, idx) if idx == 0 => val,
        ValueDef::Result(inst, _) => f.dfg.inst_results(inst)[0],
        _ => val,
    }
}

/// Pre-analysis: compute `value_ir_uses`. See comment on
/// `ValueUseState` for a description of what this analysis
/// computes.
fn compute_use_states(
    f: &Function,
    sret_param: Option<Value>,
) -> (
    SecondaryMap<Value, ValueUseState>,
    SecondaryMap<Value, u8>,
    SecondaryMap<Value, bool>,
    SecondaryMap<Value, bool>,
    SecondaryMap<Value, u32>,
) {
    // We perform the analysis without recursion, so we don't
    // overflow the stack on long chains of ops in the input.
    //
    // This is sort of a hybrid of a "shallow use-count" pass and
    // a DFS. We iterate over all instructions and mark their args
    // as used. However when we increment a use-count to
    // "Multiple" we push its args onto the stack and do a DFS,
    // immediately marking the whole dependency tree as
    // Multiple. Doing both (shallow use-counting over all insts,
    // and deep Multiple propagation) lets us trim both
    // traversals, stopping recursion when a node is already at
    // the appropriate state.
    //
    // In particular, note that the *coarsening* into {Unused,
    // Once, Multiple} is part of what makes this pass more
    // efficient than a full indirect-use-counting pass.

    let mut value_ir_uses = SecondaryMap::with_default(ValueUseState::Unused);
    let mut value_direct_uses = SecondaryMap::with_default(0u8);
    let mut value_non_amode_use = SecondaryMap::with_default(false);
    let mut value_reg_use = SecondaryMap::with_default(false);
    // PLIRON: block live-in counts — uses of values defined in a
    // different block — as a register-pressure proxy for
    // `amode_shareable`.
    let mut block_liveins = SecondaryMap::with_default(0u32);

    // Step 1: call `mark_use` on every use. When a value is used
    // multiple times, it is pushed into `multiple_stack`, which we
    // use to do the graph-walk that propagates multiplicity below.
    let mut multiple_stack: SmallVec<[Value; 16]> = smallvec![];

    if let Some(sret_param) = sret_param {
        // There's an implicit use of the struct-return parameter in each
        // copy of the function epilogue, which we count here.
        value_ir_uses[sret_param] = ValueUseState::Multiple;
        multiple_stack.push(sret_param);
        value_direct_uses[sret_param] = 2;
        value_non_amode_use[sret_param] = true;
        value_reg_use[sret_param] = true;
    }

    let mut mark_use = |val: Value, multiple_stack: &mut SmallVec<[Value; 16]>| {
        let val = map_to_first_result(f, val);
        let old = value_ir_uses[val];
        value_ir_uses[val].inc();
        if value_ir_uses[val] == ValueUseState::Multiple && old != ValueUseState::Multiple {
            multiple_stack.push(val);
        }
    };

    // Find the args for the inst corresponding to the given value.
    let uses = |value: Value| {
        trace!(" -> pushing args for {} onto stack", value);
        if let ValueDef::Result(src_inst, _) = f.dfg.value_def(value) {
            Some(f.dfg.inst_values(src_inst))
        } else {
            None
        }
    };

    // Do a DFS through `value_ir_uses` to mark a subtree as
    // Multiple.
    for block in f.layout.blocks() {
    for inst in f.layout.block_insts(block) {
        // Iterate over all values used by all instructions, noting an
        // additional use on each operand.
        let arg_count = f.dfg.inst_args(inst).len();
        for (pos, arg) in f.dfg.inst_values(inst).enumerate() {
            debug_assert!(f.dfg.value_is_real(arg));
            // PLIRON: mark uses that cannot fold into a memory
            // addressing mode — everything but the address operand of
            // a plain load/store (and any branch/table arg, which
            // `inst_values` appends past `inst_args`).
            if pos >= arg_count || !arg_is_mem_addr(&f.dfg.insts[inst], pos) {
                value_non_amode_use[arg] = true;
                if pos >= arg_count
                    || (!arg_is_lea_base(f, inst, pos)
                        && !(pliron_x64_atomic_amode()
                            && arg_is_x64_atomic_addr(&f.dfg.insts[inst], pos)))
                {
                    value_reg_use[arg] = true;
                }
            }
            // PLIRON: cross-block uses inflate the block's live-in
            // pressure (params count as defs in their own block).
            let def_block = match f.dfg.value_def(arg) {
                ValueDef::Result(d, _) => f.layout.inst_block(d),
                ValueDef::Param(b, _) => Some(b),
                _ => None,
            };
            if def_block != Some(block) {
                block_liveins[block] = block_liveins[block].saturating_add(1);
            }
            // PLIRON: count direct uses of the exact SSA value before the
            // upstream multiplicity walk maps through first-result aliases;
            // the sinking consumer test below compares against this exact
            // operand value.
            value_direct_uses[arg] = value_direct_uses[arg].saturating_add(1);
            mark_use(arg, &mut multiple_stack);
        }
    }

    // Step 2: propagate multiplicity. `Multiple` is
    // transitive/contagious: if we can lower any value `v` multiple
    // times, that might involve lowering its uses multiple times, and
    // their uses, and so on, depending on how deep a lowering rule
    // matches.
    while let Some(value) = multiple_stack.pop() {
        for u in uses(value).into_iter().flatten() {
            mark_use(u, &mut multiple_stack);
        }
    }

    }

    // PLIRON: roll the per-block pressure up to per-value — the kept
    // base's register would live in its def block and every use block.
    let mut value_max_pressure = SecondaryMap::with_default(0u32);
    for block in f.layout.blocks() {
        let p = block_liveins[block];
        if p == 0 {
            continue;
        }
        for inst in f.layout.block_insts(block) {
            for arg in f.dfg.inst_values(inst) {
                if p > value_max_pressure[arg] {
                    value_max_pressure[arg] = p;
                }
            }
            // The def side of every value produced here counts too —
            // its register is live from this block onward.
            for &res in f.dfg.inst_results(inst) {
                if p > value_max_pressure[res] {
                    value_max_pressure[res] = p;
                }
            }
        }
    }

    (
        value_ir_uses,
        value_direct_uses,
        value_non_amode_use,
        value_reg_use,
        value_max_pressure,
    )
}

/// PLIRON: is the `pos`'th arg of `inst` the variable operand of an
/// `iadd x, iconst` whose `x` is an `i64` two-register sum that x64's
/// `to_amode_add` -> `amode_imm_reg_iadd_i64` actually folds into `lea k(a, b)`?
/// Restricting to `i64`, `i32`-fitting `K`, and non-`iconst` addends of `x`
/// guarantees `x` needs no register at `inst` (without it, `x = iadd(a, c1)`
/// cannot fold `c1 + K` under multi-use `pliron_iadd_su_iconst` and instead
/// materializes `c1` into a register).
fn arg_is_lea_base(f: &Function, inst: Inst, pos: usize) -> bool {
    use crate::ir::InstructionData::*;
    let Binary { opcode: Opcode::Iadd, args } = f.dfg.insts[inst] else {
        return false;
    };
    if pos > 1 {
        return false;
    }
    let val = f.dfg.resolve_aliases(args[pos]);
    if f.dfg.value_type(val) != crate::ir::types::I64 {
        return false;
    }
    let other = f.dfg.resolve_aliases(args[1 - pos]);
    let is_imm32 = matches!(
        f.dfg.value_def(other).inst().map(|d| &f.dfg.insts[d]),
        Some(UnaryImm { opcode: Opcode::Iconst, imm })
            if i32::try_from(imm.bits()).is_ok()
    );
    if !is_imm32 {
        return false;
    }
    let Some(vi) = f.dfg.value_def(val).inst() else {
        return false;
    };
    let Binary { opcode: Opcode::Iadd, args: vargs } = f.dfg.insts[vi] else {
        return false;
    };
    let is_const = |v: Value| {
        let v = f.dfg.resolve_aliases(v);
        matches!(
            f.dfg.value_def(v).inst().map(|d| &f.dfg.insts[d]),
            Some(UnaryImm { opcode: Opcode::Iconst, .. })
        )
    };
    !is_const(vargs[0]) && !is_const(vargs[1])
}

/// PLIRON: is the `pos`'th arg of `inst` a load/store address operand —
/// the one slot that can fold an `iadd` into a reg+reg / reg+imm
/// addressing mode? Only plain loads/stores qualify; atomic or
/// non-memory uses are "real" uses by definition.
/// PLIRON (`PLIRON_X64_ATOMIC_AMODE`, default on, `=0` off): treat `AtomicCas`/`AtomicRmw`
/// address operand (`pos == 0`) as an amode use for `value_reg_use` (x86-64
/// `PLIRON_X64_SUAMODE_LEA`), so `to_amode` folds `iadd(base, imm32)` directly
/// into `lock cmpxchg` / `lock xadd` / `xchg` instead of emitting a separate
/// `lea`. Leaves `value_non_amode_use` untouched (aarch64 atomics take `[Xn]`
/// only and have no immediate displacement).
#[inline]
fn pliron_x64_atomic_amode() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X64_ATOMIC_AMODE").as_deref() != Ok("0"))
}

fn arg_is_x64_atomic_addr(data: &InstructionData, pos: usize) -> bool {
    matches!(
        data,
        InstructionData::AtomicCas { .. } | InstructionData::AtomicRmw { .. }
    ) && pos == 0
}

fn arg_is_mem_addr(data: &InstructionData, pos: usize) -> bool {
    use crate::ir::InstructionData::*;
    match data {
        Load { .. } | LoadNoOffset { .. } => pos == 0,
        Store { .. } | StoreNoOffset { .. } => pos == 1,
        _ => false,
    }
}

/// Function-level queries.
impl<'func, I: VCodeInst> Lower<'func, I> {
    pub fn dfg(&self) -> &DataFlowGraph {
        &self.f.dfg
    }

    /// Get the `Callee`.
    pub fn abi(&self) -> &Callee<I::ABIMachineSpec> {
        self.vcode.abi()
    }

    /// Get the `Callee`.
    pub fn abi_mut(&mut self) -> &mut Callee<I::ABIMachineSpec> {
        self.vcode.abi_mut()
    }
}

/// Instruction input/output queries.
impl<'func, I: VCodeInst> Lower<'func, I> {
    /// Get the instdata for a given IR instruction.
    pub fn data(&self, ir_inst: Inst) -> &InstructionData {
        &self.f.dfg.insts[ir_inst]
    }

    /// Likewise, but starting with a GlobalValue identifier.
    pub fn symbol_value_data<'b>(
        &'b self,
        global_value: GlobalValue,
    ) -> Option<(&'b ExternalName, RelocDistance, i64)> {
        let gvdata = &self.f.global_values[global_value];
        match gvdata {
            &GlobalValueData::Symbol {
                ref name,
                ref offset,
                colocated,
                ..
            } => {
                let offset = offset.bits();
                let dist = if colocated {
                    RelocDistance::Near
                } else {
                    RelocDistance::Far
                };
                Some((name, dist, offset))
            }
            _ => None,
        }
    }

    /// Returns the memory flags of a given memory access.
    pub fn memflags(&self, ir_inst: Inst) -> Option<MachMemFlags> {
        match &self.f.dfg.insts[ir_inst] {
            &InstructionData::AtomicCas { flags, .. } => Some(self.f.dfg.mem_flags[flags].into()),
            &InstructionData::AtomicRmw { flags, .. } => Some(self.f.dfg.mem_flags[flags].into()),
            &InstructionData::Load { flags, .. }
            | &InstructionData::LoadNoOffset { flags, .. }
            | &InstructionData::Store { flags, .. } => Some(self.f.dfg.mem_flags[flags].into()),
            &InstructionData::StoreNoOffset { flags, .. } => {
                Some(self.f.dfg.mem_flags[flags].into())
            }
            _ => None,
        }
    }

    /// Get the source location for a given instruction.
    pub fn srcloc(&self, ir_inst: Inst) -> RelSourceLoc {
        self.f.rel_srclocs()[ir_inst]
    }

    /// Get the number of inputs to the given IR instruction. This is a count only of the Value
    /// arguments to the instruction: block arguments will not be included in this count.
    pub fn num_inputs(&self, ir_inst: Inst) -> usize {
        self.f.dfg.inst_args(ir_inst).len()
    }

    /// Get the number of outputs to the given IR instruction.
    pub fn num_outputs(&self, ir_inst: Inst) -> usize {
        self.f.dfg.inst_results(ir_inst).len()
    }

    /// Get the type for an instruction's input.
    pub fn input_ty(&self, ir_inst: Inst, idx: usize) -> Type {
        self.value_ty(self.input_as_value(ir_inst, idx))
    }

    /// Get the type for a value.
    pub fn value_ty(&self, val: Value) -> Type {
        self.f.dfg.value_type(val)
    }

    /// Get the type for an instruction's output.
    pub fn output_ty(&self, ir_inst: Inst, idx: usize) -> Type {
        self.f.dfg.value_type(self.f.dfg.inst_results(ir_inst)[idx])
    }

    /// Get the value of a constant instruction (`iconst`, etc.) as a 64-bit
    /// value, if possible.
    pub fn get_constant(&self, ir_inst: Inst) -> Option<u64> {
        let c = is_constant_64bit(self.f, ir_inst)?;

        // The upper bits must be zero, enforced during legalization and by
        // the CLIF verifier.
        debug_assert_eq!(c, {
            let input_size = self.output_ty(ir_inst, 0).bits() as u64;
            let shift = 64 - input_size;
            (c << shift) >> shift
        });

        Some(c)
    }

    /// Get the input as one of two options other than a direct register:
    ///
    /// - An instruction, given that it is effect-free or able to sink its
    ///   effect to the current instruction being lowered, and given it has only
    ///   one output, and if effect-ful, given that this is the only use;
    /// - A constant, if the value is a constant.
    ///
    /// The instruction input may be available in either of these forms.  It may
    /// be available in neither form, if the conditions are not met; if so, use
    /// `put_input_in_regs()` instead to get it in a register.
    ///
    /// If the backend merges the effect of a side-effecting instruction, it
    /// must call `sink_inst()`. When this is called, it indicates that the
    /// effect has been sunk to the current scan location. The sunk
    /// instruction's result(s) must have *no* uses remaining, because it will
    /// not be codegen'd (it has been integrated into the current instruction).
    pub fn input_as_value(&self, ir_inst: Inst, idx: usize) -> Value {
        let val = self.f.dfg.inst_args(ir_inst)[idx];
        debug_assert!(self.f.dfg.value_is_real(val));
        val
    }

    /// Resolves a particular input of an instruction to the `Value` that it is
    /// represented with.
    ///
    /// For more information see [`Lower::get_value_as_source_or_const`].
    pub fn get_input_as_source_or_const(&self, ir_inst: Inst, idx: usize) -> NonRegInput {
        let val = self.input_as_value(ir_inst, idx);
        self.get_value_as_source_or_const(val)
    }

    /// PLIRON: can `val` reach the instruction currently being lowered
    /// through a chain of single-use, non-side-effecting instructions?
    ///
    /// The transitive `ValueUseState` multiplicity mark is deliberately
    /// conservative: once any downstream value is multiply-used, every
    /// producer in its operand cone becomes `Multiple`. That is necessary
    /// for arbitrary pure-producer forwarding, but it is stronger than the
    /// question asked when sinking a side-effecting instruction. If the
    /// side-effecting instruction's one direct use is an `icmp`, that
    /// compare's one direct use is a `select` currently being lowered,
    /// and the intervening nodes are otherwise pure, then lowering the
    /// select emits the compare (and hence the sunk load) exactly once no
    /// matter how often the select's own result is used afterwards.
    ///
    /// Walks backwards from `cur_inst` rather than forward from `val`:
    /// use counts do not record which instruction owns the one use, so the
    /// path is proven by operands. The small fuel bounds the cost; all
    /// interesting backend fusion chains (load -> compare -> select/brif,
    /// sometimes with an extend/cast in between) are shorter than this.
    /// `PLIRON_SINKCHAIN=0` restores the original direct-operand test.
    fn pure_single_use_chain_to_cur(&self, val: Value) -> bool {
        static SINKCHAIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let chain = *SINKCHAIN
            .get_or_init(|| std::env::var("PLIRON_SINKCHAIN").as_deref() != Ok("0"));
        let Some(cur_inst) = self.cur_inst else {
            return false;
        };
        let val = self.f.dfg.resolve_aliases(val);
        if !chain {
            return self
                .f
                .dfg
                .inst_values(cur_inst)
                .any(|a| self.f.dfg.resolve_aliases(a) == val);
        }
        self.pure_single_use_chain_reaches(cur_inst, val, 4)
    }

    fn pure_single_use_chain_reaches(&self, inst: Inst, val: Value, fuel: usize) -> bool {
        for arg in self.f.dfg.inst_values(inst) {
            let arg = self.f.dfg.resolve_aliases(arg);
            if arg == val {
                return true;
            }
            if fuel == 0 || self.value_direct_uses[arg] != 1 {
                continue;
            }
            // An intermediate that an earlier-lowered instruction already
            // put in a register (a rule that matched through its one
            // user, e.g. x64's `lea` for `(uextend (icmp ..) + n) - 1`)
            // is lowered on its own as well, and that copy reads `val`
            // from a register: sinking `val` into `cur_inst` would leave
            // it unemitted. Users are lowered before their defs, so every
            // such materialization has happened by now (the same argument
            // as the `value_lowered_uses[val] == 0` test of the caller).
            if self.value_lowered_uses[arg] != 0 {
                continue;
            }
            let ValueDef::Result(def_inst, _) = self.f.dfg.value_def(arg) else {
                continue;
            };
            // Only look through single-output instructions that are pure
            // for lowering purposes. A side-effecting intermediate would
            // have its own motion/duplication constraints; colors handle
            // the outermost side-effecting producer being sunk. A
            // multi-output intermediate can be demanded by its other
            // result even when this result is single-use, so it does not
            // prove the chain is emitted only as part of `cur_inst`.
            if self.num_outputs(def_inst) != 1
                || self.side_effect_inst_entry_colors[def_inst].get() != 0
            {
                continue;
            }
            if self.pure_single_use_chain_reaches(def_inst, val, fuel - 1) {
                return true;
            }
        }
        false
    }

    /// Resolves a `Value` definition to the source instruction it came from
    /// plus whether it's a unique-use of that instruction.
    ///
    /// This function is the workhorse of pattern-matching in ISLE which enables
    /// combining multiple instructions together. This is used implicitly in
    /// patterns such as `(iadd x (iconst y))` where this function is used to
    /// extract the `(iconst y)` operand.
    ///
    /// At its core this function is a wrapper around
    /// [`DataFlowGraph::value_def`]. This function applies a filter on top of
    /// that, however, to determine when it is actually safe to "look through"
    /// the `val` definition here and view the underlying instruction. This
    /// protects against duplicating side effects, such as loads, for example.
    ///
    /// Internally this uses the data computed from `compute_use_states` along
    /// with other instruction properties to know what to return.
    pub fn get_value_as_source_or_const(&self, val: Value) -> NonRegInput {
        trace!(
            "get_input_for_val: val {} at cur_inst {:?} cur_scan_entry_color {:?}",
            val, self.cur_inst, self.cur_scan_entry_color,
        );
        let inst = match self.f.dfg.value_def(val) {
            // OK to merge source instruction if we have a source
            // instruction, and one of these two conditions hold:
            //
            // - It has no side-effects.
            //
            // - It has a side-effect, has one output value, that one
            //   output has only one use, directly or indirectly (so
            //   cannot be duplicated -- see comment on
            //   `ValueUseState`), and the instruction's color is *one
            //   less than* the current scan color.
            //
            //   This latter set of conditions is testing whether a
            //   side-effecting instruction can sink to the current scan
            //   location; this is possible if the in-color of this inst is
            //   equal to the out-color of the producing inst, so no other
            //   side-effecting ops occur between them (which will only be true
            //   if they are in the same BB, because color increments at each BB
            //   start).
            //
            //   If it is actually sunk, then in `merge_inst()`, we update the
            //   scan color so that as we scan over the range past which the
            //   instruction was sunk, we allow other instructions (that came
            //   prior to the sunk instruction) to sink.
            ValueDef::Result(src_inst, result_idx) => {
                // A non-zero entry color marks a side-effecting instruction (see
                // the field's doc comment).
                let src_entry_color = self.side_effect_inst_entry_colors[src_inst];
                let src_side_effect = src_entry_color.get() != 0;
                trace!(" -> src inst {}", self.f.dfg.display_inst(src_inst));
                trace!(" -> has lowering side effect: {}", src_side_effect);
                if !src_side_effect {
                    // Otherwise if this instruction has no side effects and the
                    // value is used only once then we can look through it with
                    // a "unique" tag. A non-unique `Use` can be shown for other
                    // values ensuring consumers know how it's computed but that
                    // it's not available to omit.
                    if self.value_ir_uses[val] == ValueUseState::Once {
                        InputSourceInst::UniqueUse(src_inst, result_idx)
                    } else {
                        InputSourceInst::Use(src_inst, result_idx)
                    }
                } else {
                    // Side-effect: test whether this is the only use of the
                    // only result of the instruction, and whether colors allow
                    // the code-motion. PLIRON: the upstream
                    // `value_ir_uses == Once`
                    // test requires the whole downstream def-DAG to be
                    // uniquely used; we additionally allow the value to have
                    // exactly one *direct* use, by `cur_inst` itself: the
                    // consumer is emitted exactly once, so an inst fused into
                    // it is too, regardless of how often the consumer's own
                    // result is used downstream (the classic case: a load
                    // feeding a single `add`/`fadd` whose result fans out to
                    // both backedge and exit args). The
                    // `pure_single_use_chain_to_cur` test extends the same
                    // reasoning through a short chain of single-use pure
                    // instructions (`load -> icmp -> select` is the important
                    // x64 flags shape) while still rejecting probes that reach
                    // this value through a pure sub-pattern of an inst that
                    // does not use it. The `value_lowered_uses` test covers
                    // the converse: an earlier-lowered inst may have
                    // legitimately materialized this value in a register after
                    // a sub-pattern probe rejected sinking (the producer then
                    // *must* be emitted), so fusing now would leave that
                    // register undefined.
                    trace!(
                        " -> side-effecting op {} for val {}: use state {:?}",
                        src_inst, val, self.value_ir_uses[val]
                    );
                    if self.cur_scan_entry_color.is_some()
                        && self.num_outputs(src_inst) == 1
                        && (self.value_ir_uses[val] == ValueUseState::Once
                            || (self.value_direct_uses[val] == 1
                                && self.value_lowered_uses[val] == 0
                                && self.pure_single_use_chain_to_cur(val)))
                        && src_entry_color.get() + 1 == self.cur_scan_entry_color.unwrap().get()
                    {
                        InputSourceInst::UniqueUse(src_inst, 0)
                    } else {
                        InputSourceInst::None
                    }
                }
            }
            _ => InputSourceInst::None,
        };
        let constant = inst.as_inst().and_then(|(inst, _)| self.get_constant(inst));

        NonRegInput { inst, constant }
    }

    /// Increment the reference count for the Value, ensuring that it gets lowered.
    #[cfg(any(
        feature = "x86",
        feature = "arm64",
        feature = "riscv64",
        feature = "s390x",
        feature = "pulley"
    ))]
    pub fn increment_lowered_uses(&mut self, val: Value) {
        self.value_lowered_uses[val] += 1
    }

    /// Put the `idx`th input into register(s) and return the assigned register.
    pub fn put_input_in_regs(&mut self, ir_inst: Inst, idx: usize) -> ValueRegs<Reg> {
        let val = self.f.dfg.inst_args(ir_inst)[idx];
        self.put_value_in_regs(val)
    }

    /// Put the given value into register(s) and return the assigned register.
    pub fn put_value_in_regs(&mut self, val: Value) -> ValueRegs<Reg> {
        debug_assert!(self.f.dfg.value_is_real(val));
        trace!("put_value_in_regs: val {}", val);

        if let Some(inst) = self.f.dfg.value_def(val).inst() {
            assert!(!self.inst_sunk.contains(&inst));
        }

        let regs = self.value_regs[val];
        trace!(" -> regs {:?}", regs);
        assert!(regs.is_valid());

        self.value_lowered_uses[val] += 1;

        regs
    }
}

/// Codegen primitives: allocate temps, emit instructions, set result registers,
/// ask for an input to be gen'd into a register.
impl<'func, I: VCodeInst> Lower<'func, I> {
    /// Get a new temp.
    pub fn alloc_tmp(&mut self, ty: Type) -> ValueRegs<Writable<Reg>> {
        writable_value_regs(self.vregs.alloc_with_deferred_error(ty))
    }

    /// Emit a machine instruction.
    pub fn emit(&mut self, mach_inst: I) {
        trace!("emit: {:?}", mach_inst);
        self.ir_insts.push(mach_inst);
    }

    /// Indicate that the side-effect of an instruction has been sunk to the
    /// current scan location. This should only be done with the instruction's
    /// original results are not used (i.e., `put_input_in_regs` is not invoked
    /// for the input produced by the sunk instruction), otherwise the
    /// side-effect will occur twice.
    pub fn sink_inst(&mut self, ir_inst: Inst) {
        assert!(has_lowering_side_effect(self.f, ir_inst));
        assert!(self.cur_scan_entry_color.is_some());

        for result in self.dfg().inst_results(ir_inst) {
            assert!(self.value_lowered_uses[*result] == 0);
        }

        let sunk_inst_entry_color = self.side_effect_inst_entry_colors[ir_inst];
        let sunk_inst_exit_color = InstColor::new(sunk_inst_entry_color.get() + 1);
        assert!(sunk_inst_exit_color == self.cur_scan_entry_color.unwrap());
        self.cur_scan_entry_color = Some(sunk_inst_entry_color);
        self.inst_sunk.insert(ir_inst);
    }

    /// PLIRON: record that `cand` (an earlier inst in this block, not
    /// yet lowered) should emit `inst` — producing `out` — in place of
    /// its normal lowering. Used by post-index fusion: the fused
    /// load/store is emitted at the load/store's own position while
    /// the pointer increment it folds is handled at the current
    /// (later) position.
    pub fn set_pending_postindex(&mut self, cand: Inst, inst: I, out: InstOutput) {
        assert!(self.pending_postindex.is_none());
        self.pending_postindex = Some((cand, inst, out));
    }

    /// PLIRON: if `ir_inst` was claimed by `set_pending_postindex`,
    /// return the machine inst and output to emit/return for it.
    pub fn take_pending_postindex(&mut self, ir_inst: Inst) -> Option<(I, InstOutput)> {
        match self.pending_postindex.take() {
            Some((cand, inst, out)) if cand == ir_inst => Some((inst, out)),
            pending => {
                self.pending_postindex = pending;
                None
            }
        }
    }

    /// PLIRON: the lazily-built CFG shared by lowering-time control-flow
    /// analyses.
    fn analysis_cfg(&mut self) -> &crate::flowgraph::ControlFlowGraph {
        let f = self.f;
        self.analysis_cfg
            .get_or_insert_with(|| crate::flowgraph::ControlFlowGraph::with_function(f))
    }

    /// PLIRON: lazy CFG+domtree for `try_postindex`'s dominator-bound
    /// use relaxation.
    pub fn postindex_dominates(&mut self, a: crate::ir::Block, b: crate::ir::Block) -> bool {
        if self.postindex_dt.is_none() {
            let f = self.f;
            let dt = {
                let cfg = self.analysis_cfg();
                crate::dominator_tree::DominatorTree::with_function(f, cfg)
            };
            self.postindex_dt = Some(dt);
        }
        self.postindex_dt
            .as_ref()
            .unwrap()
            .dominates(a, b, &self.f.layout)
    }

    /// PLIRON: is `val` proven nonzero in the current block by the unique
    /// predecessor's zero guard? This intentionally recognizes only the
    /// exact local shape
    ///
    /// ```text
    /// pred:
    ///   c = icmp eq/ne val, 0
    ///   brif c, then, else
    /// current:            ;; pred is its only predecessor
    ///   ... use val on the nonzero edge ...
    /// ```
    ///
    /// That shape is what byte-at-a-time match finders produce around
    /// `x ^ y` before a trailing-zero count. The proof is control-flow
    /// exact: because the current block has this one predecessor edge,
    /// every dynamic execution of the `ctz` is on the edge where the
    /// equality/inequality excludes zero.
    pub(crate) fn zero_guarded_nonzero(&mut self, val: Value) -> bool {
        use crate::ir::condcodes::IntCC;

        let Some(cur_inst) = self.cur_inst else {
            return false;
        };
        let Some(cur_block) = self.f.layout.inst_block(cur_inst) else {
            return false;
        };
        let val = self.f.dfg.resolve_aliases(val);

        let pred_inst = {
            let cfg = self.analysis_cfg();
            let mut preds = cfg.pred_iter(cur_block);
            let Some(pred) = preds.next() else {
                return false;
            };
            if preds.next().is_some() {
                return false;
            }
            pred.inst
        };

        let InstructionData::Brif { arg, blocks, .. } = self.f.dfg.insts[pred_inst] else {
            return false;
        };
        let then_block = blocks[0].block(&self.f.dfg.value_lists);
        let else_block = blocks[1].block(&self.f.dfg.value_lists);
        if then_block == else_block {
            return false;
        }

        let cmp = self.f.dfg.resolve_aliases(arg);
        let Some(cmp_inst) = self.f.dfg.value_def(cmp).inst() else {
            return false;
        };
        let InstructionData::IntCompare { cond, args, .. } = self.f.dfg.insts[cmp_inst] else {
            return false;
        };
        if !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
            return false;
        }

        let is_zero = |v: Value| {
            let v = self.f.dfg.resolve_aliases(v);
            let Some(inst) = self.f.dfg.value_def(v).inst() else {
                return false;
            };
            matches!(
                self.f.dfg.insts[inst],
                InstructionData::UnaryImm {
                    opcode: crate::ir::Opcode::Iconst,
                    imm,
                } if imm.bits() == 0
            )
        };
        let cmp_a = self.f.dfg.resolve_aliases(args[0]);
        let cmp_b = self.f.dfg.resolve_aliases(args[1]);
        let compares_val_to_zero = (cmp_a == val && is_zero(args[1]))
            || (cmp_b == val && is_zero(args[0]));

        // The egraph canonicalizes `(x ^ y) == 0` into `x == y` and
        // usually sinks the xor into the nonzero arm. In that equally
        // important shape the value being counted is not itself an icmp
        // operand; instead its two xor/sub operands are. On the inequality
        // edge both `x ^ y` and `x - y` are nonzero (wrapping subtraction
        // is zero exactly when its operands are equal modulo the width).
        let compares_difference_inputs = (|| {
            let inst = self.f.dfg.value_def(val).inst()?;
            let InstructionData::Binary { opcode, args: diff } = self.f.dfg.insts[inst] else {
                return None;
            };
            if !matches!(opcode, crate::ir::Opcode::Bxor | crate::ir::Opcode::Isub) {
                return None;
            }
            let x = self.f.dfg.resolve_aliases(diff[0]);
            let y = self.f.dfg.resolve_aliases(diff[1]);
            ((cmp_a == x && cmp_b == y) || (cmp_a == y && cmp_b == x)).then_some(())
        })()
        .is_some();
        if !compares_val_to_zero && !compares_difference_inputs {
            return false;
        }

        let nonzero_target = match cond {
            IntCC::Equal => else_block,
            IntCC::NotEqual => then_block,
            _ => unreachable!(),
        };
        nonzero_target == cur_block
    }

    /// PLIRON (`PLIRON_A64_DIV_NONZERO`): is `val` proven nonzero at `cur_inst`
    /// by a dominating single-predecessor `brif` guard (e.g. Rust's own
    /// panic-on-divide-by-zero check right before `udiv`/`urem`/`sdiv`/`srem`)?
    /// Walks at most 8 immediate dominators (bounded O(1) per division).
    pub(crate) fn div_guarded_nonzero(&mut self, val: Value) -> bool {
        use crate::ir::Opcode;
        use crate::ir::condcodes::{CondCode, IntCC};

        let val = self.f.dfg.resolve_aliases(val);

        let iconst_u64 = |v: Value| -> Option<u64> {
            let v = self.f.dfg.resolve_aliases(v);
            let inst = self.f.dfg.value_def(v).inst()?;
            match self.f.dfg.insts[inst] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    let bits = self.f.dfg.value_type(v).bits();
                    let mask = if bits >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << bits) - 1
                    };
                    Some((imm.bits() as u64) & mask)
                }
                _ => None,
            }
        };

        let iconst_s64 = |v: Value| -> Option<i64> {
            let u = iconst_u64(v)?;
            let bits = self.f.dfg.value_type(self.f.dfg.resolve_aliases(v)).bits();
            if bits == 0 || bits >= 64 {
                Some(u as i64)
            } else {
                let shift = 64 - bits;
                Some(((u as i64) << shift) >> shift)
            }
        };

        // Check whether `cmp_val` being `when_true` proves `x != 0`.
        let cmp_implies_nonzero = |cmp_val: Value, x: Value, when_true: bool| -> bool {
            let cmp_val = self.f.dfg.resolve_aliases(cmp_val);
            let x = self.f.dfg.resolve_aliases(x);
            if cmp_val == x && when_true {
                return true;
            }
            let Some(cinst) = self.f.dfg.value_def(cmp_val).inst() else {
                return false;
            };
            let InstructionData::IntCompare { cond, args, .. } = self.f.dfg.insts[cinst] else {
                return false;
            };
            let cond = if when_true { cond } else { cond.complement() };
            let a0 = self.f.dfg.resolve_aliases(args[0]);
            let a1 = self.f.dfg.resolve_aliases(args[1]);
            if a0 == x {
                match (cond, iconst_u64(a1), iconst_s64(a1)) {
                    (IntCC::NotEqual, Some(0), _) => true,
                    (IntCC::UnsignedGreaterThan, Some(_), _) => true,
                    (IntCC::UnsignedGreaterThanOrEqual, Some(k), _) if k >= 1 => true,
                    (IntCC::SignedGreaterThan, _, Some(k)) if k >= 0 => true,
                    (IntCC::SignedGreaterThanOrEqual, _, Some(k)) if k >= 1 => true,
                    (IntCC::SignedLessThan, _, Some(k)) if k <= 0 => true,
                    (IntCC::SignedLessThanOrEqual, _, Some(k)) if k < 0 => true,
                    _ => false,
                }
            } else if a1 == x {
                match (cond, iconst_u64(a0), iconst_s64(a0)) {
                    (IntCC::NotEqual, Some(0), _) => true,
                    (IntCC::UnsignedLessThan, Some(_), _) => true,
                    (IntCC::UnsignedLessThanOrEqual, Some(k), _) if k >= 1 => true,
                    (IntCC::SignedLessThan, _, Some(k)) if k >= 0 => true,
                    (IntCC::SignedLessThanOrEqual, _, Some(k)) if k >= 1 => true,
                    (IntCC::SignedGreaterThan, _, Some(k)) if k <= 0 => true,
                    (IntCC::SignedGreaterThanOrEqual, _, Some(k)) if k < 0 => true,
                    _ => false,
                }
            } else {
                false
            }
        };

        // Definition-local proof (e.g. `umax(x, 1)` / `select(x >u 0, x, 1)` /
        // `select(x >s 0, x, 1)` / `bor(x, 1)` / `uextend(nz)`).
        fn def_nonzero(
            f: &Function,
            iconst_u64: &impl Fn(Value) -> Option<u64>,
            iconst_s64: &impl Fn(Value) -> Option<i64>,
            cmp_implies_nonzero: &impl Fn(Value, Value, bool) -> bool,
            v: Value,
            depth: u32,
        ) -> bool {
            if depth == 0 {
                return false;
            }
            let v = f.dfg.resolve_aliases(v);
            if iconst_u64(v).is_some_and(|k| k != 0) {
                return true;
            }
            let Some(d) = f.dfg.value_def(v).inst() else {
                return false;
            };
            match f.dfg.insts[d] {
                InstructionData::Binary {
                    opcode: Opcode::Umax | Opcode::Bor,
                    args,
                } => {
                    def_nonzero(f, iconst_u64, iconst_s64, cmp_implies_nonzero, args[0], depth - 1)
                        || def_nonzero(
                            f,
                            iconst_u64,
                            iconst_s64,
                            cmp_implies_nonzero,
                            args[1],
                            depth - 1,
                        )
                }
                InstructionData::Binary {
                    opcode: Opcode::Smax,
                    args,
                } => {
                    iconst_s64(args[0]).is_some_and(|k| k > 0)
                        || iconst_s64(args[1]).is_some_and(|k| k > 0)
                }
                InstructionData::Unary {
                    opcode: Opcode::Uextend | Opcode::Sextend,
                    arg,
                } => def_nonzero(f, iconst_u64, iconst_s64, cmp_implies_nonzero, arg, depth - 1),
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [c, x, y],
                } => {
                    let x_nz =
                        def_nonzero(f, iconst_u64, iconst_s64, cmp_implies_nonzero, x, depth - 1);
                    let y_nz =
                        def_nonzero(f, iconst_u64, iconst_s64, cmp_implies_nonzero, y, depth - 1);
                    (x_nz && y_nz)
                        || (y_nz && cmp_implies_nonzero(c, x, true))
                        || (x_nz && cmp_implies_nonzero(c, y, false))
                }
                _ => false,
            }
        }

        if def_nonzero(
            self.f,
            &iconst_u64,
            &iconst_s64,
            &cmp_implies_nonzero,
            val,
            4,
        ) {
            return true;
        }

        let Some(cur_inst) = self.cur_inst else {
            return false;
        };
        let Some(cur_block) = self.f.layout.inst_block(cur_inst) else {
            return false;
        };

        // Ensure lazy CFG + domtree are initialized.
        let _ = self.postindex_dominates(cur_block, cur_block);

        let mut blk = cur_block;
        for _ in 0..8 {
            // Only a unique-predecessor block `blk` guarantees that every path
            // from entry to `cur_block` traversed the edge `pred -> blk`.
            let pred_inst = {
                let cfg = self.analysis_cfg.as_ref().unwrap();
                let mut preds = cfg.pred_iter(blk);
                match (preds.next(), preds.next()) {
                    (Some(p), None) => Some(p.inst),
                    _ => None,
                }
            };
            if let Some(pinst) = pred_inst
                && let InstructionData::Brif { arg, blocks, .. } = self.f.dfg.insts[pinst]
            {
                let then_b = blocks[0].block(&self.f.dfg.value_lists);
                let else_b = blocks[1].block(&self.f.dfg.value_lists);
                if then_b != else_b {
                    let arg = self.f.dfg.resolve_aliases(arg);
                    // `brif val, blk, zero_blk`: taken edge guarantees `val != 0`.
                    if arg == val && then_b == blk {
                        return true;
                    }
                    if let Some(cinst) = self.f.dfg.value_def(arg).inst()
                        && let InstructionData::IntCompare { cond, args, .. } =
                            self.f.dfg.insts[cinst]
                    {
                        let a0 = self.f.dfg.resolve_aliases(args[0]);
                        let a1 = self.f.dfg.resolve_aliases(args[1]);
                        let on_then = then_b == blk;
                        let on_else = else_b == blk;
                        let proves_nz = if a0 == val {
                            match (cond, iconst_u64(a1)) {
                                (IntCC::Equal, Some(0)) => on_else,
                                (IntCC::NotEqual, Some(0)) => on_then,
                                (IntCC::UnsignedGreaterThan, Some(_)) => on_then,
                                (IntCC::UnsignedGreaterThanOrEqual, Some(k)) if k >= 1 => on_then,
                                (IntCC::UnsignedLessThan, Some(k)) if k >= 1 => on_else,
                                (IntCC::UnsignedLessThanOrEqual, Some(_)) => on_else,
                                _ => false,
                            }
                        } else if a1 == val {
                            match (cond, iconst_u64(a0)) {
                                (IntCC::Equal, Some(0)) => on_else,
                                (IntCC::NotEqual, Some(0)) => on_then,
                                (IntCC::UnsignedLessThan, Some(_)) => on_then,
                                (IntCC::UnsignedLessThanOrEqual, Some(k)) if k >= 1 => on_then,
                                (IntCC::UnsignedGreaterThan, Some(k)) if k >= 1 => on_else,
                                (IntCC::UnsignedGreaterThanOrEqual, Some(_)) => on_else,
                                _ => false,
                            }
                        } else {
                            false
                        };
                        if proves_nz {
                            return true;
                        }
                    }
                }
            }
            let Some(idom_blk) = self.postindex_dt.as_ref().unwrap().idom(blk) else {
                break;
            };
            if idom_blk == blk {
                break;
            }
            blk = idom_blk;
        }
        false
    }

    /// PLIRON (`PLIRON_X64_FCVT_INRANGE`): is `val` proven strictly ordered in
    /// `(-1.0, min(max_k + 1, 2^31))` at `cur_inst` by dominating single-
    /// predecessor `brif` guards (e.g. Rust's `f32`/`f64` range check before
    /// `to_int_saturating` / `fcvt_to_uint_sat`)?
    ///
    /// On that range (NaN and +/-inf excluded because only strictly ordered
    /// `FloatCC` bounds are accepted), truncation toward zero (`cvttss2si` /
    /// `cvttsd2si` to signed `i32`) yields an integer in `[0, min(max_k, i32::MAX)]`,
    /// matching `fcvt_to_uint_sat` identically including on `(-1.0, 0.0]`.
    /// Walks up to 48 immediate dominators (bounded O(1) per conversion;
    /// multi-channel loops such as RGBA `clamp.round() as u8` interleave
    /// sibling channels' guards and bounds checks between the range checks
    /// and the conversion).
    pub(crate) fn fcvt_in_u_range(&mut self, val: Value, max_k: u64) -> bool {
        use crate::ir::condcodes::{CondCode, FloatCC};

        let Some(cur_inst) = self.cur_inst else {
            return false;
        };
        let Some(cur_block) = self.f.layout.inst_block(cur_inst) else {
            return false;
        };
        let val = self.f.dfg.resolve_aliases(val);
        let lim = (max_k as f64 + 1.0).min(2_147_483_648.0);

        // Ensure lazy CFG + domtree are initialized.
        let _ = self.postindex_dominates(cur_block, cur_block);

        let fconst_f64 = |v: Value| -> Option<f64> {
            let v = self.f.dfg.resolve_aliases(v);
            let inst = self.f.dfg.value_def(v).inst()?;
            match self.f.dfg.insts[inst] {
                InstructionData::UnaryIeee32 {
                    opcode: crate::ir::Opcode::F32const,
                    imm,
                } => Some(f64::from(f32::from_bits(imm.bits()))),
                InstructionData::UnaryIeee64 {
                    opcode: crate::ir::Opcode::F64const,
                    imm,
                } => Some(f64::from_bits(imm.bits())),
                _ => None,
            }
        };

        let mut lo_ok = false;
        let mut hi_ok = false;
        let mut blk = cur_block;
        for _ in 0..48 {
            let pred_inst = {
                let cfg = self.analysis_cfg.as_ref().unwrap();
                let mut preds = cfg.pred_iter(blk);
                match (preds.next(), preds.next()) {
                    (Some(p), None) => Some(p.inst),
                    _ => None,
                }
            };
            if let Some(pinst) = pred_inst
                && let InstructionData::Brif { arg, blocks, .. } = self.f.dfg.insts[pinst]
            {
                let then_b = blocks[0].block(&self.f.dfg.value_lists);
                let else_b = blocks[1].block(&self.f.dfg.value_lists);
                if then_b != else_b {
                    let arg = self.f.dfg.resolve_aliases(arg);
                    if let Some(cinst) = self.f.dfg.value_def(arg).inst()
                        && let InstructionData::FloatCompare { cond, args, .. } =
                            self.f.dfg.insts[cinst]
                    {
                        let a0 = self.f.dfg.resolve_aliases(args[0]);
                        let a1 = self.f.dfg.resolve_aliases(args[1]);
                        let cc = if then_b == blk {
                            cond
                        } else {
                            debug_assert_eq!(else_b, blk);
                            cond.complement()
                        };
                        let (cc, c) = if a0 == val {
                            (cc, fconst_f64(a1))
                        } else if a1 == val {
                            (cc.swap_args(), fconst_f64(a0))
                        } else {
                            (cc, None)
                        };
                        if let Some(c) = c
                            && c.is_finite()
                        {
                            // Only strictly ordered comparisons (never UnorderedOr*)
                            // are accepted, so NaN is guaranteed excluded.
                            match cc {
                                FloatCC::GreaterThan if c >= -1.0 => lo_ok = true,
                                FloatCC::GreaterThanOrEqual if c > -1.0 => lo_ok = true,
                                FloatCC::LessThan if c <= lim => hi_ok = true,
                                FloatCC::LessThanOrEqual if c < lim => hi_ok = true,
                                _ => {}
                            }
                            if lo_ok && hi_ok {
                                return true;
                            }
                        }
                    }
                }
            }
            let Some(idom_blk) = self.postindex_dt.as_ref().unwrap().idom(blk) else {
                break;
            };
            if idom_blk == blk {
                break;
            }
            blk = idom_blk;
        }
        false
    }

    /// PLIRON: the lazily-built set of narrow-clean blockparams for this
    /// function (aarch64 `narrow_uext_clean`). `build` computes it once.
    pub fn clean_blockparams(
        &mut self,
        build: impl FnOnce(&Lower<'func, I>) -> FxHashSet<Value>,
    ) -> alloc::rc::Rc<FxHashSet<Value>> {
        if self.narrow_clean_params.is_none() {
            let set = alloc::rc::Rc::new(build(&*self));
            self.narrow_clean_params = Some(set);
        }
        self.narrow_clean_params.as_ref().unwrap().clone()
    }

    /// PLIRON: is `ir_inst` the load/store claimed by a pending
    /// post-index fusion?
    pub fn is_pending_postindex_cand(&self, ir_inst: Inst) -> bool {
        matches!(self.pending_postindex, Some((cand, _, _)) if cand == ir_inst)
    }

    /// PLIRON: is a pending post-index fusion still in flight?
    pub fn has_pending_postindex(&self) -> bool {
        self.pending_postindex.is_some()
    }

    /// PLIRON: does `val` have more than one use (per the
    /// `ValueUseState` analysis)? A value with a single use may have its
    /// producing inst sunk into that use, which must not be allowed to
    /// consume a pending fusion candidate.
    pub fn value_has_multiple_uses(&self, val: Value) -> bool {
        self.value_ir_uses[val] == ValueUseState::Multiple
    }

    /// PLIRON: the instruction currently being lowered.
    pub fn cur_inst(&self) -> Option<Inst> {
        self.cur_inst
    }

    /// PLIRON: the block of the instruction being lowered.
    pub fn cur_inst_block(&self) -> Option<Block> {
        self.cur_inst.and_then(|i| self.f.layout.inst_block(i))
    }

    /// PLIRON (`PLIRON_A64_BITBIF`): true when `arm` is a parameter of the
    /// current instruction's block, `self.cur_inst`'s result feeds that exact
    /// parameter slot on a self-loop back-edge, and no later instruction in
    /// the block reads `arm`. Tying `rd` to `arm` (AArch64 `bit`/`bif`) then
    /// updates the accumulator in place without a back-edge vector `mov`.
    pub fn is_loop_param_update(&self, arm: Value) -> bool {
        let Some(inst) = self.cur_inst else {
            return false;
        };
        let Some(block) = self.f.layout.inst_block(inst) else {
            return false;
        };
        let arm = self.f.dfg.resolve_aliases(arm);
        let ValueDef::Param(pb, idx) = self.f.dfg.value_def(arm) else {
            return false;
        };
        if pb != block {
            return false;
        }
        let results = self.f.dfg.inst_results(inst);
        if results.is_empty() {
            return false;
        }
        let res = self.f.dfg.resolve_aliases(results[0]);
        let Some(term) = self.f.layout.last_inst(block) else {
            return false;
        };
        let feeds_same_param = self.f.dfg.insts[term]
            .branch_destination(&self.f.dfg.jump_tables, &self.f.dfg.exception_tables)
            .iter()
            .any(|bc| {
                bc.block(&self.f.dfg.value_lists) == block
                    && bc
                        .args(&self.f.dfg.value_lists)
                        .nth(idx)
                        .is_some_and(|a| match a {
                            crate::ir::BlockArg::Value(v) => {
                                self.f.dfg.resolve_aliases(v) == res
                            }
                            _ => false,
                        })
            });
        if !feeds_same_param {
            return false;
        }
        let mut cur = self.f.layout.next_inst(inst);
        let mut steps = 0usize;
        while let Some(ni) = cur {
            steps += 1;
            if steps > 64 {
                return false;
            }
            if self
                .f
                .dfg
                .inst_values(ni)
                .any(|v| self.f.dfg.resolve_aliases(v) == arm)
            {
                return false;
            }
            cur = self.f.layout.next_inst(ni);
        }
        true
    }

    /// PLIRON: whether the root instruction being lowered (not one merged
    /// into it) reads `val` as a direct argument, or is not an `icmp`.
    /// A rule that sinks `val`'s defining load into a compare it emits for
    /// such a root may see the root read `val` again (scalar `smax x, 0`
    /// lowers as `cmp x, 0; csel x, 0`), and the second read finds the load
    /// sunk.
    pub fn root_rereads(&self, val: Value) -> bool {
        let Some(inst) = self.cur_inst else {
            return true;
        };
        if self.f.dfg.insts[inst].opcode() == crate::ir::Opcode::Icmp {
            return false;
        }
        let val = self.f.dfg.resolve_aliases(val);
        self.f
            .dfg
            .inst_values(inst)
            .any(|a| self.f.dfg.resolve_aliases(a) == val)
    }

    /// PLIRON: the block that defines `val` (its instruction's block, or
    /// the block whose parameter it is).
    pub fn value_def_block(&self, val: Value) -> Option<Block> {
        match self.f.dfg.value_def(self.f.dfg.resolve_aliases(val)) {
            ValueDef::Result(i, _) => self.f.layout.inst_block(i),
            ValueDef::Param(b, _) => Some(b),
            _ => None,
        }
    }

    /// PLIRON (`PLIRON_X64_TWOADDR_DEFBLK`): true when `val` is defined in a
    /// block at strictly lower loop depth than `block`, so `val` is loop-
    /// invariant across `block`'s loop backedge and cannot be a loop-carried
    /// accumulator of that loop.
    pub fn value_is_loop_invariant_in(&mut self, val: Value, block: Block) -> bool {
        let Some(def_b) = self.value_def_block(val) else {
            return false;
        };
        if def_b == block {
            return false;
        }
        if self.block_loop_depth.is_none() {
            let f = self.f;
            let cfg = self
                .analysis_cfg
                .get_or_insert_with(|| crate::flowgraph::ControlFlowGraph::with_function(f));
            let dt = self
                .postindex_dt
                .get_or_insert_with(|| crate::dominator_tree::DominatorTree::with_function(f, cfg));
            let mut la = crate::loop_analysis::LoopAnalysis::new();
            la.compute(f, cfg, dt);
            let mut depths = SecondaryMap::with_default(0u8);
            for b in f.layout.blocks() {
                depths[b] = la.loop_level(b).level().min(u8::MAX as usize) as u8;
            }
            self.block_loop_depth = Some(depths);
        }
        let depths = self.block_loop_depth.as_ref().unwrap();
        depths[block] > depths[def_b]
    }

    /// PLIRON: is `val` used by at most one instruction
    /// (`value_direct_uses`, the non-transitive map)? Amode
    /// displacement folds decompose a producer `iadd x, K` into
    /// `[x, K]` pieces — profitable only when `x` has no other
    /// consumers, since a multi-use result is materialized anyway and
    /// the fold then keeps `x` live alongside it.
    pub fn value_single_direct_use(&self, val: Value) -> bool {
        self.value_direct_uses[self.f.dfg.resolve_aliases(val)] <= 1
    }

    /// PLIRON: true when `val` has exactly one direct IR use and has not yet
    /// been materialized in registers by an earlier-lowered instruction.
    pub fn value_is_unlowered_single_direct_use(&self, val: Value) -> bool {
        let v = self.f.dfg.resolve_aliases(val);
        self.value_direct_uses[v] == 1 && self.value_lowered_uses[v] == 0
    }

    /// PLIRON: may a multi-use `iadd` `val` stay whole in an amode?
    /// Sharing is free when the sum is genuinely needed as a value
    /// (at least one non-address use — e.g. a loop-carried pointer).
    /// For all-address uses the fanout is capped and the block must
    /// not be register-starved: a base shared across several offset
    /// accesses holds its register over the span while decomposed
    /// reg+reg amodes are free. `value_max_pressure` is the live-in
    /// proxy measured in `compute_use_states`;
    /// `PLIRON_AMODESHARE_PRESS` tunes the cutoff (default 5 —
    /// measured: keeps the sieve/parse_only wins (~−5%/−3%), and the
    /// sortw/hashmap hot functions stay byte-identical to OFF; looser
    /// thresholds regress).
    pub fn amode_shareable(&self, val: Value) -> bool {
        // `value_ir_uses` is propagated: a single-use address whose loaded
        // value has two uses reads `Multiple` too. Only a value used by more
        // than one instruction is shared (pulldown's `parse_block` scan kept
        // `add x5, x19, x27; ldurb w5, [x5]` instead of `ldrb w5, [x19, x27]`).
        static DIRECT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let direct = *DIRECT.get_or_init(|| std::env::var("PLIRON_AMODESHARE_DIRECT").as_deref() != Ok("0"));
        if self.value_ir_uses[val] != ValueUseState::Multiple || (direct && self.value_direct_uses[val] <= 1) {
            return false;
        }
        if self.value_non_amode_use[val] {
            return true;
        }
        // A decomposed `iadd(mul, base)` pays a fresh `mul` for every
        // access; materializing the sum costs one `madd` either way, so
        // keeping it whole is never worse even in a starved block — and
        // shares the base+index across its uses (the HqZopfli node-walk
        // paid a `mul` plus a base reload per store otherwise).
        static IMUL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let imul_on = *IMUL.get_or_init(|| std::env::var("PLIRON_AMODESHARE_IMUL").as_deref() != Ok("0"));
        if imul_on {
            if let ValueDef::Result(inst, _) = self.f.dfg.value_def(val) {
                if self.f.dfg.insts[inst].opcode() == crate::ir::Opcode::Iadd {
                    let imul = self
                        .f
                        .dfg
                        .inst_args(inst)
                        .iter()
                        .any(|&a| match self.f.dfg.value_def(a) {
                            ValueDef::Result(a_inst, _) => {
                                self.f.dfg.insts[a_inst].opcode() == crate::ir::Opcode::Imul
                            }
                            _ => false,
                        });
                    if imul {
                        return true;
                    }
                }
            }
        }
        if self.value_direct_uses[val] > 3 {
            return false;
        }
        static PRESS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        let max = *PRESS.get_or_init(|| {
            std::env::var("PLIRON_AMODESHARE_PRESS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(5)
        });
        self.value_max_pressure[val] <= max
    }

    /// PLIRON (`PLIRON_AMODESHARE_ISHL=1`, opt-in): a multi-use
    /// `iadd(base, ishl(i, k))` where `ishl` has no other use and
    /// `1 << k != access_bytes` cannot fold the shift into an AArch64
    /// `RegScaled` addressing mode; decomposing it emits a standalone
    /// `lsl` even when another access at a non-zero offset already
    /// materialized `base + (i << k)`.
    pub fn amode_share_ishl_ok(&self, val: Value, access_bytes: u32) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_AMODESHARE_ISHL").as_deref() != Ok("0")) {
            return false;
        }
        if self.value_ir_uses[val] != ValueUseState::Multiple || self.value_direct_uses[val] <= 1 {
            return false;
        }
        let ValueDef::Result(inst, _) = self.f.dfg.value_def(val) else {
            return false;
        };
        let crate::ir::InstructionData::Binary {
            opcode: crate::ir::Opcode::Iadd,
            args,
        } = self.f.dfg.insts[inst]
        else {
            return false;
        };
        args.iter().any(|&a| {
            if self.value_direct_uses[a] != 1 {
                return false;
            }
            let ValueDef::Result(ai, _) = self.f.dfg.value_def(a) else {
                return false;
            };
            let crate::ir::InstructionData::Binary {
                opcode: crate::ir::Opcode::Ishl,
                args: [_, sh],
            } = self.f.dfg.insts[ai]
            else {
                return false;
            };
            let ValueDef::Result(si, _) = self.f.dfg.value_def(sh) else {
                return false;
            };
            let crate::ir::InstructionData::UnaryImm {
                opcode: crate::ir::Opcode::Iconst,
                imm,
            } = self.f.dfg.insts[si]
            else {
                return false;
            };
            let k = imm.bits() & 63;
            k > 0 && (k >= 5 || (1u32 << k) != access_bytes)
        })
    }

    /// PLIRON: does `val` have a use that cannot fold into a memory
    /// addressing mode (an arithmetic/branch/compare operand, or the
    /// stored value rather than the address)? Such a value materializes
    /// in a register regardless of what the memory accesses do. Uses:
    /// the aarch64 `amode` iconst fold (`PLIRON_AMODEMAT`).
    pub fn has_non_amode_use(&self, val: Value) -> bool {
        self.value_non_amode_use[val]
    }

    /// PLIRON: `has_non_amode_use` less the uses as `iadd v, iconst`
    /// (`value_reg_use`).
    pub fn has_reg_use(&self, val: Value) -> bool {
        self.value_reg_use[val]
    }

    /// Retrieve immediate data given a handle.
    pub fn get_immediate_data(&self, imm: Immediate) -> &ConstantData {
        self.f.dfg.immediates.get(imm).unwrap()
    }

    /// Retrieve constant data given a handle.
    pub fn get_constant_data(&self, constant_handle: Constant) -> &ConstantData {
        self.f.dfg.constants.get(constant_handle)
    }

    /// Indicate that a constant should be emitted.
    pub fn use_constant(&mut self, constant: VCodeConstantData) -> VCodeConstant {
        self.vcode.constants().insert(constant)
    }
}

#[cfg(test)]
mod tests {
    use super::ValueUseState;
    use crate::cursor::{Cursor, FuncCursor};
    use crate::ir::types;
    use crate::ir::{Function, InstBuilder};

    #[test]
    fn multi_result_two_results_used_once_each() {
        let mut func = Function::new();
        let block0 = func.dfg.make_block();
        let mut pos = FuncCursor::new(&mut func);
        pos.insert_block(block0);
        let v1 = pos.ins().iconst(types::I64, 0);
        let v2 = pos.ins().iconst(types::I64, 1);
        let v3 = pos.ins().iconcat(v1, v2);
        let (v4, v5) = pos.ins().isplit(v3);
        pos.ins().return_(&[v4, v5]);
        let func = pos.func;

        let uses = super::compute_use_states(&func, None);
        assert_eq!(uses[v1], ValueUseState::Multiple);
        assert_eq!(uses[v2], ValueUseState::Multiple);
        assert_eq!(uses[v3], ValueUseState::Multiple);
        assert_eq!(uses[v4], ValueUseState::Multiple);
        assert_eq!(uses[v5], ValueUseState::Unused);
    }

    #[test]
    fn multi_result_one_result_used() {
        let mut func = Function::new();
        let block0 = func.dfg.make_block();
        let mut pos = FuncCursor::new(&mut func);
        pos.insert_block(block0);
        let v1 = pos.ins().iconst(types::I64, 0);
        let v2 = pos.ins().iconst(types::I64, 1);
        let v3 = pos.ins().iadd(v1, v2);
        let (v4, v5) = pos.ins().uadd_overflow(v3, v1);
        let v6 = pos.ins().uextend(types::I64, v5);
        pos.ins().return_(&[v6]);
        let func = pos.func;

        let uses = super::compute_use_states(&func, None);
        assert_eq!(uses[v1], ValueUseState::Multiple);
        assert_eq!(uses[v2], ValueUseState::Once);
        assert_eq!(uses[v3], ValueUseState::Once);
        assert_eq!(uses[v4], ValueUseState::Once);
        assert_eq!(uses[v5], ValueUseState::Unused); // use counted against first def.
        assert_eq!(uses[v6], ValueUseState::Once);
    }
}

/// PLIRON (`PLIRON_ARGPARAM=1|2`, default `1` since 2026-11-22, `=0` off): see `arg_detach`. `1`: entry
/// block parameters only; `2`: any block's.
fn argparam_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| std::env::var("PLIRON_ARGPARAM").ok().and_then(|v| v.parse().ok()).unwrap_or(1))
}
