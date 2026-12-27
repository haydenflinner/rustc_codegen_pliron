//! This implements the VCode container: a CFG of Insts that have been lowered.
//!
//! VCode is virtual-register code. An instruction in VCode is almost a machine
//! instruction; however, its register slots can refer to virtual registers in
//! addition to real machine registers.
//!
//! VCode is structured with traditional basic blocks, and
//! each block must be terminated by an unconditional branch (one target), a
//! conditional branch (two targets), or a return (no targets). Note that this
//! slightly differs from the machine code of most ISAs: in most ISAs, a
//! conditional branch has one target (and the not-taken case falls through).
//! However, we expect that machine backends will elide branches to the following
//! block (i.e., zero-offset jumps), and will be able to codegen a branch-cond /
//! branch-uncond pair if *both* targets are not fallthrough. This allows us to
//! play with layout prior to final binary emission, as well, if we want.
//!
//! See the main module comment in `mod.rs` for more details on the VCode-based
//! backend pipeline.

use crate::CodegenError;
use crate::FxHashMap;
use crate::ir::{self, Constant, ConstantData, ValueLabel, types};
use crate::ranges::Ranges;
use crate::timing;
use crate::trace;
use crate::{LabelValueLoc, ValueLocRange};
use crate::{machinst::*, trace_log_enabled};
use regalloc2::{
    Allocation, Edit, Function as RegallocFunction, InstOrEdit, InstPosition, InstRange, Operand,
    OperandConstraint, OperandKind, OperandPos, PReg, PRegSet, ProgPoint, RegClass,
};

use crate::HashMap;
use crate::hash_map::Entry;
use core::cmp::Ordering;
use core::fmt::{self, Write};
use core::mem::take;
use core::ops::Range;
use cranelift_entity::{EntityRef, Keys, entity_impl};

// PLIRON X64_ANYMEM: byte offset of the stack allocation currently being
// applied to a memory-capable operand. `-1` means none.
thread_local! {
    static ANYMEM_SPILL_OFFSET: std::cell::Cell<i64> = const { std::cell::Cell::new(-1) };
}

pub(crate) fn set_anymem_spill_offset(offset: i64) {
    ANYMEM_SPILL_OFFSET.with(|c| c.set(offset));
}

pub(crate) fn take_anymem_spill_offset() -> Option<i64> {
    let off = ANYMEM_SPILL_OFFSET.with(|c| c.replace(-1));
    (off >= 0).then_some(off)
}

pub(crate) fn clear_anymem_spill_offset() {
    ANYMEM_SPILL_OFFSET.with(|c| c.set(-1));
}

/// PLIRON: `PLIRON_EDGEMERGE` key (see `VCode::edge_merge_key`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EdgeItem {
    /// `(from, to, remat_def)`: a reload replaced by `PLIRON_REMAT` emits
    /// `self.insts[di].rematerialize(to)` instead of loading `from`, so it
    /// must not share a canonical edge block with a plain reload or a remat
    /// of a different definition.
    Move(Allocation, Allocation, Option<usize>),
    Inst(crate::machinst::PlironEdgeInst),
}
type EdgeKey = (SmallVec<[EdgeItem; 4]>, BlockIndex, bool);

/// PLIRON: a `PLIRON_*` mode knob for EDGEMERGE/EPIMERGE. Unset defaults
/// to `default`; `0` is off; a digit is itself; anything else is the
/// default. Matches `pliron_cfg::DEFAULT_VALUES`.
fn pliron_mode(var: &str, default: u8) -> u8 {
    match std::env::var(var) {
        Err(_) => default,
        Ok(v) => v.parse::<u8>().unwrap_or(default),
    }
}

/// Index referring to an instruction in VCode.
pub type InsnIndex = regalloc2::Inst;

/// Extension trait for `InsnIndex` to allow conversion to a
/// `BackwardsInsnIndex`.
trait ToBackwardsInsnIndex {
    fn to_backwards_insn_index(&self, num_insts: usize) -> BackwardsInsnIndex;
}

impl ToBackwardsInsnIndex for InsnIndex {
    fn to_backwards_insn_index(&self, num_insts: usize) -> BackwardsInsnIndex {
        BackwardsInsnIndex::new(num_insts - self.index() - 1)
    }
}

/// An index referring to an instruction in the VCode when it is backwards,
/// during VCode construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    feature = "enable-serde",
    derive(::serde::Serialize, ::serde::Deserialize)
)]
pub struct BackwardsInsnIndex(InsnIndex);

impl BackwardsInsnIndex {
    pub fn new(i: usize) -> Self {
        BackwardsInsnIndex(InsnIndex::new(i))
    }
}

/// Index referring to a basic block in VCode.
pub type BlockIndex = regalloc2::Block;

/// VCodeInst wraps all requirements for a MachInst to be in VCode: it must be
/// a `MachInst` and it must be able to emit itself at least to a `SizeCodeSink`.
pub trait VCodeInst: MachInst + MachInstEmit {}
impl<I: MachInst + MachInstEmit> VCodeInst for I {}

/// A function in "VCode" (virtualized-register code) form, after
/// lowering.  This is essentially a standard CFG of basic blocks,
/// where each basic block consists of lowered instructions produced
/// by the machine-specific backend.
///
/// Note that the VCode is immutable once produced, and is not
/// modified by register allocation in particular. Rather, register
/// allocation on the `VCode` produces a separate `regalloc2::Output`
/// struct, and this can be passed to `emit`. `emit` in turn does not
/// modify the vcode, but produces an `EmitResult`, which contains the
/// machine code itself, and the associated disassembly and/or
/// metadata as requested.
std::thread_local! {
    /// PLIRON: the CLIF block `Context::shrink_split` split live ranges at,
    /// for the function this thread is compiling (read before regalloc).
    pub(crate) static PLIRON_SPLIT_BLOCK: core::cell::Cell<Option<crate::ir::Block>> =
        const { core::cell::Cell::new(None) };
    /// PLIRON: shrink-wrapping is off for the function this thread is
    /// compiling (`PLIRON_SHRINKWRAP_FNS`, set by `Context::shrink_split`).
    pub(crate) static PLIRON_SW_OFF: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    /// PLIRON: the function this thread is compiling is for a Windows target
    /// (set by `Context::optimize`; the default of `PLIRON_X64_TAILLEAF`).
    pub(crate) static PLIRON_TARGET_WINDOWS: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    /// PLIRON (`PLIRON_SW_SRET`): the split block's copy of the struct-return
    /// parameter and the blocks it dominates, for the function this thread
    /// is compiling. A `return` in one of them hands back the copy
    /// (`Lower::gen_return`), so the parameter itself is not live across the
    /// region's calls.
    pub(crate) static PLIRON_SPLIT_SRET: core::cell::RefCell<Option<(crate::ir::Value, crate::FxHashSet<crate::ir::Block>)>> =
        const { core::cell::RefCell::new(None) };
    /// PLIRON (`PLIRON_SHRINKWRAP_RETCALL`): teardown mode for a `RetCall`
    /// emitted outside shrink-wrapping's save region (0 = full, 1 = frame
    /// record only, 2 = bare jump).
    pub(crate) static PLIRON_SW_RETCALL_MODE: core::cell::Cell<u8> = core::cell::Cell::new(0);
    /// PLIRON (`PLIRON_X64_ALU_ZF_FLAGS`): while true, x64 `emit_lea` emits a
    /// real flag-preserving `lea` instead of shrinking `dst == base` to `add`.
    pub(crate) static PLIRON_KEEP_LEA: core::cell::Cell<bool> = core::cell::Cell::new(false);
}

pub struct VCode<I: VCodeInst> {
    /// VReg IR-level types.
    vreg_types: Vec<Type>,

    /// PLIRON: vregs defined by a single rematerializable instruction
    /// (`MachInst::rematerialize`), by vreg index; regalloc2 weights their
    /// bundles down (`RegallocFunction::is_remat`). Filled by
    /// `compute_remat_vregs` (opt-in, `PLIRON_RA2_REMATW=1`).
    remat_vregs: Vec<bool>,

    /// PLIRON: per block, placement's static execution frequency relative
    /// to the entry block (empty when not computed), handed to regalloc2
    /// as `block_hotness` for spill weights under `PLIRON_RA2_FREQ`
    /// (`compute_block_freq`).
    block_freq: Vec<f32>,

    /// PLIRON: the lowered block whose blockparams regalloc2 must not merge
    /// with their inputs (`PLIRON_SPLIT_BLOCK`).
    no_merge_block: Option<BlockIndex>,

    /// Lowered machine instructions in order corresponding to the original IR.
    insts: Vec<I>,

    /// A map from backwards instruction index to the user stack map for that
    /// instruction.
    ///
    /// This is a sparse side table that only has entries for instructions that
    /// are safepoints, and only for a subset of those that have an associated
    /// user stack map.
    user_stack_maps: FxHashMap<BackwardsInsnIndex, ir::UserStackMap>,

    /// A map from backwards instruction index to the debug tags for
    /// that instruction. Each entry indexes a range in the
    /// `debug_tag_pool`.
    debug_tags: FxHashMap<BackwardsInsnIndex, Range<u32>>,

    /// Pooled storage for sequences of debug tags; indexed by entries
    /// in `debug_tags`.
    debug_tag_pool: Vec<ir::DebugTag>,

    /// Operands: pre-regalloc references to virtual registers with
    /// constraints, in one flattened array. This allows the regalloc
    /// to efficiently access all operands without requiring expensive
    /// matches or method invocations on insts.
    operands: Vec<Operand>,

    /// Operand index ranges: for each instruction in `insts`, there
    /// is a tuple here providing the range in `operands` for that
    /// instruction's operands.
    operand_ranges: Ranges,

    /// Clobbers: a sparse map from instruction indices to clobber masks.
    clobbers: FxHashMap<InsnIndex, PRegSet>,

    /// PLIRON (`PLIRON_A64_HALFCLOB`): the half-clobbered registers were
    /// taken out of the plain calls' clobber sets (`pliron_strip_half_clobbers`).
    pliron_half_stripped: bool,

    /// Source locations for each instruction. (`SourceLoc` is a `u32`, so it is
    /// reasonable to keep one of these per instruction.)
    srclocs: Vec<RelSourceLoc>,

    /// Entry block.
    entry: BlockIndex,

    /// Block instruction indices.
    block_ranges: Ranges,

    /// Block successors: index range in the `block_succs` list.
    block_succ_range: Ranges,

    /// Block successor lists, concatenated into one vec. The
    /// `block_succ_range` list of tuples above gives (start, end)
    /// ranges within this list that correspond to each basic block's
    /// successors.
    block_succs: Vec<regalloc2::Block>,

    /// Block predecessors: index range in the `block_preds` list.
    block_pred_range: Ranges,

    /// Block predecessor lists, concatenated into one vec. The
    /// `block_pred_range` list of tuples above gives (start, end)
    /// ranges within this list that correspond to each basic block's
    /// predecessors.
    block_preds: Vec<regalloc2::Block>,

    /// Block parameters: index range in `block_params` below.
    block_params_range: Ranges,

    /// Block parameter lists, concatenated into one vec. The
    /// `block_params_range` list of tuples above gives (start, end)
    /// ranges within this list that correspond to each basic block's
    /// blockparam vregs.
    block_params: Vec<regalloc2::VReg>,

    /// Outgoing block arguments on branch instructions, concatenated
    /// into one list.
    ///
    /// Note that this is conceptually a 3D array: we have a VReg list
    /// per block, per successor. We flatten those three dimensions
    /// into this 1D vec, then store index ranges in two levels of
    /// indirection.
    ///
    /// Indexed by the indices in `branch_block_arg_succ_range`.
    branch_block_args: Vec<regalloc2::VReg>,

    /// Array of sequences of (start, end) tuples in
    /// `branch_block_args`, one for each successor; these sequences
    /// for each block are concatenated.
    ///
    /// Indexed by the indices in `branch_block_arg_succ_range`.
    branch_block_arg_range: Ranges,

    /// For a given block, indices in `branch_block_arg_range`
    /// corresponding to all of its successors.
    branch_block_arg_succ_range: Ranges,

    /// Block-order information.
    block_order: BlockLoweringOrder,

    /// ABI object.
    pub(crate) abi: Callee<I::ABIMachineSpec>,

    /// Constant information used during code emission. This should be
    /// immutable across function compilations within the same module.
    emit_info: I::Info,

    /// Constants.
    pub(crate) constants: VCodeConstants,

    /// Value labels for debuginfo attached to vregs.
    debug_value_labels: Vec<(VReg, InsnIndex, InsnIndex, u32)>,

    pub(crate) sigs: SigSet,

    log2_min_function_alignment: u8,

    /// PLIRON: set for targets whose unwind lookup is `ret_addr`-exact
    /// (Windows `.pdata`: `BeginAddress <= ControlPc < EndAddress`, not
    /// `ret_addr - 1` as DWARF consumers do). A call at the function's
    /// very end must keep a following byte (the `NORETURN_CALL` trap) or
    /// its return address lands one byte past `EndAddress` and
    /// `RtlLookupFunctionEntry` misses the entry entirely, derailing the
    /// stack walk.
    pub keep_tail_trap: bool,
}

std::thread_local! {
    static PLIRON_COST_WANT: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    static PLIRON_LAST_COST: core::cell::Cell<Option<[f64; 2]>> = const { core::cell::Cell::new(None) };
}

/// PLIRON: the next functions compiled on this thread record their
/// frequency-weighted code size: every emitted block's bytes / 4 times its
/// static frequency (placement's `block_freq`, entry = 1), regalloc's moves,
/// spills and reloads included. Read it with [`pliron_cost_take`]; turn
/// recording off with `pliron_cost_end`. Used to pick between two CLIF
/// versions of a function (`PLIRON_IVSR=2`).
pub fn pliron_cost_begin() {
    PLIRON_COST_WANT.with(|c| c.set(true));
    PLIRON_LAST_COST.with(|c| c.set(None));
}

/// PLIRON: stop recording (see [`pliron_cost_begin`]).
pub fn pliron_cost_end() {
    PLIRON_COST_WANT.with(|c| c.set(false));
}

/// PLIRON: the cost of the function compiled last since
/// [`pliron_cost_begin`], if any: `[total, part in blocks that run at most
/// once per call]` (static frequency at most the entry's).
pub fn pliron_cost_take() -> Option<[f64; 2]> {
    PLIRON_LAST_COST.with(|c| c.take())
}

/// The result of `VCode::emit`. Contains all information computed
/// during emission: actual machine code, optionally a disassembly,
/// and optionally metadata about the code layout.
pub struct EmitResult {
    /// The MachBuffer containing the machine code.
    pub buffer: MachBufferFinalized,

    /// Offset of each basic block, recorded during emission. Computed
    /// only if `machine_code_cfg_info` is enabled.
    pub bb_offsets: Vec<CodeOffset>,

    /// Final basic-block edges, in terms of code offsets of
    /// bb-starts. Computed only if `machine_code_cfg_info` is enabled.
    pub bb_edges: Vec<(CodeOffset, CodeOffset)>,

    /// The pretty-printed disassembly, if any. This uses the same
    /// pretty-printing for MachInsts as the pre-regalloc VCode Debug
    /// implementation, but additionally includes the prologue and
    /// epilogue(s), and makes use of the regalloc results.
    pub disasm: Option<String>,

    /// Value-labels information (debug metadata).
    pub value_labels_ranges: ValueLabelsRanges,
}

/// A builder for a VCode function body.
///
/// This builder has the ability to accept instructions in either
/// forward or reverse order, depending on the pass direction that
/// produces the VCode. The lowering from CLIF to VCode<MachInst>
/// ordinarily occurs in reverse order (in order to allow instructions
/// to be lowered only if used, and not merged) so a reversal will
/// occur at the end of lowering to ensure the VCode is in machine
/// order.
///
/// If built in reverse, block and instruction indices used once the
/// VCode is built are relative to the final (reversed) order, not the
/// order of construction. Note that this means we do not know the
/// final block or instruction indices when building, so we do not
/// hand them out. (The user is assumed to know them when appending
/// terminator instructions with successor blocks.)
pub struct VCodeBuilder<I: VCodeInst> {
    /// In-progress VCode.
    pub(crate) vcode: VCode<I>,

    /// In what direction is the build occurring?
    direction: VCodeBuildDirection,

    /// Debug-value label in-progress map, keyed by label. For each
    /// label, we keep disjoint ranges mapping to vregs. We'll flatten
    /// this into (vreg, range, label) tuples when done.
    debug_info: FxHashMap<ValueLabel, Vec<(InsnIndex, InsnIndex, VReg)>>,
}

/// Direction in which a VCodeBuilder builds VCode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VCodeBuildDirection {
    // TODO: add `Forward` once we need it and can test it adequately.
    /// Backward-build pass: we expect the producer to call `emit()`
    /// with instructions in reverse program order within each block.
    Backward,
}

impl<I: VCodeInst> VCodeBuilder<I> {
    /// Create a new VCodeBuilder.
    pub fn new(
        sigs: SigSet,
        abi: Callee<I::ABIMachineSpec>,
        emit_info: I::Info,
        block_order: BlockLoweringOrder,
        constants: VCodeConstants,
        direction: VCodeBuildDirection,
        log2_min_function_alignment: u8,
    ) -> Self {
        let vcode = VCode::new(
            sigs,
            abi,
            emit_info,
            block_order,
            constants,
            log2_min_function_alignment,
        );

        VCodeBuilder {
            vcode,
            direction,
            debug_info: FxHashMap::default(),
        }
    }

    pub fn init_retval_area(&mut self, vregs: &mut VRegAllocator<I>) -> CodegenResult<()> {
        self.vcode.abi.init_retval_area(&self.vcode.sigs, vregs)
    }

    /// Access the ABI object.
    pub fn abi(&self) -> &Callee<I::ABIMachineSpec> {
        &self.vcode.abi
    }

    /// Access the ABI object.
    pub fn abi_mut(&mut self) -> &mut Callee<I::ABIMachineSpec> {
        &mut self.vcode.abi
    }

    pub fn sigs(&self) -> &SigSet {
        &self.vcode.sigs
    }

    pub fn sigs_mut(&mut self) -> &mut SigSet {
        &mut self.vcode.sigs
    }

    /// Access to the BlockLoweringOrder object.
    pub fn block_order(&self) -> &BlockLoweringOrder {
        &self.vcode.block_order
    }

    /// Set the current block as the entry block.
    pub fn set_entry(&mut self, block: BlockIndex) {
        self.vcode.entry = block;
    }

    /// End the current basic block. Must be called after emitting vcode insts
    /// for IR insts and prior to ending the function (building the VCode).
    pub fn end_bb(&mut self) {
        let end_idx = self.vcode.insts.len();
        // Add the instruction index range to the list of blocks.
        self.vcode.block_ranges.push_end(end_idx);
        // End the successors list.
        let succ_end = self.vcode.block_succs.len();
        self.vcode.block_succ_range.push_end(succ_end);
        // End the blockparams list.
        let block_params_end = self.vcode.block_params.len();
        self.vcode.block_params_range.push_end(block_params_end);
        // End the branch blockparam args list.
        let branch_block_arg_succ_end = self.vcode.branch_block_arg_range.len();
        self.vcode
            .branch_block_arg_succ_range
            .push_end(branch_block_arg_succ_end);
    }

    pub fn add_block_param(&mut self, param: VirtualReg) {
        self.vcode.block_params.push(param.into());
    }

    fn add_branch_args_for_succ(&mut self, args: &[Reg]) {
        self.vcode
            .branch_block_args
            .extend(args.iter().map(|&arg| VReg::from(arg)));
        let end = self.vcode.branch_block_args.len();
        self.vcode.branch_block_arg_range.push_end(end);
    }

    /// Push an instruction for the current BB and current IR inst
    /// within the BB.
    pub fn push(&mut self, insn: I, loc: RelSourceLoc) {
        assert!(!insn.is_low_level_branch()); // These are not meant to be in VCode.
        self.vcode.insts.push(insn);
        self.vcode.srclocs.push(loc);
    }

    /// Add a successor block with branch args.
    pub fn add_succ(&mut self, block: BlockIndex, args: &[Reg]) {
        self.vcode.block_succs.push(block);
        self.add_branch_args_for_succ(args);
    }

    /// Add a debug value label to a register.
    pub fn add_value_label(&mut self, reg: Reg, label: ValueLabel) {
        // 1) In the reversed order, we consider the instructions
        //    that define ranges in the "debug_info" array to refer
        //    to the IP **after** them (when reversed):
        //      IP[2]__| Inst 3 |
        //      IP[1]__| Inst 2 |
        //      IP[0]__| Inst 1 |
        //             | Inst 0 |
        //    This is so that we can represent IP[<function start>],
        //    done at the cost of not being to represent IP[<function end>],
        //    which is OK since no values will be live at that point.
        // 2) The live range for "reg" begins at the current IP
        //    and continues until the next, in execution order,
        //    VReg that defines "label". Since the ranges are open
        //    at the end, the subtraction of 1 cancels out:
        //      [last..current IP] <=>
        //      [last..last emitted inst index] <=>
        //      [last..next_inst_index - 1] <=>
        //      [last..next_inst_index)
        //
        let next_inst_index = self.vcode.insts.len();
        if next_inst_index == 0 {
            // This would produce a defective [0..0) range.
            return;
        }
        let next_inst = InsnIndex::new(next_inst_index);
        let labels = self.debug_info.entry(label).or_insert_with(|| vec![]);
        let last = labels
            .last()
            .map(|(_start, end, _vreg)| *end)
            .unwrap_or(InsnIndex::new(0));
        labels.push((last, next_inst, reg.into()));
    }

    /// Access the constants.
    pub fn constants(&mut self) -> &mut VCodeConstants {
        &mut self.vcode.constants
    }

    fn compute_preds_from_succs(&mut self) {
        // Do a linear-time counting sort: first determine how many
        // times each block appears as a successor.
        let mut starts = vec![0u32; self.vcode.num_blocks()];
        for succ in &self.vcode.block_succs {
            starts[succ.index()] += 1;
        }

        // Determine for each block the starting index where that
        // block's predecessors should go. This is equivalent to the
        // ranges we need to store in block_pred_range.
        self.vcode.block_pred_range.reserve(starts.len());
        let mut end = 0;
        for count in starts.iter_mut() {
            let start = end;
            end += *count;
            *count = start;
            self.vcode.block_pred_range.push_end(end as usize);
        }
        let end = end as usize;
        debug_assert_eq!(end, self.vcode.block_succs.len());

        // Walk over the successors again, this time grouped by
        // predecessor, and push the predecessor at the current
        // starting position of each of its successors. We build
        // each group of predecessors in whatever order Ranges::iter
        // returns them; regalloc2 doesn't care.
        self.vcode.block_preds.resize(end, BlockIndex::invalid());
        for (pred, range) in self.vcode.block_succ_range.iter() {
            let pred = BlockIndex::new(pred);
            for succ in &self.vcode.block_succs[range] {
                let pos = &mut starts[succ.index()];
                self.vcode.block_preds[*pos as usize] = pred;
                *pos += 1;
            }
        }
        debug_assert!(self.vcode.block_preds.iter().all(|pred| pred.is_valid()));
    }

    /// Called once, when a build in Backward order is complete, to
    /// perform the overall reversal (into final forward order) and
    /// finalize metadata accordingly.
    fn reverse_and_finalize(&mut self, vregs: &VRegAllocator<I>) {
        let n_insts = self.vcode.insts.len();
        if n_insts == 0 {
            return;
        }

        // Reverse the per-block and per-inst sequences.
        self.vcode.block_ranges.reverse_index();
        self.vcode.block_ranges.reverse_target(n_insts);
        // block_params_range is indexed by block (and blocks were
        // traversed in reverse) so we reverse it; but block-param
        // sequences in the concatenated vec can remain in reverse
        // order (it is effectively an arena of arbitrarily-placed
        // referenced sequences).
        self.vcode.block_params_range.reverse_index();
        // Likewise, we reverse block_succ_range, but the block_succ
        // concatenated array can remain as-is.
        self.vcode.block_succ_range.reverse_index();
        self.vcode.insts.reverse();
        self.vcode.srclocs.reverse();
        // Likewise, branch_block_arg_succ_range is indexed by block
        // so must be reversed.
        self.vcode.branch_block_arg_succ_range.reverse_index();

        // To translate an instruction index *endpoint* in reversed
        // order to forward order, compute `n_insts - i`.
        //
        // Why not `n_insts - 1 - i`? That would be correct to
        // translate an individual instruction index (for ten insts 0
        // to 9 inclusive, inst 0 becomes 9, and inst 9 becomes
        // 0). But for the usual inclusive-start, exclusive-end range
        // idiom, inclusive starts become exclusive ends and
        // vice-versa, so e.g. an (inclusive) start of 0 becomes an
        // (exclusive) end of 10.
        let translate = |inst: InsnIndex| InsnIndex::new(n_insts - inst.index());

        // Generate debug-value labels based on per-label maps.
        for (label, tuples) in &self.debug_info {
            for &(start, end, vreg) in tuples {
                let vreg = vregs.resolve_vreg_alias(vreg);
                let fwd_start = translate(end);
                let fwd_end = translate(start);
                self.vcode
                    .debug_value_labels
                    .push((vreg, fwd_start, fwd_end, label.as_u32()));
            }
        }

        // Now sort debug value labels by VReg, as required
        // by regalloc2.
        self.vcode
            .debug_value_labels
            .sort_unstable_by_key(|(vreg, _, _, _)| *vreg);
    }

    fn collect_operands(&mut self, vregs: &VRegAllocator<I>) {
        let allocatable = PRegSet::from(self.vcode.abi.machine_env(self.vcode.num_insts()));
        for (i, insn) in self.vcode.insts.iter_mut().enumerate() {
            // Push operands from the instruction onto the operand list.
            //
            // We rename through the vreg alias table as we collect
            // the operands. This is better than a separate post-pass
            // over operands, because it has more cache locality:
            // operands only need to pass through L1 once. This is
            // also better than renaming instructions'
            // operands/registers while lowering, because here we only
            // need to do the `match` over the instruction to visit
            // its register fields (which is slow, branchy code) once.

            let mut op_collector =
                OperandCollector::new(&mut self.vcode.operands, allocatable, |vreg| {
                    vregs.resolve_vreg_alias(vreg)
                });
            insn.get_operands(&mut op_collector);
            let (ops, clobbers) = op_collector.finish();
            self.vcode.operand_ranges.push_end(ops);

            if clobbers != PRegSet::default() {
                self.vcode.clobbers.insert(InsnIndex::new(i), clobbers);
            }

            if let Some((dst, src)) = insn.is_move() {
                // We should never see non-virtual registers present in move
                // instructions.
                assert!(
                    src.is_virtual(),
                    "the real register {src:?} was used as the source of a move instruction"
                );
                assert!(
                    dst.to_reg().is_virtual(),
                    "the real register {:?} was used as the destination of a move instruction",
                    dst.to_reg()
                );
            }
        }

        // Translate blockparam args via the vreg aliases table as well.
        for arg in &mut self.vcode.branch_block_args {
            let new_arg = vregs.resolve_vreg_alias(*arg);
            trace!("operandcollector: block arg {:?} -> {:?}", arg, new_arg);
            *arg = new_arg;
        }
    }

    /// Build the final VCode.
    pub fn build(mut self, mut vregs: VRegAllocator<I>) -> VCode<I> {
        self.vcode.vreg_types = take(&mut vregs.vreg_types);

        if self.direction == VCodeBuildDirection::Backward {
            self.reverse_and_finalize(&vregs);
        }
        self.collect_operands(&vregs);

        self.compute_preds_from_succs();
        self.vcode.debug_value_labels.sort_unstable();

        // At this point, nothing in the vcode should mention any
        // VReg which has been aliased. All the appropriate rewriting
        // should have happened above. Just to be sure, let's
        // double-check each field which has vregs.
        // Note: can't easily check vcode.insts, resolved in collect_operands.
        // Operands are resolved in collect_operands.
        vregs.debug_assert_no_vreg_aliases(self.vcode.operands.iter().map(|op| op.vreg()));
        // Currently block params are never aliased to another vreg.
        vregs.debug_assert_no_vreg_aliases(self.vcode.block_params.iter().copied());
        // Branch block args are resolved in collect_operands.
        vregs.debug_assert_no_vreg_aliases(self.vcode.branch_block_args.iter().copied());
        // Debug value labels are resolved in reverse_and_finalize.
        vregs.debug_assert_no_vreg_aliases(
            self.vcode.debug_value_labels.iter().map(|&(vreg, ..)| vreg),
        );

        self.vcode
    }

    /// Add a user stack map for the associated instruction.
    pub fn add_user_stack_map(
        &mut self,
        inst: BackwardsInsnIndex,
        entries: &[ir::UserStackMapEntry],
    ) {
        let stack_map = ir::UserStackMap::new(entries, self.vcode.abi.sized_stackslot_offsets());
        let old_entry = self.vcode.user_stack_maps.insert(inst, stack_map);
        debug_assert!(old_entry.is_none());
    }

    /// Add debug tags for the associated instruction.
    pub fn add_debug_tags(&mut self, inst: BackwardsInsnIndex, entries: &[ir::DebugTag]) {
        let start = u32::try_from(self.vcode.debug_tag_pool.len()).unwrap();
        self.vcode.debug_tag_pool.extend(entries.iter().cloned());
        let end = u32::try_from(self.vcode.debug_tag_pool.len()).unwrap();
        self.vcode.debug_tags.insert(inst, start..end);
    }
}

const NO_INST_OFFSET: CodeOffset = u32::MAX;

impl<I: VCodeInst> VCode<I> {
    /// PLIRON: shrink-wrapping (`PLIRON_SHRINKWRAP=1`). The callee saves
    /// and frame allocation move from the entry block to the save block
    /// `S`, the nearest common dominator of every block that needs them; a
    /// return that `S` does not dominate tears down only the frame record.
    /// serde_json's `skip_to_escape` and pulldown-cmark's scanners return
    /// early through a ten-register save on most calls; LLVM's ShrinkWrap
    /// saves on the slow path only.
    ///
    /// A block needs the frame if it has an instruction that is not
    /// `pliron_frame_free` (calls, stack slots, `sp`/`fp`/`lr`), or an
    /// operand or regalloc move in a stack slot or a clobbered callee-saved
    /// register. `S` must not be the entry, must not sit on a cycle, must
    /// come before every block it dominates in emission order (unwind info
    /// is cumulative by address), and no return outside `S`'s dominance may
    /// be reachable from `S`. Returns `S` and, per block, whether a return
    /// there gets the full epilogue.
    #[allow(clippy::type_complexity)]
    fn pliron_shrink_wrap(
        &self,
        ra: &regalloc2::Output,
        order: &[BlockIndex],
    ) -> Option<(BlockIndex, Vec<bool>, Option<(SmallInstVec<I>, SmallInstVec<I>)>)> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_SHRINKWRAP").as_deref() != Ok("0")) {
            return None;
        }
        if PLIRON_SW_OFF.with(|c| c.get())
            || self.abi.call_conv() == crate::isa::CallConv::WindowsFastcall
        {
            return None;
        }
        static FRAME: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        // Default `2` since 2026-12-25; `=1` record moves only where saves do,
        // `=0` the record stays at the entry.
        let frame_mode = *FRAME.get_or_init(|| match std::env::var("PLIRON_SHRINKWRAP_FRAME").as_deref() {
            Ok("0") => 0,
            Ok("1") => 1,
            _ => 2,
        });
        let fl = self.abi.frame_layout();
        // Nothing but the frame record to place: only `=2` moves it.
        let record_only = fl.clobber_size == 0 && fl.fixed_frame_storage_size + fl.outgoing_args_size == 0;
        if record_only && (frame_mode < 2 || fl.setup_area_size == 0) {
            return None;
        }
        if fl.tail_args_size != fl.incoming_args_size || !self.abi.pliron_no_stack_checks() {
            return None;
        }
        let clob: crate::FxHashSet<regalloc2::PReg> =
            fl.clobbered_callee_saves.iter().map(|r| regalloc2::PReg::from(r.to_reg())).collect();
        let bad = |a: regalloc2::Allocation| a.is_stack() || a.as_reg().is_some_and(|r| clob.contains(&r));
        static RETCALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let sw_retcall = I::pliron_supports_sw_retcall()
            && *RETCALL.get_or_init(|| {
                std::env::var("PLIRON_SHRINKWRAP_RETCALL").as_deref() != Ok("0")
            });
        let nb = self.num_blocks();
        let mut needs = vec![false; nb];
        let mut rets = vec![false; nb];
        let mut insn_block = vec![0usize; self.insts.len()];
        for b in 0..nb {
            let r = self.block_ranges.get(b);
            for i in r.start..r.end {
                insn_block[i] = b;
                let inst = &self.insts[i];
                match inst.is_term() {
                    MachTerminator::Ret => {
                        rets[b] = true;
                        continue;
                    }
                    MachTerminator::RetCall => {
                        if !sw_retcall || fl.tail_args_size != 0 {
                            return None;
                        }
                        rets[b] = true;
                        if ra.inst_allocs(InsnIndex::new(i)).iter().any(|&a| bad(a)) {
                            needs[b] = true;
                        }
                        continue;
                    }
                    _ => {}
                }
                if !inst.pliron_frame_free() || ra.inst_allocs(InsnIndex::new(i)).iter().any(|&a| bad(a)) {
                    needs[b] = true;
                }
            }
        }
        for (pp, Edit::Move { from, to }) in &ra.edits {
            if bad(*from) || bad(*to) {
                needs[insn_block[pp.inst().index()]] = true;
            }
        }
        let entry = self.entry.index();
        let dbg = std::env::var_os("PLIRON_SHRINKWRAP_DEBUG").is_some();
        if dbg {
            let nl: Vec<usize> = (0..nb).filter(|&b| needs[b]).collect();
            eprintln!("shrink_wrap: needing blocks {:?} (entry needs: {})", &nl[..nl.len().min(20)], needs[entry]);
        }
        if needs[entry] || !needs.iter().any(|&x| x) {
            return None;
        }
        let succs = |b: usize| self.block_succs[self.block_succ_range.get(b)].iter().map(|s| s.index());
        // Reverse postorder from the entry, then iterative dominators.
        let mut rpo = Vec::with_capacity(nb);
        let mut seen = vec![false; nb];
        let mut stack = vec![(entry, false)];
        while let Some((b, done)) = stack.pop() {
            if done {
                rpo.push(b);
                continue;
            }
            if seen[b] {
                continue;
            }
            seen[b] = true;
            stack.push((b, true));
            for s in succs(b) {
                if !seen[s] {
                    stack.push((s, false));
                }
            }
        }
        rpo.reverse();
        let mut rpo_ix = vec![usize::MAX; nb];
        for (k, &b) in rpo.iter().enumerate() {
            rpo_ix[b] = k;
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for &b in &rpo {
            for s in succs(b) {
                preds[s].push(b);
            }
        }
        let mut idom = vec![usize::MAX; nb];
        idom[entry] = entry;
        let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
            while a != b {
                while rpo_ix[a] > rpo_ix[b] {
                    a = idom[a];
                }
                while rpo_ix[b] > rpo_ix[a] {
                    b = idom[b];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for &b in rpo.iter().skip(1) {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] != usize::MAX {
                        new = if new == usize::MAX { p } else { intersect(&idom, p, new) };
                    }
                }
                if new != usize::MAX && idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut sblk: Option<usize> = None;
        for b in 0..nb {
            if needs[b] && seen[b] {
                sblk = Some(match sblk {
                    None => b,
                    Some(x) => intersect(&idom, x, b),
                });
            }
        }
        let mut sb = sblk?;
        // Reachability from S; S on a cycle climbs the dominator tree until
        // it is not (the save runs once, before the loop).
        let reach_from = |sb: usize| {
            let mut reach = vec![false; nb];
            let mut wl: Vec<usize> = succs(sb).collect();
            while let Some(b) = wl.pop() {
                if reach[b] {
                    continue;
                }
                reach[b] = true;
                wl.extend(succs(b));
            }
            reach
        };
        let mut reach = reach_from(sb);
        let mut climb = 0;
        let dom_by = |idom: &[usize], s: usize, mut b: usize| loop {
            if b == s {
                return true;
            }
            if b == entry || idom[b] == usize::MAX {
                return false;
            }
            b = idom[b];
        };
        // Off cycles, and closed: every block reachable from S dominated by
        // it (shrink_split duplicated the shared returns).
        while sb != entry
            && climb < 32
            && (reach[sb] || (0..nb).any(|b| reach[b] && !dom_by(&idom, sb, b)))
        {
            sb = idom[sb];
            reach = reach_from(sb);
            climb += 1;
        }
        if dbg {
            eprintln!("shrink_wrap: save block {sb} (climbed {climb})");
        }
        if sb == entry {
            return None;
        }
        let dominated = |mut b: usize| loop {
            if b == sb {
                return true;
            }
            if b == entry || idom[b] == usize::MAX {
                return false;
            }
            b = idom[b];
        };
        // An outside return reachable from S rules it out.
        if reach[sb] {
            if dbg {
                eprintln!("shrink_wrap: save block on a cycle");
            }
            return None;
        }
        let mut full = vec![false; nb];
        for b in 0..nb {
            if rets[b] {
                if dominated(b) {
                    full[b] = true;
                } else if reach[b] {
                    if dbg {
                        eprintln!("shrink_wrap: return block {b} reachable from S but not dominated");
                    }
                    return None;
                }
            }
        }
        // Emission order: S before every block it dominates.
        let pos_s = order.iter().position(|b| b.index() == sb)?;
        for (k, b) in order.iter().enumerate() {
            if k < pos_s && b.index() != sb && seen[b.index()] && dominated(b.index()) {
                return None;
            }
        }
        // PLIRON_SHRINKWRAP_FRAME: the frame record moves to S too (LLVM's
        // ShrinkWrap places it with the saves). Every block S does not
        // dominate is frame-free already (S dominates each block that needs
        // the frame); the frame record's registers (fp, lr) must not be
        // written there either (`PLIRON_X30` allocates lr), and a return
        // there is a bare `ret`. Unwind information is exact at every call
        // (all calls are under S), as for the callee saves.
        // `=2`: also functions whose frame is the record alone (calls and no
        // callee saves: shrink-wrapping had nothing to move there).
        let frame = if frame_mode >= 1 {
            self.abi.pliron_frame_setup_split().and_then(|(entry, rec, regs)| {
                let fr: smallvec::SmallVec<[regalloc2::PReg; 2]> =
                    regs.iter().map(|&r| regalloc2::PReg::from(r)).collect();
                let hit = |a: regalloc2::Allocation| a.as_reg().is_some_and(|r| fr.contains(&r));
                let mut outside = vec![false; nb];
                for b in 0..nb {
                    outside[b] = seen[b] && !dominated(b);
                }
                for b in 0..nb {
                    if !outside[b] {
                        continue;
                    }
                    let r = self.block_ranges.get(b);
                    for i in r.start..r.end {
                        if ra.inst_allocs(InsnIndex::new(i)).iter().any(|&a| hit(a)) {
                            return None;
                        }
                    }
                }
                for (pp, Edit::Move { from, to }) in &ra.edits {
                    if outside[insn_block[pp.inst().index()]] && (hit(*from) || hit(*to)) {
                        return None;
                    }
                }
                if dbg {
                    eprintln!("shrink_wrap: frame record moves to {sb}");
                }
                Some((entry, rec))
            })
        } else {
            None
        };
        if record_only && frame.is_none() {
            return None;
        }
        Some((BlockIndex::new(sb), full, frame))
    }

    /// PLIRON: the post-allocation rewrites applied at emission: reload PRE
    /// (`reload_pre_rounds`), then reload CSE (`reload_cse`).
    pub(crate) fn post_alloc(&self, ra: &regalloc2::Output) -> Option<regalloc2::Output> {
        match self.reload_pre_rounds(ra) {
            Some(o) => Some(self.reload_cse(&o).unwrap_or(o)),
            None => self.reload_cse(ra),
        }
    }

    /// PLIRON: reload CSE (`PLIRON_RELOADCSE=1`). regalloc2 gives each use
    /// of a spilled value its own reload, often into a fresh register, so
    /// one block may load the same slot several times
    /// (pulldown's `handle_inline_pass1` loaded `[sp, #0x3c0]` into
    /// `x0`, `x8`, `x12` and `x14` within a dozen instructions). Scanning
    /// each block forward, track which registers hold which slot's value;
    /// a reload into a register that already holds it is dropped, and a
    /// reload into another register becomes a register move (eliminated
    /// at rename on Apple cores, against a load's latency). A register's
    /// fact dies when it is written (def, clobber or edit), a slot's when
    /// it is stored. Rematerialized values are skipped: their slot may
    /// never be written.
    pub(crate) fn reload_cse(&self, ra: &regalloc2::Output) -> Option<regalloc2::Output> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_RELOADCSE").as_deref() != Ok("0"))
            || !self.debug_value_labels.is_empty()
            || ra.edits.is_empty()
        {
            return None;
        }
        let mut remat = crate::FxHashSet::default();
        if std::env::var("PLIRON_REMAT").as_deref() != Ok("0") && !ra.edit_vregs.is_empty() {
            let probe = Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int)));
            for (i, inst) in self.insts.iter().enumerate() {
                if inst.rematerialize(probe).is_none() {
                    continue;
                }
                if let [op] = &self.operands[self.operand_ranges.get(i)]
                    && op.kind() == OperandKind::Def
                {
                    remat.insert(op.vreg().vreg());
                }
            }
        }
        static SPILL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let spill_cse = *SPILL.get_or_init(|| std::env::var("PLIRON_SPILLCSE").as_deref() != Ok("0"));
        static RELOAD_ANY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let reload_any = *RELOAD_ANY
            .get_or_init(|| std::env::var("PLIRON_RELOADCSE_ANY").as_deref() != Ok("0"));
        let vreg_of = |e: usize| ra.edit_vregs.get(e).copied().flatten();
        let is_remat = |e: usize| vreg_of(e).is_some_and(|v| remat.contains(&v.vreg()));
        // Per edit: keep (None), drop (Some(None)), or replace (Some(Some(edit))).
        let mut fix: Vec<Option<Option<Edit>>> = vec![None; ra.edits.len()];
        let mut alloc_fixes: Vec<(usize, Allocation)> = Vec::new();
        let mut changed = false;
        let nb = self.num_blocks();
        // Facts at each block's end, for single-predecessor successors.
        let mut at_end: Vec<Option<crate::FxHashMap<PReg, regalloc2::SpillSlot>>> = vec![None; nb];
        type Holds = crate::FxHashMap<PReg, regalloc2::SpillSlot>;
        // Facts on entry to `b`. With spill CSE (default; `PLIRON_SPILLCSE=0`
        // off): the intersection over
        // all predecessors (unscanned ones, `None`, are optimistic top), so
        // facts survive loop headers; iterated to a fixpoint below.
        // Otherwise: a single already-scanned predecessor's end facts.
        let entry = regalloc2::Function::entry_block(self).index();
        let in_state = |b: usize, at_end: &Vec<Option<Holds>>| -> Holds {
            let preds = regalloc2::Function::block_preds(self, BlockIndex::new(b));
            if !spill_cse {
                return match preds {
                    [p] if p.index() < b => at_end[p.index()].clone().unwrap_or_default(),
                    _ => Default::default(),
                };
            }
            if b == entry || preds.is_empty() {
                return Default::default();
            }
            let mut acc: Option<Holds> = None;
            for p in preds {
                let Some(h) = &at_end[p.index()] else { continue };
                acc = Some(match acc {
                    None => h.clone(),
                    Some(mut a) => {
                        a.retain(|k, v| h.get(k) == Some(v));
                        a
                    }
                });
            }
            acc.unwrap_or_default()
        };
        let scan = |b: usize,
                    holds_in: Holds,
                    fix: &mut Vec<Option<Option<Edit>>>,
                    mut alloc_fix: Option<&mut Vec<(usize, Allocation)>>,
                    changed: &mut bool|
         -> Holds {
            let r = self.block_ranges.get(b);
            let mut e = ra
                .edits
                .partition_point(|&(p, _)| p < ProgPoint::before(InsnIndex::new(r.start)));
            // reg -> slot whose value it holds. A block entered only from
            // one already-scanned predecessor starts from that block's end.
            let mut holds = holds_in;
            let kill_reg = |holds: &mut crate::FxHashMap<PReg, regalloc2::SpillSlot>, p: PReg| {
                holds.remove(&p);
            };
            let kill_slot = |holds: &mut crate::FxHashMap<PReg, regalloc2::SpillSlot>, s: regalloc2::SpillSlot| {
                holds.retain(|_, v| *v != s);
            };
            let edit = |e: usize, holds: &mut crate::FxHashMap<PReg, regalloc2::SpillSlot>, fix: &mut Vec<Option<Option<Edit>>>, changed: &mut bool| {
                let Edit::Move { from, to } = ra.edits[e].1;
                let remat_e = is_remat(e);
                match (from.as_stack(), to.as_reg(), from.as_reg(), to.as_stack()) {
                    // Reload R <- [S].
                    (Some(s), Some(r), _, _) if !remat_e => {
                        if holds.get(&r) == Some(&s) {
                            fix[e] = Some(None);
                            *changed = true;
                            return;
                        }
                        let src = holds
                            .iter()
                            .filter(|(p, v)| **v == s && p.class() == r.class())
                            .map(|(p, _)| *p)
                            .min_by_key(|p| p.hw_enc());
                        if let Some(src) = src {
                            fix[e] = Some(Some(Edit::Move { from: Allocation::reg(src), to }));
                            *changed = true;
                        }
                        holds.insert(r, s);
                    }
                    // Spill [S] <- R: R and S now agree. If they already
                    // did (R was reloaded from S, or spilled there, and
                    // neither changed since), the store is dead:
                    // on by default (`PLIRON_SPILLCSE=0` keeps it). A loop's split range
                    // reloaded a loop invariant and stored it straight
                    // back every iteration (pulldown's special-byte scan
                    // with its callback inlined).
                    (_, _, Some(r), Some(s)) if !remat_e => {
                        if spill_cse && holds.get(&r) == Some(&s) {
                            fix[e] = Some(None);
                            *changed = true;
                            return;
                        }
                        kill_slot(holds, s);
                        holds.insert(r, s);
                    }
                    // Register move R2 <- R1: R2 inherits R1's fact.
                    (_, Some(r2), Some(r1), _) => {
                        let f = holds.get(&r1).copied();
                        kill_reg(holds, r2);
                        if let Some(s) = f {
                            holds.insert(r2, s);
                        }
                    }
                    _ => {
                        if let Some(r) = to.as_reg() {
                            kill_reg(holds, r);
                        }
                        if let Some(s) = to.as_stack() {
                            kill_slot(holds, s);
                        }
                    }
                }
            };
            for i in r.clone() {
                let ii = InsnIndex::new(i);
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::before(ii) {
                    edit(e, &mut holds, fix, changed);
                    e += 1;
                }
                let ops = &self.operands[self.operand_ranges.get(i)];
                let inst_allocs = ra.inst_allocs(ii);
                // Early defs write at `OperandPos::Early` and conflict with
                // `Early` uses on the same instruction, so kill them before
                // forwarding any `OperandConstraint::Any` stack use.
                for (op, a) in ops.iter().zip(inst_allocs) {
                    if op.kind() == OperandKind::Def && op.pos() == regalloc2::OperandPos::Early {
                        if let Some(p) = a.as_reg() {
                            kill_reg(&mut holds, p);
                        }
                        if let Some(s) = a.as_stack() {
                            kill_slot(&mut holds, s);
                        }
                    }
                }
                // PLIRON (`PLIRON_RELOADCSE_ANY`, default on, `=0` off): on x64,
                // `GprMem`/`XmmMem` uses carry `OperandConstraint::Any`, so
                // regalloc2 assigns `Allocation::stack(s)` directly in
                // `ra.allocs` without emitting a `Reload` edit. When `holds`
                // proves a live physical register already holds `s` (e.g.
                // immediately after a spill `mov %r14, 0x80(%rsp)` feeding
                // `test %r14d, 0x80(%rsp)` in `compress_inner`, or
                // `cmpb $0xff, 0x10(%rsp)` / `testb %cl, 0x10(%rsp)` in
                // `decompress_fast`), rewrite the allocation to that register to
                // avoid a 5-cycle STLF memory read and restore compare+branch
                // macro-fusion.
                if reload_any
                    && let Some(afix) = alloc_fix.as_deref_mut()
                {
                    let base = ra.inst_alloc_offsets[i] as usize;
                    for (k, (op, a)) in ops.iter().zip(inst_allocs).enumerate() {
                        if op.kind() == OperandKind::Use
                            && op.constraint() == regalloc2::OperandConstraint::Any
                            && op.pos() == regalloc2::OperandPos::Early
                            && let Some(s) = a.as_stack()
                            && !remat.contains(&op.vreg().vreg())
                        {
                            let cls = op.class();
                            let src = holds
                                .iter()
                                .filter(|(p, v)| **v == s && p.class() == cls)
                                .map(|(p, _)| *p)
                                .min_by_key(|p| {
                                    (
                                        !inst_allocs.iter().any(|oa| oa.as_reg() == Some(*p)),
                                        p.hw_enc(),
                                    )
                                });
                            if let Some(src) = src {
                                afix.push((base + k, Allocation::reg(src)));
                                *changed = true;
                            }
                        }
                    }
                }
                for p in self.inst_clobbers(ii) {
                    kill_reg(&mut holds, p);
                }
                for (op, a) in ops.iter().zip(inst_allocs) {
                    if op.kind() == OperandKind::Def && op.pos() != regalloc2::OperandPos::Early {
                        if let Some(p) = a.as_reg() {
                            kill_reg(&mut holds, p);
                        }
                        if let Some(s) = a.as_stack() {
                            kill_slot(&mut holds, s);
                        }
                    }
                }
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::after(ii) {
                    edit(e, &mut holds, fix, changed);
                    e += 1;
                }
            }
            holds
        };
        if spill_cse {
            // Optimistic iteration: facts only shrink once a block is
            // scanned; apply nothing unless it settles.
            let mut scratch = vec![None; ra.edits.len()];
            let mut sc = false;
            let mut settled = false;
            for _ in 0..8 {
                let mut moved = false;
                for b in 0..nb {
                    let h = scan(b, in_state(b, &at_end), &mut scratch, None, &mut sc);
                    if at_end[b].as_ref() != Some(&h) {
                        at_end[b] = Some(h);
                        moved = true;
                    }
                }
                if !moved {
                    settled = true;
                    break;
                }
            }
            if !settled {
                return None;
            }
            for b in 0..nb {
                scan(b, in_state(b, &at_end), &mut fix, Some(&mut alloc_fixes), &mut changed);
            }
        } else {
            for b in 0..nb {
                let h = scan(b, in_state(b, &at_end), &mut fix, Some(&mut alloc_fixes), &mut changed);
                at_end[b] = Some(h);
            }
        }
        if !changed {
            return None;
        }
        let mut out = ra.clone();
        for (idx, new_alloc) in alloc_fixes {
            out.allocs[idx] = new_alloc;
        }
        out.edits.clear();
        out.edit_vregs.clear();
        let keep_vregs = !ra.edit_vregs.is_empty();
        for (k, (p, ed)) in ra.edits.iter().enumerate() {
            match &fix[k] {
                None => out.edits.push((*p, ed.clone())),
                Some(None) => continue,
                Some(Some(n)) => out.edits.push((*p, n.clone())),
            }
            if keep_vregs {
                out.edit_vregs.push(ra.edit_vregs[k]);
            }
        }
        Some(out)
    }

    /// PLIRON XZRFOLD (`PLIRON_XZRFOLD=0` off, default on): fold stores
    /// of a materialized zero into direct zero-register stores, and drop
    /// the materialization. Post-alloc scan in the `reload_cse` shape
    /// (blocks in vcode order, edits interleaved by program point, inst
    /// operands zipped with their allocations): track each preg whose
    /// in-block def is a zero materialization (`pliron_zero_def` —
    /// aarch64 `orr xN, xzr, xzr` / `movz xN, #0`); the preg provably
    /// holds integer zero until its next write. If every read of the
    /// preg in that window is a foldable store — an edit move to a
    /// spill slot (the edge-copy storm shape: the store is emitted from
    /// the edit as `str xN, [sp]`, and rewriting the edit's source to
    /// the zero register makes it `str xzr, [sp]`) or the data operand
    /// of a plain integer store inst (`pliron_int_store_data`) — then
    /// the materialization itself is dead and skipped at emission. A
    /// chain with no reads at all before the preg's rewrite is a plain
    /// dead materialization and skipped the same way. Anything else
    /// (register moves, ALU uses, calls, address operands, block end)
    /// poisons the chain: nothing is rewritten. The substitution is
    /// bit-exact — the stored value is zero either way — so memory
    /// flags do not matter, but the ISA hook never matches atomic,
    /// writeback or FP/vector store forms in the first place.
    ///
    /// Soundness notes: chains never cross block boundaries, so the
    /// emission order's deviations from vcode order (placement,
    /// EDGEHOIST's edit motion, TAILDUP's replay) cannot move a use
    /// ahead of the def — both are stream insts or same-block edits,
    /// and stream defs always precede the terminator the edits attach
    /// to. Bails out entirely with debug value labels (same as
    /// reload_cse): the dropped materialization would read as garbage
    /// in a debugger. Linear: one operand/edit pass per function.
    ///
    /// Returns `(zskip, zuses, zedits)`: inst indices whose emission is
    /// skipped, `(inst, operand-ordinal)` stream-store data uses to
    /// rewrite to the zero register inside `apply_allocs`, and edit
    /// indices whose `from` becomes the zero register's allocation.
    pub(crate) fn xzr_fold_scan(
        &self,
        ra: &regalloc2::Output,
    ) -> (
        Vec<bool>,
        crate::FxHashSet<(u32, u32)>,
        crate::FxHashSet<u32>,
    ) {
        let empty = || {
            (
                Vec::new(),
                crate::FxHashSet::default(),
                crate::FxHashSet::default(),
            )
        };
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_XZRFOLD").as_deref() != Ok("0")) {
            return empty();
        }
        // Debug value labels are deliberately NOT a bail condition:
        // codegen must be identical with and without `-g` (the debuginfo
        // stanza checks it), and the fold is value-preserving — the
        // vreg-to-location mapping regalloc computed is untouched, so
        // locations stay accurate except for the narrow window in which a
        // label-tracked user variable IS the constant zero sitting in the
        // materialization preg (a debugger would read the preg before the
        // zero was stored). Same tradeoff the inst-skipping peepholes
        // already make: correctness of the machine never depends on the
        // labels.
        if I::pliron_zero_reg().is_none() {
            return empty();
        }

        // Preg liveness, for chain termination at block ends. A chain
        // still open at the end of its block means the preg physically
        // holds zero there; the fold is exact iff no successor reads the
        // preg before rewriting it — and because inter-block value flow
        // at the machine level is purely physical, *any* upward-exposed
        // read of the preg downstream is a read of that zero, whatever
        // vreg it belongs to. Standard backward dataflow over per-block
        // upward-exposed-use / written-anywhere sets, iterated to a
        // fixpoint; pass-throughs need no explicit handling because
        // `liveout - def` propagates through blocks that never mention
        // the preg. Invisible events are safe by direction: a missed
        // write (prologue/epilogue fiddling) only grows liveness, which
        // only refuses folds. Anything that would read a preg outside
        // the operand/edit model would be unsound for every other
        // consumer of `inst_clobbers`/operand scanning too.
        let nb = self.num_blocks();
        let mut usebefore: Vec<PRegSet> = Vec::with_capacity(nb);
        let mut defset: Vec<PRegSet> = Vec::with_capacity(nb);
        for b in 0..nb {
            let mut useb = PRegSet::empty();
            let mut def = PRegSet::empty();
            // A read of a preg with no earlier write in the block is
            // upward-exposed: it may observe a value that flows in.
            macro_rules! use_of {
                ($a:expr) => {
                    if let Some(p) = $a {
                        if !def.contains(p) {
                            useb = useb.with(p);
                        }
                    }
                };
            }
            let r = self.block_ranges.get(b);
            let mut e = ra
                .edits
                .partition_point(|&(p, _)| p < ProgPoint::before(InsnIndex::new(r.start)));
            for i in r.clone() {
                let ii = InsnIndex::new(i);
                macro_rules! edit {
                    ($ei:expr) => {
                        let Edit::Move { from, to } = ra.edits[$ei].1;
                        if from != to {
                            use_of!(from.as_reg());
                            if let Some(tp) = to.as_reg() {
                                def = def.with(tp);
                            }
                        }
                    };
                }
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::before(ii) {
                    edit!(e);
                    e += 1;
                }
                for (op, a) in self.operands[self.operand_ranges.get(i)]
                    .iter()
                    .zip(ra.inst_allocs(ii))
                {
                    if op.kind() == OperandKind::Use {
                        use_of!(a.as_reg());
                    }
                }
                // Clobbers (and defs below) are writes, which take
                // effect after the inst's uses are read — order them
                // after the use scan so a use of a live-in preg in a
                // clobbering inst (a call arg) still counts as
                // upward-exposed.
                for p in self.inst_clobbers(ii) {
                    def = def.with(p);
                }
                for (op, a) in self.operands[self.operand_ranges.get(i)]
                    .iter()
                    .zip(ra.inst_allocs(ii))
                {
                    if op.kind() == OperandKind::Def {
                        if let Some(p) = a.as_reg() {
                            def = def.with(p);
                        }
                    }
                }
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::after(ii) {
                    edit!(e);
                    e += 1;
                }
            }
            usebefore.push(useb);
            defset.push(def);
        }
        // Backward fixpoint: liveout[b] = union of livein[succs];
        // livein[b] = usebefore[b] | (liveout[b] - defset[b]).
        let mut livein = usebefore.clone();
        let mut liveout: Vec<PRegSet> = vec![PRegSet::empty(); nb];
        let mut converged = false;
        for _ in 0..64 {
            let mut changed = false;
            for b in (0..nb).rev() {
                let mut out = PRegSet::empty();
                let range = self.block_succ_range.get(b);
                for &s in &self.block_succs[range] {
                    if s.index() < nb {
                        out.union_from(livein[s.index()]);
                    }
                }
                // livein[b] = usebefore[b] | (out - defset[b])
                let mut inn = usebefore[b];
                for p in out {
                    if !defset[b].contains(p) {
                        inn = inn.with(p);
                    }
                }
                if inn != livein[b] || out != liveout[b] {
                    livein[b] = inn;
                    liveout[b] = out;
                    changed = true;
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            return empty();
        }

        let mut zskip = vec![false; self.insts.len()];
        let mut zuses = crate::FxHashSet::default();
        let mut zedits = crate::FxHashSet::default();
        let mut any = false;

        enum UseRef {
            Stream(u32, u32),
            Edit(u32),
        }
        struct Chain {
            def: u32,
            uses: Vec<UseRef>,
            bad: bool,
        }

        for b in 0..self.num_blocks() {
            let mut chains: crate::FxHashMap<PReg, Chain> = crate::FxHashMap::default();
            // Finish a chain at the end of its window (the preg's next
            // write). A clean chain folds: the def is skipped even with
            // no uses at all (a dead materialization). Chains still open
            // at a block boundary are simply dropped: the preg may be
            // live-out with unseen readers.
            macro_rules! finish {
                ($c:expr) => {
                    let c: Chain = $c;
                    if !c.bad {
                        zskip[c.def as usize] = true;
                        any = true;
                        for u in c.uses {
                            match u {
                                UseRef::Stream(ii, ord) => {
                                    zuses.insert((ii, ord));
                                }
                                UseRef::Edit(e) => {
                                    zedits.insert(e);
                                }
                            }
                        }
                    }
                };
            }
            macro_rules! clobber {
                ($p:expr) => {
                    if let Some(c) = chains.remove(&$p) {
                        finish!(c);
                    }
                };
            }

            let r = self.block_ranges.get(b);
            let mut e = ra
                .edits
                .partition_point(|&(p, _)| p < ProgPoint::before(InsnIndex::new(r.start)));
            for i in r.clone() {
                let ii = InsnIndex::new(i);
                // Edits before (then after) this inst, in progpoint
                // order. A move reads `from` before writing `to`.
                macro_rules! edit {
                    ($ei:expr) => {
                        let Edit::Move { from, to } = ra.edits[$ei].1;
                        if from != to {
                            if let Some(fp) = from.as_reg() {
                                if let Some(c) = chains.get_mut(&fp) {
                                    if to.as_stack().is_some() {
                                        c.uses.push(UseRef::Edit($ei as u32));
                                    } else {
                                        c.bad = true;
                                    }
                                }
                            }
                            if let Some(tp) = to.as_reg() {
                                clobber!(tp);
                            }
                        }
                    };
                }
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::before(ii) {
                    edit!(e);
                    e += 1;
                }
                let ops = &self.operands[self.operand_ranges.get(i)];
                let allocs = ra.inst_allocs(ii);
                // Uses first: an inst reads its uses before writing
                // defs, and regalloc never shares a preg between an
                // early def and a use of the same inst.
                let data = self.insts[i].pliron_int_store_data();
                for (k, (op, a)) in ops.iter().zip(allocs).enumerate() {
                    if op.kind() != OperandKind::Use {
                        continue;
                    }
                    let Some(p) = a.as_reg() else { continue };
                    let Some(c) = chains.get_mut(&p) else { continue };
                    // Foldable only as the data operand of a plain
                    // integer store, unambiguous: the store's data vreg
                    // must be this operand's vreg, and no other use
                    // operand of the inst may share it (a `str xN,
                    // [xN]` shape — the address position must never
                    // take the zero register, where reg 31 reads as
                    // sp).
                    let foldable = match (c.bad, data) {
                        (false, Some((d1, d2))) => {
                            let dv = op.vreg();
                            let is_data = Reg::from_virtual_reg(dv) == d1
                                || d2.is_some_and(|d2| Reg::from_virtual_reg(dv) == d2);
                            is_data && {
                                let mut n = 0;
                                for op2 in ops.iter() {
                                    if op2.kind() == OperandKind::Use && op2.vreg() == dv {
                                        n += 1;
                                    }
                                }
                                n == 1
                            }
                        }
                        _ => false,
                    };
                    if foldable {
                        c.uses.push(UseRef::Stream(i as u32, k as u32));
                    } else {
                        c.bad = true;
                    }
                }
                // Uses are read before the inst's clobbers/defs take
                // effect, so clobber processing comes after the use
                // scan above: a call whose fixed-use arg sits in a
                // chained preg must poison the chain before the call's
                // clobber would finalize it as dead.
                for p in self.inst_clobbers(ii) {
                    clobber!(p);
                }
                let mut zero_def_preg = None;
                for (op, a) in ops.iter().zip(allocs) {
                    if op.kind() != OperandKind::Def {
                        continue;
                    }
                    if let Some(p) = a.as_reg() {
                        clobber!(p);
                        if self.insts[i].pliron_zero_def() {
                            zero_def_preg = Some(p);
                        }
                    }
                }
                if let Some(p) = zero_def_preg {
                    chains.insert(
                        p,
                        Chain {
                            def: i as u32,
                            uses: Vec::new(),
                            bad: false,
                        },
                    );
                }
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::after(ii) {
                    edit!(e);
                    e += 1;
                }
            }
            // Block end: a chain still open means the preg physically
            // holds zero there. It folds iff the preg is not live-out —
            // no successor reads it before rewriting it, so the zero is
            // unobservable. Live-out (or unknown) chains are dropped.
            for (p, c) in chains {
                if !liveout[b].contains(p) {
                    finish!(c);
                }
            }
        }

        if !any {
            return empty();
        }
        (zskip, zuses, zedits)
    }

    /// PLIRON: `reload_pre` repeated while it moves something, up to
    /// `PLIRON_RELOADPRE_ROUNDS` (default 3) times: a reload moved into a
    /// preheader that is itself in a loop can move again.
    pub(crate) fn reload_pre_rounds(&self, ra: &regalloc2::Output) -> Option<regalloc2::Output> {
        static ROUNDS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let n = *ROUNDS.get_or_init(|| {
            std::env::var("PLIRON_RELOADPRE_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(3)
        });
        let mut cur = self.reload_pre(ra)?;
        for _ in 1..n {
            match self.reload_pre(&cur) {
                Some(o) => cur = o,
                None => break,
            }
        }
        Some(cur)
    }

    /// PLIRON: reload PRE (`PLIRON_RELOADPRE=0` disables). regalloc2 puts
    /// a spilled value's reload right before each use, so a value spilled
    /// across a loop's cold path (a call) is reloaded on every trip around
    /// the hot path even when its register survives the trip (serde_json's
    /// escape scan rebuilt its table address per byte). A reload `R <- [S]`
    /// in block B, with nothing earlier in B touching R or writing S, is
    /// redundant along a predecessor that already ends with R holding the
    /// value. When at least one predecessor does, the reload moves to the
    /// ends of the others. Those are single-successor blocks (a block with
    /// several predecessors has no critical in-edges), so each runs at most
    /// as often as B and no path executes more loads. Returns the rewritten
    /// allocation, or `None` when nothing moved.
    pub(crate) fn reload_pre(&self, ra: &regalloc2::Output) -> Option<regalloc2::Output> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_RELOADPRE").as_deref() != Ok("0"))
            || !self.debug_value_labels.is_empty()
            || ra.edits.is_empty()
        {
            return None;
        }
        #[derive(Clone, Copy)]
        enum It {
            I(usize),
            E(usize),
        }
        let nb = self.num_blocks();
        let mut items: Vec<Vec<It>> = Vec::with_capacity(nb);
        for b in 0..nb {
            let r = self.block_ranges.get(b);
            let mut v = Vec::with_capacity(r.len() + 4);
            let mut e = ra
                .edits
                .partition_point(|&(p, _)| p < ProgPoint::before(InsnIndex::new(r.start)));
            for i in r.clone() {
                let ii = InsnIndex::new(i);
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::before(ii) {
                    v.push(It::E(e));
                    e += 1;
                }
                v.push(It::I(i));
                while e < ra.edits.len() && ra.edits[e].0 <= ProgPoint::after(ii) {
                    v.push(It::E(e));
                    e += 1;
                }
            }
            items.push(v);
        }
        // Vregs whose reload is a rematerialization (see `remat_def` in
        // `emit`): any copy of one holds the same value, so the fact to
        // track is "R was last written with V", whatever happens to S.
        let mut remat = crate::FxHashSet::default();
        if std::env::var("PLIRON_REMAT").as_deref() != Ok("0") && !ra.edit_vregs.is_empty() {
            let probe = Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int)));
            for (i, inst) in self.insts.iter().enumerate() {
                if inst.rematerialize(probe).is_none() {
                    continue;
                }
                if let [op] = &self.operands[self.operand_ranges.get(i)]
                    && op.kind() == OperandKind::Def
                {
                    remat.insert(op.vreg().vreg());
                }
            }
        }
        let vreg_of = |e: usize| ra.edit_vregs.get(e).copied().flatten();
        let ops = |i: usize| {
            self.operands[self.operand_ranges.get(i)]
                .iter()
                .zip(ra.inst_allocs(InsnIndex::new(i)))
        };
        let inst_writes = |i: usize, r: Option<PReg>, s: Option<regalloc2::SpillSlot>| {
            (r.is_some_and(|r| self.inst_clobbers(InsnIndex::new(i)).contains(r)))
                || ops(i).any(|(op, a)| {
                    op.kind() == OperandKind::Def
                        && ((r.is_some() && a.as_reg() == r) || (s.is_some() && a.as_stack() == s))
                })
        };
        // What `b` does to the fact, scanning back from its end: `Some(true)`
        // establishes it, `Some(false)` kills it, `None` passes it through.
        let local = |b: usize, r: PReg, s: regalloc2::SpillSlot, v: Option<VReg>| -> Option<bool> {
            let rm = v.filter(|v| remat.contains(&v.vreg()));
            for &it in items[b].iter().rev() {
                match it {
                    It::E(e) => {
                        let Edit::Move { from, to } = ra.edits[e].1;
                        if let Some(v) = rm {
                            if to.as_reg() == Some(r) {
                                return Some(vreg_of(e) == Some(v));
                            }
                        } else if to.as_reg() == Some(r) {
                            return Some(from.as_stack() == Some(s));
                        } else if to.as_stack() == Some(s) {
                            return Some(from.as_reg() == Some(r));
                        }
                    }
                    It::I(i) => {
                        if let Some(v) = rm {
                            if inst_writes(i, Some(r), None) {
                                let def_v = ops(i).any(|(op, a)| {
                                    op.kind() == OperandKind::Def && a.as_reg() == Some(r) && op.vreg() == v
                                });
                                return Some(
                                    def_v && !self.inst_clobbers(InsnIndex::new(i)).contains(r),
                                );
                            }
                        } else if inst_writes(i, Some(r), Some(s)) {
                            return Some(false);
                        }
                    }
                }
            }
            None
        };
        const REGION: usize = 64;
        let mut dead = crate::FxHashSet::default();
        let mut added: Vec<(ProgPoint, Edit, Option<VReg>)> = vec![];
        let mut budget = 512usize;
        for b in 0..nb {
            let preds = self.block_preds(BlockIndex::new(b));
            if BlockIndex::new(b) == self.entry || preds.is_empty() {
                continue;
            }
            let mut touched = PRegSet::empty();
            let mut wslots = crate::FxHashSet::default();
            for &it in &items[b] {
                match it {
                    It::E(e) => {
                        let Edit::Move { from, to } = ra.edits[e].1;
                        if let (Some(s), Some(r)) = (from.as_stack(), to.as_reg())
                            && !touched.contains(r)
                            && !wslots.contains(&s)
                            && budget > 0
                        {
                            budget -= 1;
                            let v = vreg_of(e);
                            // Greatest fixpoint of "R holds it at the end"
                            // over the blocks reachable backward from the
                            // predecessors through pass-through blocks.
                            let mut val: crate::FxHashMap<usize, bool> = crate::FxHashMap::default();
                            let mut work: Vec<usize> = preds.iter().map(|p| p.index()).collect();
                            let mut through = vec![];
                            let mut ok = true;
                            while let Some(x) = work.pop() {
                                if val.contains_key(&x) {
                                    continue;
                                }
                                if val.len() >= REGION {
                                    ok = false;
                                    break;
                                }
                                match local(x, r, s, v) {
                                    Some(g) => {
                                        val.insert(x, g);
                                    }
                                    None => {
                                        let xp = self.block_preds(BlockIndex::new(x));
                                        let entry = BlockIndex::new(x) == self.entry || xp.is_empty();
                                        val.insert(x, !entry);
                                        if !entry {
                                            through.push(x);
                                            work.extend(xp.iter().map(|p| p.index()));
                                        }
                                    }
                                }
                            }
                            if ok {
                                loop {
                                    let mut changed = false;
                                    for &x in &through {
                                        if val[&x]
                                            && self
                                                .block_preds(BlockIndex::new(x))
                                                .iter()
                                                .any(|p| !val[&p.index()])
                                        {
                                            val.insert(x, false);
                                            changed = true;
                                        }
                                    }
                                    if !changed {
                                        break;
                                    }
                                }
                                let have: Vec<bool> = preds.iter().map(|p| val[&p.index()]).collect();
                                let movable = have.iter().any(|&h| h)
                                    && preds.iter().zip(&have).all(|(p, &h)| {
                                        h || {
                                            let pr = self.block_ranges.get(p.index());
                                            let t = pr.end - 1;
                                            self.block_succs(*p).len() == 1
                                                && self.insts[t].is_term() == MachTerminator::Branch
                                                && !ops(t).any(|(_, a)| a.as_reg() == Some(r))
                                        }
                                    });
                                if movable {
                                    dead.insert(e);
                                    for (p, &h) in preds.iter().zip(&have) {
                                        if !h {
                                            let t = self.block_ranges.get(p.index()).end - 1;
                                            added.push((
                                                ProgPoint::before(InsnIndex::new(t)),
                                                Edit::Move { from, to },
                                                v,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(r) = from.as_reg() {
                            touched.add(r);
                        }
                        if let Some(r) = to.as_reg() {
                            touched.add(r);
                        }
                        if let Some(s) = to.as_stack() {
                            wslots.insert(s);
                        }
                    }
                    It::I(i) => {
                        touched.union_from(self.inst_clobbers(InsnIndex::new(i)));
                        for (op, a) in ops(i) {
                            if let Some(r) = a.as_reg() {
                                touched.add(r);
                            }
                            if op.kind() == OperandKind::Def
                                && let Some(s) = a.as_stack()
                            {
                                wslots.insert(s);
                            }
                        }
                    }
                }
            }
        }
        if dead.is_empty() {
            return None;
        }
        if *DEBUG.get_or_init(|| std::env::var_os("PLIRON_RELOADPRE_DEBUG").is_some()) {
            eprintln!("reload_pre: moved {} reloads, {} inserted", dead.len(), added.len());
        }
        let has_v = !ra.edit_vregs.is_empty();
        let mut all: Vec<(ProgPoint, Edit, Option<VReg>)> = ra
            .edits
            .iter()
            .enumerate()
            .filter(|(e, _)| !dead.contains(e))
            .map(|(e, (p, ed))| (*p, ed.clone(), vreg_of(e)))
            .collect();
        all.extend(added);
        // Stable: an inserted reload lands after the edits already at the
        // predecessor's end (its edge moves).
        all.sort_by_key(|x| x.0);
        let mut out = ra.clone();
        out.edits = all.iter().map(|(p, ed, _)| (*p, ed.clone())).collect();
        out.edit_vregs = if has_v { all.iter().map(|x| x.2).collect() } else { vec![] };
        Some(out)
    }

    /// PLIRON (`PLIRON_PGO_FREQ=1`, opt-in): the profile count of every
    /// block, for `placement::with_counts`; empty when the knob is off or
    /// the function carries no counts.
    ///
    /// The knob is a bit set: 1 = block placement, 2 = the register
    /// allocator's spill weights (`which` is the caller's bit).
    fn pliron_prof_counts(&self, which: u8) -> Vec<Option<u64>> {
        static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        // Default 1 (placement) when a profile is in use, like the rest of
        // the profile bundle (`pliron_cfg::pgo_knob`).
        let bits = *ON.get_or_init(|| {
            std::env::var("PLIRON_PGO_FREQ").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
                (std::env::var_os("PLIRON_PGO_USE").is_some()
                    && std::env::var("PLIRON_PGO_BUNDLE").as_deref() != Ok("0")) as u8
            })
        });
        if bits & which == 0 {
            return Vec::new();
        }
        let v: Vec<Option<u64>> =
            (0..self.num_blocks()).map(|b| self.block_order.prof_count(BlockIndex::new(b))).collect();
        // `PLIRON_PGO_FREQ_STATS=1`: coverage, one line per function.
        static STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *STATS.get_or_init(|| std::env::var_os("PLIRON_PGO_FREQ_STATS").is_some()) {
            let nb = self.num_blocks();
            let have = v.iter().filter(|c| c.is_some_and(|c| c != u64::MAX)).count();
            let (mut br, mut meas) = (0, 0);
            for b in 0..nb {
                let ss = self.block_succs(BlockIndex::new(b));
                if ss.len() > 1 {
                    br += 1;
                    if ss.iter().all(|s| {
                        let mut t = s.index();
                        for _ in 0..4 {
                            if t < nb && v[t].is_some() {
                                return true;
                            }
                            let ts = if t < nb { self.block_succs(BlockIndex::new(t)) } else { &[] };
                            if ts.len() != 1 {
                                return false;
                            }
                            t = ts[0].index();
                        }
                        false
                    }) {
                        meas += 1;
                    }
                }
            }
            std::eprintln!("pgofreq: blocks {nb} counted {have} branches {br} measured {meas}");
        }
        if v.iter().any(|c| c.is_some_and(|c| c != u64::MAX)) { v } else { Vec::new() }
    }

    /// PLIRON: fill `block_freq` (see the field) before regalloc when
    /// `PLIRON_RA2_FREQ` is nonzero/unset: the same graph, cold marks and
    /// branch hints the emission-time placement uses.
    pub fn compute_block_freq(&mut self) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Unset = on (regalloc2's register-file-dependent default);
        // `PLIRON_RA2_FREQ=0` turns it off.
        if !*ON.get_or_init(|| std::env::var("PLIRON_RA2_FREQ").map_or(true, |v| v != "0")) {
            return;
        }
        let nb = self.num_blocks();
        let succs: Vec<Vec<usize>> = (0..nb)
            .map(|b| {
                self.block_succs(BlockIndex::new(b))
                    .iter()
                    .map(|s| s.index())
                    .filter(|&s| s < nb)
                    .collect()
            })
            .collect();
        let cold: Vec<bool> = (0..nb).map(|b| self.block_order.is_cold(BlockIndex::new(b))).collect();
        let unlikely: Vec<Vec<bool>> = (0..nb)
            .map(|b| (0..succs[b].len()).map(|k| self.block_order.is_unlikely_succ(BlockIndex::new(b), k)).collect())
            .collect();
        let eq_unlikely: Vec<Vec<bool>> = (0..nb)
            .map(|b| (0..succs[b].len()).map(|k| self.block_order.is_eq_unlikely_succ(BlockIndex::new(b), k)).collect())
            .collect();
        let counts = self.pliron_prof_counts(2);
        if let Some(freq) = super::placement::with_eq_unlikely(eq_unlikely, || {
            super::placement::with_counts(counts, || {
                super::placement::frequencies(self.entry.index(), &succs, &cold, &unlikely)
            })
        }) {
            self.block_freq = freq.into_iter().map(|f| f as f32).collect();
        }
    }

    /// PLIRON (`PLIRON_A64_HALFCLOB`, default on since 2026-11-20, `=0` off): the platform ABI preserves
    /// the low 64 bits of aarch64's `v8`-`v15` across a call, but regalloc2
    /// has no partial registers, so every call clobbers all vector
    /// registers and every `f32`/`f64` live across a call is spilled (LLVM
    /// keeps them in `d8`-`d15`). When the function has no vreg wider than
    /// 64 bits in the float class, nothing it could keep there loses an
    /// upper half: take `v8`-`v15` out of the plain calls' clobber sets
    /// before allocation. regalloc2, its checker and the emission-time
    /// liveness read these sets; the prologue saves the registers the
    /// allocation used (as `d` registers). `try_call`s count as calls: the
    /// unwinder restores `d8`-`d15` from CFI. The interprocedural summary (`pliron_written_regs`)
    /// adds the registers back, so a caller holding a 128-bit value never
    /// believes this function preserves all of them.
    pub fn pliron_strip_half_clobbers(&mut self) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("PLIRON_A64_HALFCLOB").as_deref() != Ok("0")) {
            return;
        }
        let half = I::pliron_call_half_clobbered();
        if half == PRegSet::default() || self.clobbers.is_empty() {
            return;
        }
        let Some(strip) = self.pliron_calls_without_wide_live() else { return };
        let mut any = false;
        for iix in strip {
            if let Some(set) = self.clobbers.get_mut(&iix) {
                let mut s = *set;
                for r in half {
                    s.remove(r);
                }
                if s != *set {
                    *set = s;
                    any = true;
                }
            }
        }
        self.pliron_half_stripped = any;
    }

    /// PLIRON (`PLIRON_A64_HALFCLOB`): the calls (`CallType::Regular`, plain
    /// or `try_call`) across which no vreg wider than 64 bits in the float
    /// class is live.
    /// Liveness of the wide vregs only (bitsets; usually a handful), by
    /// backward dataflow over the blocks; `None` past the budgets (then
    /// nothing is stripped).
    fn pliron_calls_without_wide_live(&self) -> Option<Vec<InsnIndex>> {
        use regalloc2::Function as _;
        const MAX_WIDE: usize = 256;
        const MAX_ROUNDS: usize = 64;
        let n = self.vreg_types.len();
        let mut bit = vec![u32::MAX; n];
        let mut nw = 0usize;
        for (v, t) in self.vreg_types.iter().enumerate() {
            if (t.is_vector() || t.is_float()) && t.bits() > 64 {
                bit[v] = nw as u32;
                nw += 1;
            }
        }
        // Plain calls and `try_call`s (terminators): on the unwind edge the
        // unwinder restores `d8`-`d15` from each frame's CFI (Cranelift
        // describes their saves as DWARF registers 72-79), exactly as it
        // restores `x19`-`x28`, which the exceptional clobber sets already
        // leave out.
        let calls = |i: InsnIndex| {
            self.insts[i.index()].call_type() == CallType::Regular && self.clobbers.contains_key(&i)
        };
        let nb = self.num_blocks();
        if nw == 0 {
            return Some((0..self.insts.len()).map(InsnIndex::new).filter(|&i| calls(i)).collect());
        }
        if nw > MAX_WIDE {
            return None;
        }
        let words = (nw + 63) / 64;
        let wbit = |v: usize| if v < n && bit[v] != u32::MAX { Some(bit[v] as usize) } else { None };
        // Backward transfer of one block from `live` (its live-out) to its
        // live-in; with `on_call`, report each plain call's live-after set.
        let transfer = |b: usize, live: &mut Vec<u64>, on_call: &mut dyn FnMut(InsnIndex, &[u64])| {
            let block = BlockIndex::new(b);
            let insns: Vec<InsnIndex> = self.block_insns(block).iter().collect();
            for &i in insns.iter().rev() {
                if calls(i) {
                    on_call(i, live);
                }
                let ops = self.inst_operands(i);
                for op in ops {
                    if op.kind() == regalloc2::OperandKind::Def {
                        if let Some(k) = wbit(op.vreg().vreg()) {
                            live[k / 64] &= !(1u64 << (k % 64));
                        }
                    }
                }
                for op in ops {
                    if op.kind() == regalloc2::OperandKind::Use {
                        if let Some(k) = wbit(op.vreg().vreg()) {
                            live[k / 64] |= 1u64 << (k % 64);
                        }
                    }
                }
                if self.is_branch(i) {
                    for s in 0..self.block_succs(block).len() {
                        for a in self.branch_blockparams(block, i, s) {
                            if let Some(k) = wbit(a.vreg()) {
                                live[k / 64] |= 1u64 << (k % 64);
                            }
                        }
                    }
                }
            }
            for p in self.block_params(block) {
                if let Some(k) = wbit(p.vreg()) {
                    live[k / 64] &= !(1u64 << (k % 64));
                }
            }
        };
        let mut live_in = vec![vec![0u64; words]; nb];
        let mut changed = true;
        let mut rounds = 0;
        while changed {
            changed = false;
            rounds += 1;
            if rounds > MAX_ROUNDS {
                return None;
            }
            for b in (0..nb).rev() {
                let mut live = vec![0u64; words];
                for &s in self.block_succs(BlockIndex::new(b)) {
                    for w in 0..words {
                        live[w] |= live_in[s.index()][w];
                    }
                }
                transfer(b, &mut live, &mut |_, _| {});
                if live != live_in[b] {
                    live_in[b] = live;
                    changed = true;
                }
            }
        }
        let mut out = Vec::new();
        for b in 0..nb {
            let mut live = vec![0u64; words];
            for &s in self.block_succs(BlockIndex::new(b)) {
                for w in 0..words {
                    live[w] |= live_in[s.index()][w];
                }
            }
            transfer(b, &mut live, &mut |i, l| {
                if l.iter().all(|&w| w == 0) {
                    out.push(i);
                }
            });
        }
        Some(out)
    }

    /// PLIRON: fill `remat_vregs` (see the field) before regalloc, and
    /// pick up shrink-wrapping's split block.
    pub fn compute_remat_vregs(&mut self) {
        self.no_merge_block = PLIRON_SPLIT_BLOCK
            .with(|c| c.get())
            .and_then(|b| self.block_order.lowered_index_for_block(b));
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Default on as mode 7 (`rematw_mode`); `PLIRON_RA2_REMATW=0` off.
        if !*ON.get_or_init(|| std::env::var("PLIRON_RA2_REMATW").as_deref() != Ok("0"))
            || std::env::var("PLIRON_REMAT").as_deref() == Ok("0")
        {
            return;
        }
        // Spill-weight remat: `rematerialize_cheap` by default (LLVM
        // `isTriviallyReMaterializable`, Go constants-only, GCC LRA no
        // memory). `PLIRON_RA2_REMATW_CHEAP=0` restores every
        // `rematerialize` form (incl. LoadExtName*). Symbol loads stay
        // rematerializable on reload either way via `edit_vregs`.
        static CHEAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let cheap = *CHEAP.get_or_init(|| {
            std::env::var("PLIRON_RA2_REMATW_CHEAP").as_deref() != Ok("0")
        });
        let probe = Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int)));
        let mut defs = vec![0u8; self.vreg_types.len()];
        let mut remat = vec![false; self.vreg_types.len()];
        for (i, inst) in self.insts.iter().enumerate() {
            let ops = &self.operands[self.operand_ranges.get(i)];
            let r = if cheap {
                inst.rematerialize_cheap()
            } else {
                inst.rematerialize(probe).is_some()
            };
            for op in ops {
                if op.kind() == regalloc2::OperandKind::Def {
                    let v = op.vreg().vreg();
                    if v < defs.len() {
                        defs[v] = defs[v].saturating_add(1);
                        remat[v] = r && ops.len() == 1;
                    }
                }
            }
        }
        for (v, r) in remat.iter_mut().enumerate() {
            *r &= defs[v] == 1;
        }
        self.remat_vregs = remat;
    }

    /// New empty VCode.
    fn new(
        sigs: SigSet,
        abi: Callee<I::ABIMachineSpec>,
        emit_info: I::Info,
        block_order: BlockLoweringOrder,
        constants: VCodeConstants,
        log2_min_function_alignment: u8,
    ) -> Self {
        let n_blocks = block_order.lowered_order().len();
        VCode {
            sigs,
            vreg_types: vec![],
            remat_vregs: vec![],
            block_freq: vec![],
            no_merge_block: None,
            insts: Vec::with_capacity(10 * n_blocks),
            user_stack_maps: FxHashMap::default(),
            debug_tags: FxHashMap::default(),
            debug_tag_pool: vec![],
            operands: Vec::with_capacity(30 * n_blocks),
            operand_ranges: Ranges::with_capacity(10 * n_blocks),
            clobbers: FxHashMap::default(),
            pliron_half_stripped: false,
            srclocs: Vec::with_capacity(10 * n_blocks),
            entry: BlockIndex::new(0),
            block_ranges: Ranges::with_capacity(n_blocks),
            block_succ_range: Ranges::with_capacity(n_blocks),
            block_succs: Vec::with_capacity(n_blocks),
            block_pred_range: Ranges::default(),
            block_preds: Vec::new(),
            block_params_range: Ranges::with_capacity(n_blocks),
            block_params: Vec::with_capacity(5 * n_blocks),
            branch_block_args: Vec::with_capacity(10 * n_blocks),
            branch_block_arg_range: Ranges::with_capacity(2 * n_blocks),
            branch_block_arg_succ_range: Ranges::with_capacity(n_blocks),
            block_order,
            abi,
            emit_info,
            constants,
            debug_value_labels: vec![],
            log2_min_function_alignment,
            keep_tail_trap: false,
        }
    }

    /// Get the number of blocks. Block indices will be in the range `0 ..
    /// (self.num_blocks() - 1)`.
    pub fn num_blocks(&self) -> usize {
        self.block_ranges.len()
    }

    /// PLIRON: blocks that only the normal-return edge of a noreturn
    /// `try_call` reaches (`MachInst::noreturn_continuation`: its lone
    /// `NORETURN_CALL` trap is emitted inline or elided, so the call never
    /// branches there) — the continuation block itself, or the split-edge
    /// block in front of it. `None` when the function has no such edge.
    /// One forward walk from the entry over the other edges.
    fn noreturn_dead_blocks(&self) -> Option<Vec<bool>> {
        let n = self.num_blocks();
        let dead_succ = |b: usize| -> Option<BlockIndex> {
            let r = self.block_ranges.get(b);
            if r.end == r.start {
                return None;
            }
            let l = self.insts[r.end - 1].noreturn_continuation()?;
            let mut hit = None;
            for &s in &self.block_succs[self.block_succ_range.get(b)] {
                if MachLabel::from_block(s) == l {
                    if hit.is_some() {
                        return None;
                    }
                    hit = Some(s);
                }
            }
            hit
        };
        let dead: Vec<Option<BlockIndex>> = (0..n).map(dead_succ).collect();
        if dead.iter().all(|d| d.is_none()) {
            return None;
        }
        let mut live = vec![false; n];
        let mut stack = vec![self.entry];
        live[self.entry.index()] = true;
        while let Some(b) = stack.pop() {
            for &s in &self.block_succs[self.block_succ_range.get(b.index())] {
                if Some(s) != dead[b.index()] && !live[s.index()] {
                    live[s.index()] = true;
                    stack.push(s);
                }
            }
        }
        Some(live.into_iter().map(|l| !l).collect())
    }

    /// The number of lowered instructions.
    pub fn num_insts(&self) -> usize {
        self.insts.len()
    }

    fn compute_clobbers_and_function_calls(
        &self,
        regalloc: &regalloc2::Output,
    ) -> (Vec<Writable<RealReg>>, FunctionCalls) {
        let mut clobbered = PRegSet::default();
        let mut function_calls = FunctionCalls::None;

        // All moves are included in clobbers.
        for (_, Edit::Move { to, .. }) in &regalloc.edits {
            if let Some(preg) = to.as_reg() {
                clobbered.add(preg);
            }
        }

        for (i, range) in self.operand_ranges.iter() {
            let operands = &self.operands[range.clone()];
            let allocs = &regalloc.allocs[range];
            for (operand, alloc) in operands.iter().zip(allocs.iter()) {
                if operand.kind() == OperandKind::Def {
                    if let Some(preg) = alloc.as_reg() {
                        clobbered.add(preg);
                    }
                }
            }

            function_calls.update(self.insts[i].call_type());

            // Also add explicitly-clobbered registers.
            //
            // Skip merging this instruction's clobber list if not
            // "included in clobbers" as per the MachInst. (Some
            // backends use this to implement ABI specifics; e.g.,
            // excluding calls of the same ABI as the current function
            // from clobbers, because by definition everything
            // clobbered by the call can be clobbered by this function
            // without saving as well.
            //
            // This is important for a particular optimization: when
            // some registers are "half-clobbered", e.g. vector/float
            // registers on aarch64, we want them to be seen as
            // clobbered by regalloc so it avoids carrying values
            // across calls in these registers but not seen as
            // clobbered by prologue generation here (because the
            // actual half-clobber implied by the clobber list fits
            // within the clobbers that we allow without
            // clobber-saves).
            if self.insts[i].is_included_in_clobbers() {
                if let Some(&inst_clobbered) = self.clobbers.get(&InsnIndex::new(i)) {
                    clobbered.union_from(inst_clobbered);
                }
            }
        }

        let clobbered_regs = clobbered
            .into_iter()
            .map(|preg| Writable::from_reg(RealReg::from(preg)))
            .collect();

        (clobbered_regs, function_calls)
    }

    /// PLIRON: FASTCC (see `machinst/abi.rs`) — every register this
    /// function's machine code may write before it *returns*, from the
    /// regalloc result: move destinations, def allocations, and each
    /// instruction's clobber set. Unlike
    /// `compute_clobbers_and_function_calls` this includes the clobbers of
    /// same-ABI calls (no `is_included_in_clobbers` filter), which is what
    /// makes the set transitive over callees. Registers the emitter writes
    /// without telling regalloc (scratch registers, the link register,
    /// prologue/epilogue temporaries) are not here: the backend that
    /// consumes the set adds them back at the call site.
    ///
    /// Only blocks from which a `ret` is reachable count
    /// (`PLIRON_FASTCC_NORET=0` counts every block): what a path that ends
    /// in a trap, a noreturn call (panic) or an endless loop writes is
    /// never seen by a caller that resumes after its `call`. A caller that
    /// resumes at a landing pad used a `try_call`, which never takes a
    /// reduced set. Without this a single bounds-check panic gives a leaf
    /// the whole ABI clobber set.
    ///
    /// `None` when the function contains a tail call whose callee's set is
    /// not known — the tail callee runs in this function's place; a
    /// known set (a direct `return_call` to a function compiled earlier)
    /// is part of this function's own.
    fn pliron_written_regs(&self, regalloc: &regalloc2::Output) -> Option<PRegSet> {
        static NORET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let noret = *NORET.get_or_init(|| std::env::var("PLIRON_FASTCC_NORET").as_deref() != Ok("0"));
        let nb = self.num_blocks();
        // Blocks that can reach a return, by a backward walk from the
        // returning blocks.
        let mut returns = vec![!noret; nb];
        let mut insn_block = vec![0u32; self.insts.len()];
        let mut work: Vec<usize> = Vec::new();
        let mut tail_written = PRegSet::default();
        for b in 0..nb {
            let r = self.block_ranges.get(b);
            for i in r.start..r.end {
                insn_block[i] = b as u32;
                // A tail call runs its callee in this function's place: the
                // callee's writes are this function's, so it counts when
                // they are known (`pliron_tail_clobbers`) and the block
                // returns like a `ret` block.
                if self.insts[i].call_type() == CallType::TailCall {
                    match self.insts[i].pliron_tail_clobbers() {
                        Some(set) => tail_written.union_from(set),
                        None => return None,
                    }
                }
                match self.insts[i].is_term() {
                    MachTerminator::Ret | MachTerminator::RetCall => {
                        if !returns[b] {
                            returns[b] = true;
                        }
                        work.push(b);
                    }
                    _ => {}
                }
            }
        }
        if noret {
            let mut seen = vec![false; nb];
            while let Some(b) = work.pop() {
                if std::mem::replace(&mut seen[b], true) {
                    continue;
                }
                returns[b] = true;
                for p in &self.block_preds[self.block_pred_range.get(b)] {
                    if !seen[p.index()] {
                        work.push(p.index());
                    }
                }
            }
        }
        let mut written = tail_written;
        for (pp, Edit::Move { to, .. }) in &regalloc.edits {
            if let Some(preg) = to.as_reg()
                && returns[insn_block[pp.inst().index()] as usize]
            {
                written.add(preg);
            }
        }
        for (i, range) in self.operand_ranges.iter() {
            if !returns[insn_block[i] as usize] {
                continue;
            }
            let operands = &self.operands[range.clone()];
            let allocs = &regalloc.allocs[range];
            for (operand, alloc) in operands.iter().zip(allocs.iter()) {
                if operand.kind() == OperandKind::Def {
                    if let Some(preg) = alloc.as_reg() {
                        written.add(preg);
                    }
                    // A fixed def names its register even if the
                    // allocation were ever reported differently.
                    if let OperandConstraint::FixedReg(preg) = operand.constraint() {
                        written.add(preg);
                    }
                }
            }
            if let Some(&inst_clobbered) = self.clobbers.get(&InsnIndex::new(i)) {
                written.union_from(inst_clobbered);
                // `PLIRON_A64_HALFCLOB` took these out for this function's
                // own allocation; its callees still clobber their upper
                // halves, which a caller with a wide value must assume.
                if self.pliron_half_stripped {
                    written.union_from(I::pliron_call_half_clobbered());
                }
            }
        }
        Some(written)
    }

    /// Emit the instructions to a `MachBuffer`, containing fixed-up
    /// code and external reloc/trap/etc. records ready for use. Takes
    /// the regalloc results as well.
    ///
    /// Returns the machine code itself, and optionally metadata
    /// and/or a disassembly, as an `EmitResult`. The `VCode` itself
    /// is consumed by the emission process.
    pub fn emit(
        mut self,
        regalloc: &regalloc2::Output,
        want_disasm: bool,
        flags: &settings::Flags,
        ctrl_plane: &mut ControlPlane,
    ) -> CodegenResult<EmitResult>
    where
        I: VCodeInst,
    {
        let _tt = timing::vcode_emit();
        let pre_out;
        let regalloc = match self.post_alloc(regalloc) {
            Some(o) => {
                pre_out = o;
                &pre_out
            }
            None => regalloc,
        };
        // PLIRON XZRFOLD: scan zero-def chains against the final edit
        // list, then rewrite the foldable edit sources to the zero
        // register's allocation (a clone, like reload_cse's). `zskip`
        // drops the dead materializations at emission; `zuses` rewrites
        // stream-store data operands inside `apply_allocs`.
        let (zskip, zuses, zedits) = self.xzr_fold_scan(regalloc);
        let zreg = I::pliron_zero_reg();
        let pre_out_xzr;
        let regalloc = if !zedits.is_empty() {
            let mut out = regalloc.clone();
            if let Some(zr) = zreg {
                let zalloc = Allocation::reg(zr);
                for (ei, (_, ed)) in out.edits.iter_mut().enumerate() {
                    if zedits.contains(&(ei as u32)) {
                        let Edit::Move { from, .. } = ed;
                        *from = zalloc;
                    }
                }
            }
            pre_out_xzr = out;
            &pre_out_xzr
        } else {
            regalloc
        };
        let mut buffer = MachBuffer::new();
        // PLIRON: `pliron_cost_begin` — (block start, static frequency) of
        // every emitted block, for a frequency-weighted size of the code.
        let want_cost = PLIRON_COST_WANT.with(|c| c.get());
        let mut cost_starts: Vec<(CodeOffset, f64, u32)> = vec![];
        // PLIRON (`PLIRON_COST_NOPAD`, default on, `=0` off): during
        // `want_cost` scratch compiles (`ivsr::pick`), force `phase = 0` and
        // skip `LOOPALIGN`/`ALIGN64`/`PADJUMP`/`ALIGNFT`/`skip_jmp` pads and
        // jump covers completely so `pliron_cost_take()` cannot leak
        // `PLIRON_PLACE_PHASE` or earlier byte offsets (previously
        // `PADJUMP=2` and `ALIGNFT=2` emitted jump covers before updating
        // `pad_cum`, and `LOOPALIGN=16` had a residual offset leak; see
        // `docs/history/2026-12-20-exec-without-attrs-determinism.md`).
        let cost_nopad = want_cost && cost_nopad_on();
        let pad_cum: u32 = 0;
        // PLIRON: `PLIRON_PLACE_PHASE` (measurement aid, 0 = off).
        let phase = if cost_nopad { 0 } else { super::pliron_place_phase() };
        buffer.set_pliron_phase(phase);
        buffer.set_log2_min_function_alignment(self.log2_min_function_alignment);
        let mut bb_starts: Vec<Option<CodeOffset>> = vec![];

        // The first M MachLabels are reserved for block indices.
        buffer.reserve_labels_for_blocks(self.num_blocks());

        // Register all allocated constants with the `MachBuffer` to ensure that
        // any references to the constants during instructions can be handled
        // correctly.
        buffer.register_constants(&self.constants);

        // Construct the final order we emit code in: cold blocks at the end.
        let mut final_order: SmallVec<[BlockIndex; 16]> = smallvec![];
        let mut cold_blocks: SmallVec<[BlockIndex; 16]> = smallvec![];
        for block in 0..self.num_blocks() {
            let block = BlockIndex::new(block);
            if self.block_order.is_cold(block) {
                cold_blocks.push(block);
            } else {
                final_order.push(block);
            }
        }
        // Count edits per block ahead of time; this is needed for
        // lookahead island emission. (We could derive it per-block
        // with binary search in the edit list, but it's more
        // efficient to do it in one pass here.)
        let mut ra_edits_per_block: SmallVec<[u32; 64]> = smallvec![];
        let mut edit_idx = 0;
        for block in 0..self.num_blocks() {
            let end_inst = InsnIndex::new(self.block_ranges.get(block).end);
            let start_edit_idx = edit_idx;
            while edit_idx < regalloc.edits.len() && regalloc.edits[edit_idx].0.inst() < end_inst {
                edit_idx += 1;
            }
            let end_edit_idx = edit_idx;
            ra_edits_per_block.push((end_edit_idx - start_edit_idx) as u32);
        }

        // PLIRON: chain-based placement of the hot blocks with static
        // branch probabilities (`machinst/placement.rs`, on by default,
        // `PLIRON_PLACE=0` restores the lowering order); cold blocks stay
        // at the end in their original order.
        static PLACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Blocks that start a placed loop chain: aligned like loop heads
        // (a rotated loop's chain starts at a body block, not the header).
        let mut chain_heads: Option<Vec<bool>> = None;
        if *PLACE.get_or_init(|| std::env::var("PLIRON_PLACE").as_deref() != Ok("0")) {
            let nb = self.num_blocks();
            let succs: Vec<Vec<usize>> = (0..nb)
                .map(|b| {
                    self.block_succs(BlockIndex::new(b))
                        .iter()
                        .map(|s| s.index())
                        .filter(|&s| s < nb)
                        .collect()
                })
                .collect();
            let cold: Vec<bool> = (0..nb).map(|b| self.block_order.is_cold(BlockIndex::new(b))).collect();
            // A block that is only an unconditional jump, with no regalloc
            // edits, emits nothing: `MachBuffer` aliases its label to the
            // target, so it is free wherever it lands.
            let empty: Vec<bool> = (0..nb)
                .map(|b| {
                    let r = self.block_ranges.get(b);
                    r.len() == 1
                        && ra_edits_per_block[b] == 0
                        && succs[b].len() == 1
                        && self.insts[r.start].is_term() == MachTerminator::Branch
                })
                .collect();
            let unlikely: Vec<Vec<bool>> = (0..nb)
                .map(|b| (0..succs[b].len()).map(|k| self.block_order.is_unlikely_succ(BlockIndex::new(b), k)).collect())
                .collect();
            let eq_unlikely: Vec<Vec<bool>> = (0..nb)
                .map(|b| (0..succs[b].len()).map(|k| self.block_order.is_eq_unlikely_succ(BlockIndex::new(b), k)).collect())
                .collect();
            let counts = self.pliron_prof_counts(1);
            if let Some((order, heads)) = super::placement::with_eq_unlikely(eq_unlikely, || {
                super::placement::with_counts(counts, || {
                    super::placement::place(self.entry.index(), &succs, &cold, &empty, &unlikely)
                })
            }) {
                if order.len() == final_order.len() {
                    final_order = order.into_iter().map(BlockIndex::new).collect();
                    chain_heads = Some(heads);
                }
            }
        }
        final_order.extend(cold_blocks.clone());

        // `PLIRON_LAYOUT_STATS=1`: score this order against the profile
        // (always the measured counts, whatever `PLIRON_PGO_FREQ` says):
        // one `layout:` line per profiled function with its entry count
        // and the expected taken jumps, taken branches and block
        // executions. Summed over a build they say how good a placement
        // is without a timing run (`harness/layout_score.py`).
        static LSTATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *LSTATS.get_or_init(|| {
            std::env::var_os("PLIRON_LAYOUT_STATS").is_some() || std::env::var_os("PLIRON_REMARKS").is_some()
        })
            && let Some(ec) = self.block_order.prof_count(self.entry).filter(|&c| c > 0 && c != u64::MAX)
        {
            let nb = self.num_blocks();
            let succs: Vec<Vec<usize>> = (0..nb)
                .map(|b| self.block_succs(BlockIndex::new(b)).iter().map(|s| s.index()).filter(|&s| s < nb).collect())
                .collect();
            let cold: Vec<bool> = (0..nb).map(|b| self.block_order.is_cold(BlockIndex::new(b))).collect();
            let empty: Vec<bool> = (0..nb)
                .map(|b| {
                    let r = self.block_ranges.get(b);
                    r.len() == 1
                        && ra_edits_per_block[b] == 0
                        && succs[b].len() == 1
                        && self.insts[r.start].is_term() == MachTerminator::Branch
                })
                .collect();
            let unlikely: Vec<Vec<bool>> = (0..nb)
                .map(|b| (0..succs[b].len()).map(|k| self.block_order.is_unlikely_succ(BlockIndex::new(b), k)).collect())
                .collect();
            let eq_unlikely: Vec<Vec<bool>> = (0..nb)
                .map(|b| (0..succs[b].len()).map(|k| self.block_order.is_eq_unlikely_succ(BlockIndex::new(b), k)).collect())
                .collect();
            let counts: Vec<Option<u64>> =
                (0..nb).map(|b| self.block_order.prof_count(BlockIndex::new(b))).collect();
            let order: Vec<usize> = final_order.iter().map(|b| b.index()).collect();
            if let Some((j, br, bl, fl, bj, bb)) = super::placement::with_eq_unlikely(eq_unlikely, || {
                super::placement::with_counts(counts, || {
                    super::placement::score(self.entry.index(), &succs, &cold, &unlikely, &empty, &order)
                })
            }) {
                let e = ec as f64;
                super::abi::PLIRON_LAST_LAYOUT
                    .with(|c| c.set(Some([e, j * e, br * e, bl * e, fl * e, bj * e, bb * e])));
                if std::env::var_os("PLIRON_LAYOUT_STATS").is_some() {
                    std::eprintln!(
                    "layout: entries {ec} jumps {:.0} branches {:.0} blocks {:.0} floor {:.0} backjumps {:.0} backbranches {:.0}",
                    j * e, br * e, bl * e, fl * e, bj * e, bb * e
                );
                }
            }
        }

        // PLIRON: mark blocks that are targets of backward edges in the
        // final emission order — loop headers — so their first instruction
        // can be 16-byte aligned below (the back-edge jumps to the block's
        // label, which binds after the padding, so the padding costs a few
        // NOPs only on the fallthrough entry). `PLIRON_ALIGN=0` disables.
        static ALIGN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let align_loops =
            *ALIGN.get_or_init(|| std::env::var("PLIRON_ALIGN").map_or(true, |v| v != "0"));
        // PLIRON (`PLIRON_ALIGNFT`): `=1` drops the raised alignment for a
        // head whose fallthrough entry is hot; `=2` keeps it and covers
        // the pad with a jump to the head. Default 1 since 2026-12-26
        // (`docs/history/2026-12-26-ripgrep-sub-1x.md`: ripgrep -7.69M,
        // httparse -1.34M, image -0.96M, appbench-ext 5/5 lower insns and
        // cycles 1.052x -> 1.028x); `=0` disables. Read ahead of the loop
        // scan: the span table below is built when either mechanism is on.
        static ALIGNFT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        let alignft = *ALIGNFT.get_or_init(|| {
            std::env::var("PLIRON_ALIGNFT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1)
        });
        let mut loop_head = vec![false; self.num_blocks()];
        // Emission position of each loop head's last back-edge source.
        let mut loop_end = vec![0usize; self.num_blocks()];
        let mut order_of = vec![usize::MAX; self.num_blocks()];
        // PLIRON (`PLIRON_ALIGNFT`): emission positions covered by an
        // emitted backward edge — the span of a loop. The
        // conditional-fallthrough skip below uses it to tell a hot in-loop
        // fallthrough (the pad would be a per-trip cost) from a
        // once-per-loop-entry one (the pad is negligible there, so the
        // head keeps its alignment).
        let mut loop_span: Vec<i32> = vec![];
        if align_loops || alignft != 0 {
            for (i, &b) in final_order.iter().enumerate() {
                order_of[b.index()] = i;
            }
            let nhot = final_order.len() - cold_blocks.len();
            loop_span.resize(final_order.len() + 1, 0);
            for (pred, range) in self.block_succ_range.iter() {
                for succ in &self.block_succs[range] {
                    // Through critical-edge blocks: a back edge entered
                    // through one (succ names the edge block, which sits
                    // at its own emission position, usually outside the
                    // span it creates) still loops to the edge's real
                    // target — resolve to it for the span start.
                    let mut t = succ.index();
                    for _ in 0..8 {
                        if t >= self.num_blocks() {
                            break;
                        }
                        match self.block_order.lowered_order().get(t) {
                            Some(crate::machinst::blockorder::LoweredBlock::CriticalEdge {
                                ..
                            }) => {
                                let tr = self.block_succ_range.get(t);
                                let ts = &self.block_succs[tr];
                                if ts.len() == 1 {
                                    t = ts[0].index();
                                } else {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                    if t < self.num_blocks() {
                        let (so, po) = (order_of[t], order_of[pred]);
                        if so <= po && po < nhot {
                            loop_span[so] += 1;
                            loop_span[po + 1] -= 1;
                        }
                    }
                }
            }
            let mut run = 0i32;
            for v in loop_span.iter_mut() {
                run += *v;
                *v = run;
            }
        }
        // PLIRON (`PLIRON_ALIGN_JMPFT=1`, opt-in): the fallthrough skip
        // below also takes a layout predecessor that only jumps into the
        // head (an in-loop latch placed right before it). Padding the head
        // turns that fallthrough into a taken `b` on every trip: a
        // `chars().filter(is_alphabetic)` loop whose count block sits
        // ahead of the header paid two taken branches a letter (LLVM aligns
        // the loop's first block in layout, not its header). `=1` leaves
        // the loop unaligned; `=2` aligns that predecessor instead, the
        // loop's first block in layout, as LLVM does.
        static ALIGN_JMPFT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        let jmpft_mode = *ALIGN_JMPFT.get_or_init(|| {
            std::env::var("PLIRON_ALIGN_JMPFT").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
        });
        let align_jmpft = jmpft_mode != 0;
        if align_loops {
            for (pred, range) in self.block_succ_range.iter() {
                for succ in &self.block_succs[range] {
                    let s = succ.index();
                    // PLIRON: under placement, a head whose layout
                    // predecessor branches conditionally into it is not
                    // padded when that fallthrough is hot — the pad would
                    // run once per loop trip (regex `follow_epsilons`,
                    // +24% on the function). The skip is hotness-aware:
                    // when the predecessor sits outside every loop span
                    // the fallthrough runs once per loop entry, the pad
                    // is negligible, and the head keeps its alignment
                    // (x86-64 `spin()`'s remainder loop was left at
                    // 0x...7 by the unconditional skip — the x64
                    // jump-cover of `PLIRON_ALIGNFT=2` needs fixed-size
                    // instructions, so this skip is the only protection
                    // x64 has, and it must not reach cold entries).
                    let cond_fallthrough = chain_heads.is_some()
                        && order_of[s] > 0
                        && loop_span[order_of[s] - 1] > 0
                        && {
                        let p = final_order[order_of[s] - 1];
                        let pr = self.block_succ_range.get(p.index());
                        let ps = &self.block_succs[pr];
                        // Through empty jump-only blocks (label-aliased):
                        // a critical edge to the head goes via one.
                        let reaches = |t: BlockIndex| -> bool {
                            let mut t = t;
                            for _ in 0..8 {
                                if t.index() == s {
                                    return true;
                                }
                                let r = self.block_ranges.get(t.index());
                                let tr = self.block_succ_range.get(t.index());
                                let ts = &self.block_succs[tr];
                                if r.len() == 1 && ts.len() == 1 && ra_edits_per_block[t.index()] == 0 {
                                    t = ts[0];
                                } else {
                                    return false;
                                }
                            }
                            false
                        };
                        (ps.len() >= 2 || (align_jmpft && ps.len() == 1))
                            && ps.iter().any(|&t| reaches(t))
                    };
                    let is_head = s < self.num_blocks()
                        && order_of[s] <= order_of[pred]
                        && (self.block_order.is_back_edge_target(BlockIndex::new(s))
                            || chain_heads.as_ref().is_some_and(|h| h[s]));
                    if is_head && !cond_fallthrough {
                        loop_head[s] = true;
                        loop_end[s] = loop_end[s].max(order_of[pred]);
                    } else if is_head && jmpft_mode == 2 {
                        // The skipped head's layout predecessor is the
                        // loop's first block: align it (only when the
                        // skip came from a jump-only predecessor).
                        let p = final_order[order_of[s] - 1];
                        let ps = &self.block_succs[self.block_succ_range.get(p.index())];
                        if ps.len() == 1 && (order_of[s] - 1) <= order_of[pred] {
                            loop_head[p.index()] = true;
                            loop_end[p.index()] = loop_end[p.index()].max(order_of[pred]);
                        }
                    }
                }
            }
        }

        // PLIRON (`PLIRON_ALIGNFT`, read above): the pad that aligns a
        // head is executed by the edge that *falls into* it; a source
        // inside such a span runs that edge once per enclosing-loop
        // trip, not once per loop entry, so the pad is a per-trip cost
        // there. `loop_span` stays empty when both `PLIRON_ALIGN` and
        // `PLIRON_ALIGNFT` are off; every consumer below is then off too.

        // Compute/save info we need for the prologue: clobbers and
        // number of spillslots.
        //
        // We clone `abi` here because we will mutate it as we
        // generate the prologue and set other info, but we can't
        // mutate `VCode`. The info it usually carries prior to
        // setting clobbers is fairly minimal so this should be
        // relatively cheap.
        let ti = std::time::Instant::now();
        let (clobbers, function_calls) = self.compute_clobbers_and_function_calls(regalloc);
        // PLIRON: FASTCC — record what this function may write.
        if crate::machinst::pliron_fastcc_recording() {
            crate::machinst::pliron_fastcc_record(self.pliron_written_regs(regalloc));
        }
        self.abi.compute_frame_layout(
            &self.sigs,
            regalloc.num_spillslots,
            clobbers,
            function_calls,
        )?;
        let t_frame = ti.elapsed();

        // Emit blocks.
        let mut cur_srcloc = None;
        let mut last_offset = None;
        let mut inst_offsets = vec![];
        let mut state = I::State::new(&self.abi, core::mem::take(ctrl_plane));

        let mut disasm = String::new();
        // Inst indices replaced by a zero-size nop via pair fusion;
        // `applied` tracks insts whose regalloc results were already
        // written back by lookahead.
        // PLIRON: vreg -> its defining inst, for single-def insts that can
        // be re-executed at a reload (`MachInst::rematerialize`): constants
        // and symbol addresses. A spilled one is rematerialized where
        // regalloc2 would load it (cheaper on the address/dep chain than a
        // load, and it frees the hoisting decisions from spill risk).
        // `PLIRON_REMAT=0` disables.
        static REMAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let remat_def: Option<crate::FxHashMap<usize, usize>> =
            if *REMAT.get_or_init(|| std::env::var("PLIRON_REMAT").as_deref() != Ok("0"))
                && !regalloc.edit_vregs.is_empty()
            {
                let mut m = crate::FxHashMap::default();
                let probe = Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int)));
                for (i, inst) in self.insts.iter().enumerate() {
                    if inst.rematerialize(probe).is_none() {
                        continue;
                    }
                    let ops = &self.operands[self.operand_ranges.get(i)];
                    if let [op] = ops
                        && op.kind() == regalloc2::OperandKind::Def
                    {
                        m.insert(op.vreg().vreg(), i);
                    }
                }
                Some(m)
            } else {
                None
            };
        // PLIRON: spill slots whose every read is a rematerialized reload:
        // stores into them are dead (`PLIRON_REMAT_STORE=0` keeps them).
        // A slot can be shared by several vregs (a spillset), so the test
        // is per slot: any plain reload or instruction operand in the slot
        // keeps all its stores. Debug value labels may name spill slots.
        static REMAT_STORE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let dead_slots: crate::FxHashSet<usize> = match &remat_def {
            Some(m)
                if self.debug_value_labels.is_empty()
                    && *REMAT_STORE
                        .get_or_init(|| std::env::var("PLIRON_REMAT_STORE").as_deref() != Ok("0")) =>
            {
                let mut written = crate::FxHashSet::default();
                let mut read = crate::FxHashSet::default();
                let probe = Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int)));
                for (ei, (_, Edit::Move { from, to })) in regalloc.edits.iter().enumerate() {
                    if let Some(sl) = to.as_stack() {
                        written.insert(sl.index());
                    }
                    if let Some(sl) = from.as_stack() {
                        let remat = to.is_reg()
                            && regalloc
                                .edit_vregs
                                .get(ei)
                                .copied()
                                .flatten()
                                .and_then(|v| m.get(&v.vreg()))
                                .is_some_and(|&di| self.insts[di].rematerialize(probe).is_some());
                        if !remat {
                            read.insert(sl.index());
                        }
                    }
                }
                for i in 0..self.insts.len() {
                    for a in regalloc.inst_allocs(InsnIndex::new(i)) {
                        if let Some(sl) = a.as_stack() {
                            read.insert(sl.index());
                        }
                    }
                }
                written.difference(&read).copied().collect()
            }
            _ => Default::default(),
        };
        let mut squashed = vec![false; self.insts.len()];
        // PLIRON XZRFOLD: dead zero materializations ride the same
        // skip path as pair-fusion victims — squashing keeps the
        // inst-level peepholes from matching them as producers.
        for (i, z) in zskip.iter().enumerate() {
            squashed[i] = *z;
        }
        let mut applied = vec![false; self.insts.len()];

        if !self.debug_value_labels.is_empty() {
            inst_offsets.resize(self.insts.len(), NO_INST_OFFSET);
        }

        let is_forward_edge_cfi_enabled = self.abi.is_forward_edge_cfi_enabled();
        let mut bb_padding = match flags.bb_padding_log2_minus_one() {
            0 => Vec::new(),
            n => vec![0; 1 << (n - 1)],
        };
        let mut total_bb_padding = 0;

        // PLIRON: hoisted out of the per-block loop — a fresh
        // `insts.len()`-sized table per block is quadratic
        // (block_count × inst_count memset) on functions with many
        // blocks. Entries for a block's insts are repopulated by the
        // eager `apply_allocs` pass below before any hazard check
        // reads them, so cross-block leftovers are unreachable.
        let mut preg_ops: Vec<(SmallVec<[Reg; 4]>, SmallVec<[Reg; 4]>)> =
            vec![(smallvec![], smallvec![]); self.insts.len()];

        // PLIRON (`PLIRON_EDITPAIR=0` off, default on): fuse two
        // consecutive same-direction spill/reload edits to adjacent slots
        // into `ldp`/`stp`. Spill traffic is emitted as `Edit::Move`s,
        // which the inst-level pair fusion below never sees.
        static EDITPAIR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let editpair =
            *EDITPAIR.get_or_init(|| std::env::var("PLIRON_EDITPAIR").as_deref() != Ok("0"));
        let mut ep_mem = 0usize;
        let mut ep_next = 0usize;
        let mut ep_dir = 0usize;
        let mut ep_fused = 0usize;
        let mut ep_r2r = 0usize;

        // PLIRON (`PLIRON_MCP=0` off, default on): post-alloc copy
        // propagation — a reg-reg move whose destination provably already
        // holds its source's value class is dead (the `mov x5,x2;
        // mov x2,x5` residue parallel-move resolution leaves). `vclass`
        // maps preg index to a value-class id; movs propagate the class,
        // every other def freshens it, calls and block boundaries clear
        // the map. LLVM's MachineCopyPropagation does the same sweep.
        static MCP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let mcp = *MCP.get_or_init(|| std::env::var("PLIRON_MCP").as_deref() != Ok("0"));
        // PLIRON: only allocatable Int-class pregs participate. Float-class
        // movs have mixed widths (`fmov d` zeroes the upper half, `fmov v`
        // copies 128 bits) so a single class cannot represent equality for
        // both; non-allocatable regs (sp, fp, lr, xzr, pinned) take writes
        // that never appear as operand defs (writeback amodes in the
        // prologue/epilogue), which would leave stale classes.
        let mcp_allocset = if mcp {
            Some(PRegSet::from(self.abi.machine_env(self.num_insts())))
        } else {
            None
        };
        let mcp_key = |r: Reg| -> Option<Reg> {
            let preg = r.to_real_reg()?;
            (preg.class() == RegClass::Int
                && mcp_allocset.as_ref().unwrap().contains(preg.into()))
            .then_some(r)
        };
        let mut vclass: FxHashMap<Reg, u32> = FxHashMap::default();
        let mut next_class = 1u32;
        let mut mcp_dead = 0usize;
        // PLIRON (`PLIRON_CLIF_UNDEF=1`, opt-in): track real regs and spill
        // slots currently holding an uninitialized pseudo-def
        // (`GprUninitializedValue`/`XmmUninitializedValue`), and skip any
        // `Edit::Move` whose source is uninitialized (0 bytes emitted).
        static UNINIT_ELIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let uninit_elide = *UNINIT_ELIDE
            .get_or_init(|| std::env::var("PLIRON_CLIF_UNDEF").as_deref() == Ok("1"));
        // PLIRON (`PLIRON_X64_ZERO_REUSE=0` off, default on): track real Int
        // GPRs and Float XMMs known to hold 0 within a basic block (plus whether
        // RFLAGS currently holds the xor-zero flag state `ZF=1,CF=OF=SF=0,
        // PF=1`). Elide redundant `xor r, r` / `pxor xmm, xmm` (including
        // regalloc2 rematerializations and `alt_zero` rewrites) when the
        // destination is already known zero (and, for `xor`, flags are
        // already in the zero state).
        static ZERO_REUSE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let zero_reuse = *ZERO_REUSE
            .get_or_init(|| std::env::var("PLIRON_X64_ZERO_REUSE").as_deref() != Ok("0"));
        let zbit = |p: PReg| -> Option<u16> {
            let e = p.hw_enc();
            (e < 16).then(|| 1u16 << e)
        };
        let zclear_reg = |p: PReg, zg: &mut u16, zx: &mut u16| {
            if let Some(b) = zbit(p) {
                match p.class() {
                    RegClass::Int => *zg &= !b,
                    RegClass::Float => *zx &= !b,
                    _ => {}
                }
            }
        };
        // PLIRON (`PLIRON_MCPBB=0` off, default on): per-block exit
        // states seed a block's entry facts from already-emitted preds.
        // Dropping a move requires the fact to hold on every entry
        // edge, so the seed is the intersection of all preds' exit
        // states; a pred emitted later (a backedge, or a block ordered
        // after its successor) contributes nothing and empties the seed.
        static MCPBB: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let mcpbb = *MCPBB.get_or_init(|| std::env::var("PLIRON_MCPBB").as_deref() != Ok("0"));
        // PLIRON FLAGDUP (`PLIRON_FLAGDUP=0` off, default on): elide a
        // compare/test that recomputes an identical, still-live flag
        // state — the same `flag_kind()` Cmp key emitted earlier in the
        // block, only flag-preserving (`Neutral`) insts intervening, and
        // no rewrite of the compare's operand pregs. `flag_state` holds
        // `(key, operand pregs)`; every inst funnelling through
        // `do_emit` (stream insts, RA edits, island jumps, block
        // markers) keeps it in sync, and defs invalidate it via
        // `preg_ops` (stream insts) or the edit destination (moves,
        // reloads, remats). Terminators, calls, block boundaries and
        // anything `flag_kind` does not model conservatively drop it.
        static FLAGDUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let flagdup =
            *FLAGDUP.get_or_init(|| std::env::var("PLIRON_FLAGDUP").as_deref() != Ok("0"));
        // PLIRON FLAGDUP_BISECT (`PLIRON_FLAGDUP_BISECT=N`): allow only
        // the first N elisions process-wide — a miscompile bisector.
        static FLAGDUP_BISECT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let flagdup_bisect = *FLAGDUP_BISECT.get_or_init(|| {
            std::env::var("PLIRON_FLAGDUP_BISECT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(u64::MAX)
        });
        static FLAGDUP_COUNT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        // PLIRON FLAGDUP_FORMS (`PLIRON_FLAGDUP_FORMS=rc,rt,ic,it`):
        // which compare forms may dedup — reg-reg cmp / reg-reg test /
        // reg-imm cmp / reg-imm test. Debug aid; default all.
        static FLAGDUP_FORMS: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let flagdup_forms = *FLAGDUP_FORMS.get_or_init(|| {
            std::env::var("PLIRON_FLAGDUP_FORMS").map_or(0xf, |v| {
                v.split(',').fold(0u8, |m, s| {
                    m | match s.trim() {
                        "rc" => 0x1,
                        "rt" => 0x2,
                        "ic" => 0x4,
                        "it" => 0x8,
                        _ => 0,
                    }
                })
            })
        });
        // PLIRON FLAGDUP_FN (`PLIRON_FLAGDUP_FN=<substr>`): restrict
        // elision to functions whose name contains the substring
        // (`!<substr>` inverts). Miscompile bisect aid.
        static FLAGDUP_FN: std::sync::OnceLock<Option<(bool, String)>> =
            std::sync::OnceLock::new();
        let flagdup_fn = FLAGDUP_FN.get_or_init(|| {
            std::env::var("PLIRON_FLAGDUP_FN").ok().map(|v| {
                if let Some(rest) = v.strip_prefix('!') {
                    (false, alloc::string::String::from(rest))
                } else {
                    (true, v)
                }
            })
        });
        let flagdup_fn_ok = flagdup_fn.as_ref().map_or(true, |(allow, pat)| {
            let m = crate::PLIRON_FN_NAME.with(|s| s.borrow().contains(pat.as_str()));
            m == *allow
        });
        // PLIRON FLAGDUP_LOCAL (`PLIRON_FLAGDUP_LOCAL=N`): allow only the
        // first N elisions within THIS function — deterministic per
        // function (unlike the process-wide counter), so
        // `FLAGDUP_FN=<f> FLAGDUP_LOCAL=N` bisects a bad elision inside
        // a single function.
        static FLAGDUP_LOCAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let flagdup_local = *FLAGDUP_LOCAL.get_or_init(|| {
            std::env::var("PLIRON_FLAGDUP_LOCAL")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(u64::MAX)
        });
        let flagdup_local_n = std::cell::Cell::new(0u64);
        // PLIRON (`PLIRON_X64_ALU_ZF_FLAGS`, default on since 2026-12-26,
        // `=0` off): track partial-flag equivalence (`SetsPartialCmp`, e.g. x64
        // `add`/`sub` setting ZF/SF/PF identically to `test r, r`) and keep
        // intervening `lea`s from shrinking to flag-clobbering `add` when a
        // matching `test` ahead can be elided safely for its flag consumers.
        let alu_zf_flags = std::env::var("PLIRON_X64_ALU_ZF_FLAGS").as_deref() != Ok("0");
        // PLIRON (`PLIRON_X64_CAS_FLAGS`, default on, `=0` off): track `rax` expected value
        // into `lock cmpxchg` and elide a redundant following `cmp`/`test` when
        // every reachable consumer reads only `ZF`.
        let cas_flags = std::env::var("PLIRON_X64_CAS_FLAGS").as_deref() != Ok("0");
        let cas_acc = std::cell::Cell::new(None::<(PReg, CasAccVal)>);
        let flag_state = std::cell::Cell::new(None::<(u64, PReg, PReg, u8)>);
        // PLIRON FLAGX (`PLIRON_FLAGX=1` opt-in): propagate the tracked
        // compare — plus the flag bits a conditional predecessor's edge
        // proves — across a single-predecessor block boundary, and
        // elide `cmov`-class insts whose condition the bits decide.
        // `flag_known` = `(mask, vals)` known EFLAGS bits; `inst_entry`
        // = flag state going into each emitted inst (the terminator's
        // entry = the block's exit state); `term_br` = the last emitted
        // inst's `flag_branch()`; `exit_flags` snapshots both keyed by
        // block — a single-pred successor inherits its pred's exit
        // state no matter where the pred emitted in the layout.
        // Read directly (not OnceLock) so tests can toggle it between
        // compiles in one process.
        let flagx = std::env::var("PLIRON_FLAGX").as_deref() == Ok("1");
        let flag_known = std::cell::Cell::new((0u8, 0u8));
        let inst_entry = std::cell::Cell::new(None::<(u64, PReg, PReg)>);
        let term_br = std::cell::Cell::new(None::<FlagBranch>);
        let mut exit_flags =
            vec![None::<(Option<(u64, PReg, PReg)>, Option<FlagBranch>)>; self.num_blocks()];
        let mut fx_prev: Option<BlockIndex> = None;
        // PLIRON TAILDUP (`PLIRON_TAILDUP=N`, default 0 = off): post-RA
        // tail duplication at emit time, like LLVM's `TailDuplicator`.
        // When an emitted block ends `b T` and T is a small
        // jump-terminated block (at most N insts before its `b`, no
        // calls/traps/safepoints/params), the `b T` is replaced by a
        // replay of T's own instruction/edit stream, so the path runs
        // T's insts then T's `b head` — one taken branch instead of
        // two. T's own copy still emits for its other preds; N counts
        // the insts before the terminator (`=1` takes the default 3,
        // covering the `ldr xA; ldr xB; ldr xC; b head` restart/relay
        // blocks; `=N` sets it directly).
        let taildup = match pliron_mode("PLIRON_TAILDUP", 1) {
            1 => 3,
            n => n,
        };
        // PLIRON TAILDUP_BUDGET: total insts duplicated into one
        // function, so a pathological body (a giant generated fn where
        // every block ends `b T`) cannot grow without bound — worst
        // observed was ~38 sites ≈ 150 insts on protobuf; 96 keeps
        // nearly all of that and caps growth at ~384B. `0` = off.
        let td_budget = match pliron_mode("PLIRON_TAILDUP_BUDGET", 96) {
            0 => usize::MAX,
            n => usize::from(n),
        };
        let mut order_pos = vec![usize::MAX; self.num_blocks()];
        for (i, &b) in final_order.iter().enumerate() {
            order_pos[b.index()] = i;
        }
        let mut out_class: Vec<Option<FxHashMap<Reg, u32>>> =
            std::iter::repeat_with(|| None).take(self.num_blocks()).collect();
        let mut prev_block: Option<BlockIndex> = None;
        // Blocks an `EDGEMERGE`/`BJALIAS` canonical copy answers for:
        // their labels alias to the canon, so their preds' edges enter
        // the canon and must join its entry-fact intersection.
        let mut canon_dups: Vec<SmallVec<[BlockIndex; 4]>> =
            std::iter::repeat_with(SmallVec::new)
                .take(self.num_blocks())
                .collect();

        static EPROF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let eprof = *EPROF.get_or_init(|| std::env::var_os("PLIRON_EPROF").is_some());
        let t_inst = std::cell::Cell::new(std::time::Duration::ZERO);
        let t_island = std::cell::Cell::new(std::time::Duration::ZERO);
        let mut t_allocs = std::time::Duration::ZERO;
        let mut t_loop = std::time::Duration::ZERO;
        let mut t_items = std::time::Duration::ZERO;
        let mut t_apply = std::time::Duration::ZERO;
        let mut t_fuse = std::time::Duration::ZERO;
        let n_islands = std::cell::Cell::new(0u32);

        // PLIRON: `PLIRON_JT_NARROW` (default on; `=0` off) lets the ISA defer
        // jump tables to the end of the buffer (narrow entries,
        // `MachDeferredJumpTable`). The deferred table and the dispatch's base
        // address must stay in pc-relative range, so give the buffer, per
        // block in emission order, a sound upper bound on everything still to
        // come: every inst and regalloc edit at its worst-case size plus a
        // veneer, a constant re-emission and an island jump-around; epilogues;
        // one 4-byte table entry per CFG edge; alignment padding.
        static JT_NARROW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let jt_narrow = *JT_NARROW
            .get_or_init(|| std::env::var("PLIRON_JT_NARROW").as_deref() != Ok("0"));
        let jt_suffix: Vec<u64> = if jt_narrow {
            let per_inst = u64::from(I::worst_case_size())
                + u64::from(I::LabelUse::worst_case_veneer_size())
                + 52;
            let epi = self.abi.gen_epilogue().len() as u64 * u64::from(I::worst_case_size());
            let prologue = self.abi.gen_prologue().len() as u64 * per_inst;
            let mut suffix = vec![0u64; final_order.len() + 1];
            for (oi, &b) in final_order.iter().enumerate().rev() {
                let range = self.block_ranges.get(b.index());
                let mut bytes = (range.len() as u64 + u64::from(ra_edits_per_block[b.index()]))
                    * per_inst
                    + 4 * (self.block_succs(b).len() as u64 + 2)
                    + 16
                    + u64::from(I::LabelUse::ALIGN)
                    + bb_padding.len() as u64;
                for i in range.clone() {
                    if matches!(
                        self.insts[i].is_term(),
                        MachTerminator::Ret | MachTerminator::RetCall
                    ) {
                        bytes += epi;
                    }
                }
                if b == self.entry {
                    bytes += prologue;
                }
                // PLIRON TAILDUP: a spliced body can add up to N+1 insts
                // at this block's tail — keep the bound sound.
                if taildup > 0 {
                    bytes += (u64::from(taildup) + 1) * per_inst;
                }
                suffix[oi] = suffix[oi + 1] + bytes;
            }
            let consts: u64 = self
                .constants
                .iter()
                .map(|(_, d)| d.as_slice().len() as u64 + u64::from(d.alignment()))
                .sum();
            // Tables deferred by *earlier* blocks are written ahead of this
            // block's at the end, so every block's distance to its table
            // includes all of them: count every edge's entry everywhere.
            let tables: u64 = (0..self.num_blocks())
                .map(|b| 4 * (self.block_succs(BlockIndex::new(b)).len() as u64 + 2))
                .sum();
            for s in &mut suffix {
                *s += consts + tables + 64;
            }
            suffix
        } else {
            Vec::new()
        };

        // PLIRON: see `noreturn_dead_blocks`. A dead block emits nothing
        // (only its label is bound) unless it is the last block, so the
        // function still ends in code.
        let noret_dead = if flags.machine_code_cfg_info() {
            None
        } else {
            self.noreturn_dead_blocks()
        };

        // PLIRON: edge-block tail merging (`PLIRON_EDGEMERGE=1`). A block
        // that is only regalloc edits (moves, spills, reloads) and an
        // operand-less jump — typically a split critical edge — emits
        // exactly the same code as any other such block with the same
        // edits and the same successor. Keep the first one in emission
        // order and alias the others' labels to it, so their predecessors
        // branch there (MachBuffer then folds `b.c L; b dup; L:` into
        // `b.!c canon`). rustc's drop/unwind fan-in produces long runs of
        // identical `ldr x8, [sp, #a]; ldr x27, [sp, #b]; b merge` edges.
        // A dropped block's jump keeps NO_INST_OFFSET, like a cold-block
        // inst, so value-label ranges skip it and `-g` changes no code.
        // `machine_code_cfg_info` needs every block's start, so it is off
        // there.
        // `=1` keeps a dup that its predecessor falls into, or that falls
        // into its own successor, unless it is cold: merging it would put
        // that path on an extra taken branch. `=2` merges every dup.
        static EDGEMERGE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let edgemerge = *EDGEMERGE.get_or_init(|| pliron_mode("PLIRON_EDGEMERGE", 3));
        let mut merged = vec![false; self.num_blocks()];
        // PLIRON: shrink-wrapping's save block, chosen before any block is
        // merged away: the save block emits the callee saves, so it must
        // neither be skipped (an edge-merge dup, a bare forwarder, an
        // edgehoisted edge block, a `noret_dead` block) nor be the copy
        // other blocks alias to (their paths would run the saves without
        // the matching epilogue). Before this, a save block that was a
        // bare forwarder after regalloc lost its saves while the
        // epilogue still restored x19-x24 (`PLIRON_SHRINKWRAP=1` crashed
        // regex in `IntervalSet::canonicalize`).
        let shrink3 = self
            .pliron_shrink_wrap(regalloc, &final_order)
            .filter(|(sb, _, _)| !noret_dead.as_ref().is_some_and(|d| d[sb.index()]));
        let (shrink, sw_frame) = match shrink3 {
            Some((sb, full, fr)) => (Some((sb, full)), fr),
            None => (None, None),
        };
        let sw_block = shrink.as_ref().map(|(sb, _)| *sb);
        static EDGEMERGE_INST: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let edgemerge_inst = *EDGEMERGE_INST
            .get_or_init(|| pliron_mode("PLIRON_EDGEMERGE_INST", 2));
        // `PLIRON_EDGEMERGE=3`: like 2 (merge every duplicate) except for
        // blocks inside a loop, approximated as the emission-order interval
        // from a back-edge target to its source: a merged dup there would put
        // an extra taken branch on a path that can run every iteration.
        // `PLIRON_EDGEMERGE_INST=2` uses the same loop filter.
        let need_in_loop = edgemerge == 3 || (edgemerge > 0 && edgemerge_inst == 2);
        let mut in_loop = vec![false; if need_in_loop { final_order.len() } else { 0 }];
        if need_in_loop {
            let mut order_of = vec![usize::MAX; self.num_blocks()];
            for (i, &b) in final_order.iter().enumerate() {
                order_of[b.index()] = i;
            }
            let mut diff = vec![0i32; final_order.len() + 1];
            for (pred, range) in self.block_succ_range.iter() {
                for succ in &self.block_succs[range] {
                    let sidx = succ.index();
                    if sidx < self.num_blocks()
                        && order_of[sidx] <= order_of[pred]
                        && self.block_order.is_back_edge_target(BlockIndex::new(sidx))
                    {
                        diff[order_of[sidx]] += 1;
                        diff[order_of[pred] + 1] -= 1;
                    }
                }
            }
            let mut run = 0;
            for (i, d) in diff.iter().take(final_order.len()).enumerate() {
                run += d;
                in_loop[i] = run > 0;
            }
        }
        if edgemerge > 0 && !flags.machine_code_cfg_info() {
            let mut canon: FxHashMap<EdgeKey, BlockIndex> = FxHashMap::default();
            // The last block kept for emission.
            let mut prev: Option<BlockIndex> = None;
            for (oi, &block) in final_order.iter().enumerate() {
                // A `noret_dead` block emits nothing, so it must be neither
                // a copy that others alias to nor a dropped dup.
                let dead = noret_dead.as_ref().is_some_and(|d| d[block.index()])
                    || sw_block == Some(block);
                let dup = (!dead)
                    .then(|| {
                        self.edge_merge_key(
                            regalloc,
                            block,
                            &loop_head,
                            &ra_edits_per_block,
                            edgemerge_inst > 0,
                            remat_def.as_ref(),
                        )
                    })
                    .flatten()
                    .and_then(|(key, used_inst)| {
                        let c = match canon.entry(key) {
                            Entry::Occupied(e) => *e.get(),
                            Entry::Vacant(e) => {
                                e.insert(block);
                                return None;
                            }
                        };
                        Some((c, used_inst))
                    })
                    .filter(|&(_, used_inst)| {
                        let no_fallthrough = !prev
                            .is_some_and(|p| self.block_preds(block).contains(&p))
                            && final_order.get(oi + 1) != self.block_succs(block).first();
                        if used_inst && edgemerge_inst == 2 {
                            !in_loop[oi] && no_fallthrough
                        } else {
                            edgemerge == 2
                                || (edgemerge == 3 && !in_loop[oi])
                                || edgemerge > 3
                                || self.block_order.is_cold(block)
                                || no_fallthrough
                        }
                    })
                    .map(|(c, _)| c);
                if let Some(c) = dup {
                    merged[block.index()] = true;
                    canon_dups[c.index()].push(block);
                    buffer.alias_label(MachLabel::from_block(block), MachLabel::from_block(c));
                } else if !dead && (ra_edits_per_block[block.index()] != 0
                    || self.block_ranges.get(block.index()).len() != 1
                    || self.block_succs(block).len() != 1
                    || self.insts[self.block_ranges.get(block.index()).start].is_term()
                        != MachTerminator::Branch)
                {
                    // A bare jump with no edits emits nothing (MachBuffer
                    // aliases its label to the target), so it is not
                    // anyone's layout predecessor: a brif's empty split edge
                    // sits between the brif and its other, non-empty one.
                    prev = Some(block);
                }
            }
        }

        // PLIRON: `PLIRON_BJALIAS` — alias the labels of bare-jump blocks
        // (a single operandless `b label` with no regalloc edits) to the
        // jump's target eagerly, before emission, and skip their code
        // entirely. MachBuffer otherwise establishes that alias lazily,
        // only once the block's `b` reaches the buffer tail — but by then
        // forward branches to the block have left the purgatory window,
        // so a `b` to a bare-jump block whose true target lands on the
        // next instruction survives as a dead `b .+4` (~600 of these in
        // the html-rewriter benchmark, vs ~30 with LLVM). With the alias
        // in place up front, every branch to the block resolves to the
        // real target while it can still fold at the tail. Chains of
        // bare jumps resolve to the final non-bare successor; jumps that
        // form a cycle (`b .`, `b x; ...; b y; y: b x`) keep their code.
        static BJALIAS: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        if !flags.machine_code_cfg_info()
            && *BJALIAS.get_or_init(|| pliron_mode("PLIRON_BJALIAS", 1)) > 0
        {
            const UNRESOLVED: u32 = u32::MAX;
            const CYCLE: u32 = u32::MAX - 1;
            let nb = self.num_blocks();
            let bare: Vec<bool> = (0..nb)
                .map(|b| {
                    let r = self.block_ranges.get(b);
                    r.len() == 1
                        && ra_edits_per_block[b] == 0
                        && self.insts[r.start].is_term() == MachTerminator::Branch
                        && self.block_succs(BlockIndex::new(b)).len() == 1
                        && regalloc.inst_allocs(InsnIndex::new(r.start)).is_empty()
                        // PLIRON: the save block is never jumped over.
                        && sw_block != Some(BlockIndex::new(b))
                })
                .collect();
            // resolve[b]: for a bare-jump block, the final non-bare
            // successor's index; CYCLE for blocks on or reaching a cycle.
            let mut resolve: Vec<u32> = (0..nb as u32).collect();
            for (b, bare_b) in bare.iter().enumerate() {
                if *bare_b {
                    resolve[b] = UNRESOLVED;
                }
            }
            let mut path: Vec<u32> = Vec::new();
            let mut onpath: Vec<bool> = vec![false; nb];
            for b in 0..nb {
                if !bare[b] || resolve[b] != UNRESOLVED {
                    continue;
                }
                let mut t = b;
                let result = loop {
                    if resolve[t] != UNRESOLVED {
                        break resolve[t];
                    }
                    if onpath[t] {
                        break CYCLE;
                    }
                    onpath[t] = true;
                    path.push(t as u32);
                    let next = self.block_succs(BlockIndex::new(t))[0].index();
                    if next >= nb {
                        // A non-block jump target (e.g. a trap/veneer
                        // pseudo-succ): keep this block's code.
                        break CYCLE;
                    }
                    t = next;
                };
                for &p in &path {
                    resolve[p as usize] = result;
                    onpath[p as usize] = false;
                }
                path.clear();
            }
            for &block in &final_order {
                let bi = block.index();
                if !bare[bi]
                    || merged[bi]
                    || block == self.entry
                    || sw_block == Some(block)
                    || noret_dead.as_ref().is_some_and(|d| d[bi])
                {
                    continue;
                }
                let t = resolve[bi] as usize;
                if t < nb {
                    merged[bi] = true;
                    canon_dups[t].push(block);
                    buffer.alias_label(
                        MachLabel::from_block(block),
                        MachLabel::from_block(BlockIndex::new(t)),
                    );
                }
            }
        }

        // PLIRON TAILDUP: collect the duplicable bodies (see the knob
        // above). T qualifies when its own emission is not special —
        // the save block (its `gen_prologue_body` runs before its items,
        // outside the stream a copy replays), a `noret_dead` block (its
        // site emits nothing, so its stream is NOT what a `b T` runs),
        // the entry (prologue), an indirect-branch target (jump tables
        // name its label) — and it is `body*; term` with every body
        // inst plain: no nested terminator, call (return-address
        // metadata), trap (a duplicated trap site is a second record
        // for the same inst), safepoint (a stack map is consumed once),
        // args pseudo, or flag-setting compare (a `Cmp` copy would seed
        // T's own FLAGX entry state with post-body flags). The
        // terminator is an unconditional `b` or a two-target `b.cc`
        // whose CFG succs match its labels; the copy then carries the
        // edge itself. The stream must end with the terminator: a
        // trailing edit is an out-edge move that cannot be replayed
        // ahead of it. `merged`/`canon_dups` status is irrelevant: the
        // copy replays T's stream, which is exactly what reaching its
        // label runs (an EDGEMERGE canon's equal twin, a BJALIAS
        // bare-jump's final target).
        let td_items: Vec<Option<SmallVec<[InstOrEdit<'_>; 8]>>> = if taildup == 0
            || flags.machine_code_cfg_info()
        {
            Vec::new()
        } else {
            let mut v = Vec::with_capacity(self.num_blocks());
            for b in 0..self.num_blocks() {
                let t = BlockIndex::new(b);
                let r = self.block_ranges.get(b);
                let body_ok = r.len() >= 1
                    && r.len() <= usize::from(taildup) + 1
                    && !noret_dead.as_ref().is_some_and(|d| d[b])
                    && sw_block != Some(t)
                    && t != self.entry
                    && !self.block_order.is_indirect_branch_target(t);
                let ok = if body_ok {
                    (|| {
                        let last = r.end - 1;
                        let lasti = &self.insts[last];
                        if lasti.is_term() != MachTerminator::Branch {
                            return None;
                        }
                        // PLIRON TAILDUP: unconditional `b` targets only.
                        // A two-target `b.cc`'s not-taken edge is an
                        // implicit fallthrough (or an emit-appended
                        // `b nt` that is NOT in T's item stream) — it
                        // only works at T's original emission position;
                        // spliced into a pred it would land on whatever
                        // follows the pred in `final_order`.
                        let succs = self.block_succs(t);
                        let term_ok = lasti
                            .uncond_br_target()
                            .is_some_and(|tl| {
                                succs.len() == 1 && tl == MachLabel::from_block(succs[0])
                            });
                        if !term_ok {
                            return None;
                        }
                        for i in r.start..last {
                            let inst = &self.insts[i];
                            if inst.is_term() != MachTerminator::None
                                || inst.is_trap()
                                || inst.call_type() != CallType::None
                                || inst.trap_code().is_some()
                                || inst.is_safepoint()
                                || inst.is_args()
                                || matches!(inst.flag_kind(), FlagKind::Cmp { .. } | FlagKind::SetsCmp { .. })
                            {
                                return None;
                            }
                        }
                        let its: SmallVec<[InstOrEdit; 8]> =
                            regalloc.block_insts_and_edits(&self, t).collect();
                        match its.last() {
                            Some(&InstOrEdit::Inst(iix)) if iix.index() == last => Some(its),
                            _ => None,
                        }
                    })()
                } else {
                    None
                };
                v.push(ok);
            }
            v
        };
        let mut td_count = 0usize;
        let mut td_used = 0usize;
        let mut tdp = 0usize;
        let tda = td_items.iter().flatten().count();

        // PLIRON EMITCSE (default on, `PLIRON_EMITCSE=0` off): an emit-order
        // "which preg already mirrors which spill slot" scan over each
        // block's final `items` stream. The regalloc-level cleanup passes
        // (`reload_cse`, ra2's POSTOPT) see edits in CFG position — an
        // edge move lives "inside" its edge block — but emission reorders
        // them: EDGEHOIST splices a move+jump edge block's moves ahead of
        // the shared conditional, so on the emitted stream they run on
        // BOTH exits of the branch and the fallthrough successor's own
        // head reloads of the same slots into the same pregs are dead
        // (search_imp: `EH b902 e=b903` hoists `stack26->p2i` ahead of
        // the `je`; b904's head reloads stack26->p2i again). Track
        // `mirror[preg] = slot` as the emitted items dictate and suppress
        // a `slot -> preg` move whose preg already mirrors the slot (and
        // a `preg -> slot` store of already-identical content).
        //
        // Facts cross a block boundary only along a proven sole entry:
        // one CFG pred already emitted, no EDGEMERGE/BJALIAS alias
        // entries (`canon_dups`), no indirect-branch entries, not the
        // stack-switch save block, and not `poison_entry` — the set of
        // blocks that may gain an emitted in-edge the vcode CFG does not
        // list: an EDGEHOIST retarget destination (any eligible
        // edge-block's jump target; the frequency veto and bisects only
        // shrink this set) or a successor of a TAILDUP-eligible block (a
        // spliced copy replays its terminator's edge).
        static EMITCSE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let emitcse = *EMITCSE
            .get_or_init(|| std::env::var("PLIRON_EMITCSE").as_deref() != Ok("0"))
            && self.debug_value_labels.is_empty()
            && !self.multi_spillslot_named_by_last_slot();
        let mut out_mirror: Vec<Option<crate::FxHashMap<PReg, regalloc2::SpillSlot>>> =
            Vec::new();
        let mut poison_entry = vec![false; self.num_blocks()];
        if emitcse {
            out_mirror = std::iter::repeat_with(|| None)
                .take(self.num_blocks())
                .collect();
            let nb = self.num_blocks();
            for b in 0..nb {
                let r = self.block_ranges.get(b);
                if r.is_empty() {
                    continue;
                }
                let Some((t, f)) = self.insts[r.end - 1].cond_br_targets() else {
                    continue;
                };
                for l in [t, f] {
                    let e = l.index();
                    if e < nb
                        && self.block_ranges.get(e).len() == 1
                        && self.block_params(BlockIndex::new(e)).is_empty()
                        && let Some(hl) =
                            self.insts[self.block_ranges.get(e).start].uncond_br_target()
                        && hl.index() < nb
                    {
                        poison_entry[hl.index()] = true;
                    }
                }
            }
            for (b, td) in td_items.iter().enumerate() {
                if td.is_some() {
                    for s in self.block_succs(BlockIndex::new(b)) {
                        poison_entry[s.index()] = true;
                    }
                }
            }
        }

        // PLIRON: `PLIRON_EPIMERGE` emits the epilogue once per function and
        // every later `return` jumps to it, for epilogues of 3+ insts. `=1`
        // keeps a hot return's own copy unless the epilogue is 5+ insts
        // (a hot leaf like `fib`'s base case pays a taken branch); `=2`
        // merges every return, hosting the shared copy at the first merged
        // `return` in emission order; `=3` (opt-in) instead hosts it at the
        // hottest `return` by `block_freq` so the hottest exit falls
        // through and the colder ones pay the `b`; `=4`/`=5` (opt-in)
        // shrink the merge set: only a `return` cold by block-order mark
        // or by `block_freq` (<= 2% of the entry's) jumps to the shared
        // copy — a hot exit never pays a taken `b` — and `=5` (default)
        // still always merges epilogues of 5+ insts like `=1`.
        static EPIMERGE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let epimerge = *EPIMERGE.get_or_init(|| pliron_mode("PLIRON_EPIMERGE", 5));
        // PLIRON: `=3` host selection — the `Ret` block in `final_order`
        // with the highest `block_freq` that would take the shared
        // epilogue (not a frame-only return, a merged block or a
        // `noret_dead` one; `merged` only ever covers jump-terminated
        // edge blocks, but check anyway). Without frequency data
        // (`block_freq` empty) every block reads 0.0 and the first
        // `return` wins — the same host `=2` picks. Only `=3` uses it:
        // under `=4`/`=5` the hottest `return` need not be in the merge
        // set, so those modes host at the first merging `return`.
        let epi_site: Option<BlockIndex> = if epimerge == 3 {
            let mut site = None;
            let mut site_freq = f32::NEG_INFINITY;
            for &b in &final_order {
                let bi = b.index();
                if merged[bi]
                    || noret_dead.as_ref().is_some_and(|d| d[bi])
                    || shrink.as_ref().is_some_and(|(_, full)| !full[bi])
                {
                    continue;
                }
                let r = self.block_ranges.get(bi);
                if r.is_empty() || self.insts[r.end - 1].is_term() != MachTerminator::Ret {
                    continue;
                }
                let f = self.block_freq.get(bi).copied().unwrap_or(0.0);
                if f > site_freq {
                    site_freq = f;
                    site = Some(b);
                }
            }
            site
        } else {
            None
        };
        // `=3` pre-allocates the label: `return`s emitted before the host
        // block need it for their (forward) `b`. The label is bound at
        // the host below; if no `return` merges (epilogue < 2 insts)
        // nobody references it and it stays unbound, which is harmless.
        let mut epi_label: Option<MachLabel> = if epi_site.is_some() {
            Some(buffer.get_label())
        } else {
            None
        };

        // PLIRON: `PLIRON_EH_LOCAL=N` bounds applied edgehoists within
        // this function (deterministic bisect); `PLIRON_EH_FN=<substr>`
        // (`!` inverts) gates them by mangled name.
        static EH_LOCAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let eh_local_lim = *EH_LOCAL.get_or_init(|| {
            std::env::var("PLIRON_EH_LOCAL")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(u64::MAX)
        });
        let mut eh_local = 0u64;
        // PLIRON X64_RELOADFOLD: exact physical-register live-outs for
        // the original CFG. A fold may drop a reload only when the reloaded
        // preg is overwritten before every later read, or is not live-out
        // of its block at all. Regalloc locations are already fixed here,
        // so this is a backwards bitset dataflow over post-RA instruction
        // operands plus edge/copy edits. (`PRegSet` is four words, so the
        // per-transfer cost is constant.) Compute it without mutating the
        // instructions: the per-block emission path applies allocations
        // lazily below.
        let reloadfold_has_reload = regalloc.edits.iter().any(|(_, edit)| {
            matches!(edit, Edit::Move { from, to } if from.as_stack().is_some() && to.as_reg().is_some())
        });
        static RELOADFOLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let reloadfold_enabled = I::SUPPORTS_RELOADFOLD
            && reloadfold_has_reload
            && *RELOADFOLD
                .get_or_init(|| std::env::var("PLIRON_X64_RELOADFOLD").as_deref() != Ok("0"));
        let reloadfold_liveout: Option<Vec<regalloc2::PRegSet>> = if reloadfold_enabled {
            #[derive(Clone, Copy)]
            enum LiveEvent {
                Inst(usize),
                Edit {
                    from: Option<PReg>,
                    to: Option<PReg>,
                },
            }

            let mut inst_ops = vec![
                (regalloc2::PRegSet::empty(), regalloc2::PRegSet::empty());
                self.num_insts()
            ];
            for i in 0..self.num_insts() {
                let iix = InsnIndex::new(i);
                let (uses, defs) = &mut inst_ops[i];
                let mut allocs = regalloc.inst_allocs(iix).iter();
                self.insts[i].get_operands(
                    &mut |_reg: &mut Reg, _constraint: OperandConstraint, kind: OperandKind, _pos: OperandPos| {
                    let alloc = allocs
                        .next()
                        .expect("enough allocations for all operands");
                    if let Some(preg) = alloc.as_reg() {
                        match kind {
                            OperandKind::Use => uses.add(preg),
                            OperandKind::Def => defs.add(preg),
                        }
                    }
                });
                debug_assert!(allocs.next().is_none());
                for preg in self.clobbers.get(&iix).cloned().unwrap_or_default() {
                    defs.add(preg);
                }
            }

            let mut block_events: Vec<Vec<LiveEvent>> = Vec::with_capacity(self.num_blocks());
            let mut preds: Vec<SmallVec<[usize; 4]>> = (0..self.num_blocks())
                .map(|_| SmallVec::new())
                .collect();
            for b in 0..self.num_blocks() {
                let bi = BlockIndex::new(b);
                let mut events = Vec::new();
                for item in regalloc.block_insts_and_edits(&self, bi) {
                    match item {
                        InstOrEdit::Inst(iix) => events.push(LiveEvent::Inst(iix.index())),
                        InstOrEdit::Edit(Edit::Move { from, to }) => {
                            events.push(LiveEvent::Edit {
                                from: from.as_reg(),
                                to: to.as_reg(),
                            });
                        }
                    }
                }
                block_events.push(events);
                for succ in self.block_succs(bi) {
                    preds[succ.index()].push(b);
                }
            }

            let mut live_in = vec![regalloc2::PRegSet::empty(); self.num_blocks()];
            let mut live_out = vec![regalloc2::PRegSet::empty(); self.num_blocks()];
            let mut queued = vec![false; self.num_blocks()];
            // Emission order is already a good topological approximation;
            // reversing it visits successors before their predecessors for
            // this backwards analysis. Bound the worklist by a constant
            // number of total event visits: exact live-outs are only a
            // folding refinement, so a pathological CFG can safely fall
            // back to the overwrite-only proof rather than make emission
            // superlinear.
            let mut queue: std::collections::VecDeque<usize> = final_order
                .iter()
                .rev()
                .map(|b| b.index())
                .collect();
            for &b in &queue {
                queued[b] = true;
            }
            let event_cap = 8 * (self.num_blocks()
                + block_events.iter().map(Vec::len).sum::<usize>())
                + 16;
            let mut event_steps = 0usize;
            let mut converged = true;
            while let Some(b) = queue.pop_front() {
                event_steps += block_events[b].len() + 1;
                if event_steps > event_cap {
                    converged = false;
                    break;
                }
                queued[b] = false;
                let bi = BlockIndex::new(b);
                let mut out = regalloc2::PRegSet::empty();
                for succ in self.block_succs(bi) {
                    out.union_from(live_in[succ.index()]);
                }
                let mut live = out;
                for &event in block_events[b].iter().rev() {
                    match event {
                        LiveEvent::Inst(i) => {
                            let (uses, defs) = inst_ops[i];
                            for preg in defs {
                                live.remove(preg);
                            }
                            for preg in uses {
                                live.add(preg);
                            }
                        }
                        LiveEvent::Edit { from, to } => {
                            if let Some(preg) = to {
                                live.remove(preg);
                            }
                            if let Some(preg) = from {
                                live.add(preg);
                            }
                        }
                    }
                }
                if live != live_in[b] || out != live_out[b] {
                    live_in[b] = live;
                    live_out[b] = out;
                    for &pred in &preds[b] {
                        if !queued[pred] {
                            queued[pred] = true;
                            queue.push_back(pred);
                        }
                    }
                }
            }
            if converged { Some(live_out) } else { None }
        } else {
            None
        };

        // PLIRON POSTIDXNEG: function-global vreg use counts, built at
        // most once (not once per emitted block).
        let mut postidxneg_vuse: Option<FxHashMap<usize, u32>> = None;
        let t_loop0 = std::time::Instant::now();
        for (oi, &block) in final_order.iter().enumerate() {
            if merged[block.index()] {
                continue;
            }
            trace!("emitting block {:?}", block);
            // PLIRON diagnostics: with `PLIRON_PLACE_DEBUG` filtered to
            // this function, print (order pos, machine block, offset) so
            // the placement model maps onto the disassembly.
            static PDBGF: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
            if PDBGF
                .get_or_init(|| std::env::var("PLIRON_PLACE_DEBUG").ok())
                .as_deref()
                .map(|pat| {
                    let cur = crate::PLIRON_FN_NAME.with(|s| s.borrow().clone());
                    if pat == "1" { !cur.is_empty() } else { cur.contains(pat) }
                })
                .unwrap_or(false)
                && !merged[block.index()]
            {
                std::eprintln!("place: emit oi={} b{} off={:#x}", oi, block.index(), buffer.cur_offset());
            }
            if jt_narrow {
                buffer.set_jt_tail_bound(Some(jt_suffix[oi]));
            }

            // Call the new block hook for state
            state.on_new_block();

            if oi + 1 < final_order.len()
                && block != self.entry
                && noret_dead.as_ref().is_some_and(|d| d[block.index()])
            {
                buffer.bind_label(MachLabel::from_block(block), state.ctrl_plane_mut());
            state.on_new_block();
                // PLIRON FLAGDUP: flag state cannot be assumed across a
                // block boundary — another pred may enter without having
                // emitted the tracked compare.
                flag_state.set(None);
                cas_acc.set(None);
                continue;
            }

            // Emit NOPs to align the block.
            let mut new_offset = I::align_basic_block(buffer.cur_offset());
            // PLIRON (`PLIRON_ALIGNFT`): is this head entered by
            // fallthrough from a block inside a loop — making the pad a
            // per-trip cost? Walk back to the last block that emits
            // bytes before the head and ask whether its end falls into
            // the pad.
            let mut hot_fall = false;
            if alignft != 0 && loop_head[block.index()] {
                let mut i = oi;
                while i > 0 {
                    i -= 1;
                    let q = final_order[i].index();
                    if merged[q]
                        || (oi + 1 < final_order.len()
                            && q != self.entry.index()
                            && noret_dead.as_ref().is_some_and(|d| d[q]))
                    {
                        continue;
                    }
                    let r = self.block_ranges.get(q);
                    let qs = &self.block_succs[self.block_succ_range.get(q)];
                    // An unconditional-jump-only block (label-aliased):
                    // its `b` is dropped when it leads to this head
                    // (the `skip_jmp` below) — look further back. A `b`
                    // to anywhere else is emitted and leaves the pad
                    // unreachable.
                    if r.len() == 1
                        && ra_edits_per_block[q] == 0
                        && qs.len() == 1
                        && self.insts[r.start].is_term() == MachTerminator::Branch
                    {
                        if qs[0].index() == block.index() {
                            continue;
                        }
                        break;
                    }
                    // q's last emitted instruction: a `b` to this head
                    // is dropped (`skip_jmp`), so whatever precedes it
                    // ends the stream.
                    let mut ix = r.end - 1;
                    if self.insts[ix].is_term() == MachTerminator::Branch
                        && qs.len() == 1
                        && qs[0].index() == block.index()
                        && ix > r.start
                    {
                        ix -= 1;
                    }
                    let falls = match self.insts[ix].is_term() {
                        MachTerminator::None => true,
                        // A lone conditional end keeps its not-taken
                        // arm on the fallthrough: the head is then its
                        // fall-through successor. An unconditional end
                        // (a `b` elsewhere, the trampoline after a
                        // conditional, a jump-table sequence) leaves
                        // the pad dead — the head is not its successor
                        // then, or more than one terminator precedes.
                        MachTerminator::Branch => {
                            qs.len() <= 2
                                && qs.iter().any(|s| s.index() == block.index())
                                && !(ix > r.start
                                    && self.insts[ix - 1].is_term()
                                        == MachTerminator::Branch)
                        }
                        _ => false,
                    };
                    hot_fall = falls && loop_span[i] > 0;
                    break;
                }
            }
            // PLIRON: loop headers get 16-byte alignment (skipped during
            // `want_cost` scratch compiles under `PLIRON_COST_NOPAD`).
            let mut pad_align: u32 = 0;
            if !cost_nopad && loop_head[block.index()] && !(alignft == 1 && hot_fall) {
                // PLIRON: emitted size of the loop body (insts × inst
                // size), for the size gates below.
                let (mut est, mut calls) = (0u32, false);
                if let Some(sz) = I::fixed_inst_size() {
                    let bi = block.index();
                    let (from, to) = (order_of[bi], loop_end[bi]);
                    if from <= to && to < final_order.len() {
                        for &lb in &final_order[from..=to] {
                            let r = self.block_ranges.get(lb.index());
                            est += (r.end - r.start) as u32 + ra_edits_per_block[lb.index()];
                            calls |= (r.start..r.end)
                                .any(|i| self.insts[i].call_type() != CallType::None);
                        }
                    }
                    est *= sz;
                }
                // PLIRON: `PLIRON_ALIGN_MAXB=<bytes>` skips the loop-head
                // pad when the emitted body exceeds it — a body larger
                // than a few fetch lines gains nothing from a 16-byte
                // head, and every pad is dead bytes on cold entries
                // (regex-syntax carried 641 nops to LLVM's 220).
                static MAXB: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
                let maxb = *MAXB.get_or_init(|| {
                    std::env::var("PLIRON_ALIGN_MAXB")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(u32::MAX)
                });
                if est <= maxb {
                    // `PLIRON_LOOPALIGN=<bytes>` (power of two, default 16).
                    static LA: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
                    let la = *LA.get_or_init(|| {
                        std::env::var("PLIRON_LOOPALIGN")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .filter(|v: &u32| v.is_power_of_two())
                            .unwrap_or(16)
                    });
                    new_offset = new_offset
                        .max(((buffer.cur_offset() + phase + la - 1) & !(la - 1)) - phase);
                    pad_align = la;
                    // PLIRON: the pad is buffer-relative, so the function
                    // must start on `la`. A 16-byte pad relied on the
                    // 16-byte preferred entry alignment; under
                    // `PLIRON_FNALIGN_LOOPONLY` the entry asks for it.
                    if la > 16 || crate::pliron_fnalign_looponly() {
                        buffer.require_alignment(la);
                    }
                }
                // PLIRON: with fixed-size instructions, a loop that fits in
                // one 64-byte line must not straddle two: the hot loop is
                // then one fetch block per iteration (chars_ascii ran 1.77x
                // slower with an identical 36-byte loop across a 64-byte
                // boundary). The function asks for 64-byte alignment so
                // offsets are absolute. `PLIRON_ALIGN64=0` disables.
                static ALIGN64: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                if I::fixed_inst_size().is_some()
                    && *ALIGN64.get_or_init(|| std::env::var("PLIRON_ALIGN64").as_deref() != Ok("0"))
                {
                    let bytes = est;
                    if !calls && bytes > 0 && bytes <= 64 && ((new_offset + phase) % 64) + bytes > 64 {
                        new_offset = ((new_offset + phase + 63) & !63) - phase;
                        buffer.require_alignment(64);
                    }
                }
            }
            // PLIRON (`PLIRON_PADJUMP=<n>`, default `2` since 2026-11-27,
            // `0` = off): a pad of `n` or more instructions starts with a
            // jump to the block it pads. The pad sits on the fallthrough
            // path into a loop head, and the 64-byte rule above pads up to
            // 15 `nop`s: pulldown-cmark executed 510k of them (LLVM's code
            // 3.6k), 1% of its instructions, 99k on one path of
            // `FirstPass::parse_block`. Count-safe by construction — an
            // executed pad loses at least one instruction, a dead one is
            // unchanged. Exact counts: html -164k insts executed (nops
            // 297k -> 99k), rust-json -126k, regex and blind-sig flat.
            static PADJUMP: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
            let padjump = *PADJUMP.get_or_init(|| {
                std::env::var("PLIRON_PADJUMP").ok().and_then(|v| v.parse().ok()).unwrap_or(2)
            });
            let pad_starts_jump = if cost_nopad {
                false
            } else {
                match I::fixed_inst_size() {
                    // `PLIRON_ALIGNFT=2`: a pad on a hot fallthrough entry is
                    // covered by a jump to the head — one executed
                    // instruction instead of the pad's NOPs, the head keeps
                    // its alignment (a 4-byte pad is just the `b`).
                    Some(sz) if alignft == 2 && hot_fall => {
                        new_offset - buffer.cur_offset() > sz
                    }
                    Some(sz) => {
                        padjump > 0
                            && block != self.entry
                            && new_offset - buffer.cur_offset() >= padjump * sz
                    }
                    None => false,
                }
            };
            if pad_starts_jump {
                let j = I::gen_jump(MachLabel::from_block(block));
                j.emit(&mut buffer, &self.emit_info, &mut Default::default());
            }
            let pad_start = buffer.cur_offset();
            while new_offset > buffer.cur_offset() {
                // Pad with NOPs up to the aligned block offset.
                let nop = I::gen_nop((new_offset - buffer.cur_offset()) as usize);
                nop.emit(&mut buffer, &self.emit_info, &mut Default::default());
            }
            assert_eq!(buffer.cur_offset(), new_offset);
            if pad_align > 1
                && !pad_starts_jump
                && block != self.entry
                && I::fixed_inst_size().is_none()
            {
                buffer.record_align_pad(pad_start, new_offset, pad_align);
            }

            // The buffer maintains its deadline invariant per-`MachInst`:
            // after each instruction, ensure that the worst-case end of any
            // island the buffer might emit lies before the soonest deadline,
            // even after the next instruction.
            //
            // PLIRON: eprof counters live in `Cell`s so the closures stay
            // non-`mut` while instrumenting (upstream 0.138 split `do_emit`
            // into `emit_inst` + `emit_island_if_needed`; nested mutable
            // closures could not also be called directly).
            let emit_island_if_needed = |buffer: &mut MachBuffer<I>, state: &mut I::State| {
                let lookahead = I::worst_case_size() + I::worst_case_island_growth();
                if eprof {
                    let ti = std::time::Instant::now();
                    if buffer.island_needed(lookahead) {
                        n_islands.set(n_islands.get() + 1);
                        let jump_around = buffer.get_label();
                        I::gen_jump(jump_around).emit(buffer, &self.emit_info, state);
                        buffer.emit_island(0, state.ctrl_plane_mut());
                        buffer.bind_label(jump_around, state.ctrl_plane_mut());
                        state.on_new_block();
                    }
                    t_island.set(t_island.get() + ti.elapsed());
                } else if buffer.island_needed(lookahead) {
                    let jump_around = buffer.get_label();
                    I::gen_jump(jump_around).emit(buffer, &self.emit_info, state);
                    buffer.emit_island(0, state.ctrl_plane_mut());
                    buffer.bind_label(jump_around, state.ctrl_plane_mut());
                    state.on_new_block();
                }
            };
            let emit_inst = |inst: &I,
                             disasm: &mut String,
                             buffer: &mut MachBuffer<I>,
                             state: &mut I::State| {
                // PLIRON FLAGDUP: keep the tracked flag state in sync for
                // every inst funnelling through here — stream insts, RA
                // edit moves/spills/reloads/remats, island jumps, and
                // block markers (`Args`/`Rets`/`Other` clear it, which is
                // also the block-boundary reset).
                if flagdup {
                    match inst.flag_kind() {
                        FlagKind::Cmp { key, a, b } | FlagKind::SetsCmp { key, a, b } => {
                            flag_state.set(Some((key, a, b, 0xff)));
                            // A new compare overwrites every flag:
                            // prior edge polarity is stale.
                            flag_known.set((0, 0));
                        }
                        FlagKind::SetsPartialCmp {
                            key,
                            a,
                            b,
                            valid_mask,
                        } if alu_zf_flags => {
                            flag_state.set(Some((key, a, b, valid_mask)));
                            flag_known.set((0, 0));
                        }
                        FlagKind::Neutral => {}
                        FlagKind::Other | FlagKind::SetsPartialCmp { .. } => {
                            flag_state.set(None);
                            flag_known.set((0, 0));
                        }
                    }
                    if cas_flags {
                        match inst.cas_acc_effect(cas_acc.get()) {
                            CasAccEffect::Keep => {}
                            CasAccEffect::SetReg(acc, src) => {
                                if acc != src {
                                    cas_acc.set(Some((acc, CasAccVal::Reg(src))));
                                }
                            }
                            CasAccEffect::SetImm(acc, bits) => {
                                cas_acc.set(Some((acc, CasAccVal::Imm(bits))));
                            }
                            CasAccEffect::Cas {
                                acc,
                                cmp_rm,
                                test_tag,
                                cmp_mi,
                                valid_mask,
                                width_bytes,
                            } => {
                                if let Some((pacc, val)) = cas_acc.replace(None)
                                    && pacc == acc
                                {
                                    match val {
                                        CasAccVal::Reg(src) => {
                                            flag_state.set(Some((cmp_rm, acc, src, valid_mask)));
                                            flag_known.set((0, 0));
                                        }
                                        CasAccVal::Imm(bits) => {
                                            let sval: i64 = match width_bytes {
                                                1 => (bits as i8) as i64,
                                                2 => (bits as i16) as i64,
                                                4 => (bits as i32) as i64,
                                                _ => bits as i64,
                                            };
                                            if sval == 0 {
                                                flag_state.set(Some((
                                                    test_tag,
                                                    acc,
                                                    acc,
                                                    valid_mask,
                                                )));
                                                flag_known.set((0, 0));
                                            } else if width_bytes < 8
                                                || i32::try_from(sval).is_ok()
                                            {
                                                flag_state.set(Some((
                                                    cmp_mi | ((sval as u64) << 8),
                                                    acc,
                                                    acc,
                                                    valid_mask,
                                                )));
                                                flag_known.set((0, 0));
                                            }
                                        }
                                    }
                                }
                            }
                            CasAccEffect::Clear => {
                                cas_acc.set(None);
                            }
                        }
                    }
                }
                if want_disasm && !inst.is_args() {
                    let mut s = state.clone();
                    writeln!(disasm, "  {}", inst.pretty_print_inst(&mut s)).unwrap();
                }
                // PLIRON (`PLIRON_X64_JCCALIGN`): where this instruction
                // starts, for the branch that may follow it.
                buffer.pliron_mark_inst();
                if eprof {
                    let ti = std::time::Instant::now();
                    inst.emit(buffer, &self.emit_info, state);
                    t_inst.set(t_inst.get() + ti.elapsed());
                } else {
                    inst.emit(buffer, &self.emit_info, state);
                }
                state.on_inst_emitted(inst);
            };
            let do_emit = |inst: &I,
                           disasm: &mut String,
                           buffer: &mut MachBuffer<I>,
                           state: &mut I::State| {
                emit_inst(inst, disasm, buffer, state);
                emit_island_if_needed(buffer, state);
            };

            // Is this the first block? Emit the prologue directly if so.
            if block == self.entry {
                trace!(" -> entry block");
                buffer.start_srcloc(Default::default());
                let pro = if let Some((entry, _)) = &sw_frame {
                    entry.clone()
                } else if shrink.is_some() {
                    self.abi.gen_prologue_setup()
                } else {
                    self.abi.gen_prologue()
                };
                for inst in &pro {
                    do_emit(&inst, &mut disasm, &mut buffer, &mut state);
                }
                buffer.end_srcloc();
            }

            // Now emit the regular block body.

            buffer.bind_label(MachLabel::from_block(block), state.ctrl_plane_mut());
            state.on_new_block();
            // PLIRON FLAGX: across a single-predecessor edge the flag
            // state at the pred's terminator survives — the pred is the
            // only way in — and when that terminator was a flag
            // conditional branch, the edge taken proves flag bits.
            // Otherwise flag state cannot be assumed across a block
            // boundary (another pred may enter without the tracked
            // compare). Snapshot the just-finished block's exit state
            // first so non-adjacent preds can be looked up.
            if flagx && flagdup {
                if let Some(pb) = fx_prev {
                    exit_flags[pb.index()] = Some((inst_entry.get(), term_br.get()));
                }
                let mut kb = (0u8, 0u8);
                let entry = if let [p] = self.block_preds(block) {
                    exit_flags.get(p.index()).copied().flatten()
                } else {
                    None
                };
                if let Some((st, fb)) = entry {
                    flag_state.set(st.map(|(k, a, b)| (k, a, b, 0xff)));
                    cas_acc.set(None);
                    if let Some(fb) = fb {
                        let l = MachLabel::from_block(block);
                        if fb.taken == l {
                            kb = fb.taken_bits;
                        } else if fb.not_taken == l {
                            kb = fb.fall_bits;
                        }
                    }
                } else {
                    flag_state.set(None);
                    cas_acc.set(None);
                }
                flag_known.set(kb);
                if std::env::var_os("PLIRON_FLAGX_TRACE").is_some()
                    && (kb.0 != 0 || flag_state.get().is_some())
                {
                    eprintln!(
                        "FLAGX prop {} block{} kb=({:#x},{:#x}) cmp={}",
                        crate::PLIRON_FN_NAME.with(|s| s.borrow().clone()),
                        block.index(),
                        kb.0,
                        kb.1,
                        flag_state.get().is_some()
                    );
                }
            } else {
                flag_state.set(None);
                cas_acc.set(None);
                flag_known.set((0, 0));
            }
            let mut zero_gprs = 0u16;
            let mut zero_xmms = 0u16;
            let mut zero_flags_live = false;
            let mut uninit_gprs = 0u16;
            let mut uninit_xmms = 0u16;
            let mut uninit_slots: crate::FxHashSet<usize> = crate::FxHashSet::default();
            fx_prev = Some(block);
            if std::env::var_os("PLIRON_EH_TRACE").is_some() {
                eprintln!(
                    "EHM oi={} b{} @off={:#x} [{}]",
                    oi,
                    block.index(),
                    buffer.cur_offset(),
                    crate::PLIRON_FN_NAME.with(|s| s.borrow().clone())
                );
            }

            if want_disasm {
                // PLIRON: name the CLIF block (or edge) this lowers, so
                // tools can weight code by CLIF loop depth.
                match self.block_order.lowered_order().get(block.index()) {
                    Some(crate::machinst::blockorder::LoweredBlock::Orig { block: cb }) => {
                        writeln!(&mut disasm, "block{}: ; {cb}", block.index()).unwrap()
                    }
                    Some(crate::machinst::blockorder::LoweredBlock::CriticalEdge { pred, succ, .. }) => {
                        writeln!(&mut disasm, "block{}: ; {pred}->{succ}", block.index()).unwrap()
                    }
                    None => writeln!(&mut disasm, "block{}:", block.index()).unwrap(),
                }
            }

            // PLIRON (`PLIRON_X64_JCCALIGN=1|2|3`, x86-64, opt-in): keep the
            // branches of this block off 32-byte boundaries (the buffer pads
            // ahead of a `jcc`, of a compare fused with it, or of a `jmp`
            // that would cross a boundary or end on one: see
            // `MachBuffer::relax_short_branches`). `=1` in blocks that are
            // not cold, `=2` only in blocks that run more often than the
            // entry (loops, by the static frequencies), `=3` everywhere.
            static JCCALIGN: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
            match *JCCALIGN.get_or_init(|| pliron_mode("PLIRON_X64_JCCALIGN", 0)) {
                0 => {}
                1 => buffer.pliron_set_jcc_guard(!self.block_order.is_cold(block)),
                2 => buffer.pliron_set_jcc_guard(
                    !self.block_order.is_cold(block)
                        && self.block_freq.get(block.index()).is_some_and(|&f| f > 1.0),
                ),
                _ => buffer.pliron_set_jcc_guard(true),
            }

            if want_cost {
                // A branch the buffer deleted moves the offset back: the
                // blocks starting at or after it emitted nothing (left).
                let cur = buffer.cur_offset();
                while cost_starts.last().is_some_and(|&(o, _, _)| o >= cur) {
                    cost_starts.pop();
                }
                let f = self.block_freq.get(block.index()).copied().unwrap_or(1.0) as f64;
                cost_starts.push((cur, f, pad_cum));
            }

            if flags.machine_code_cfg_info() {
                // Track BB starts. If we have backed up due to MachBuffer
                // branch opts, note that the removed blocks were removed.
                let cur_offset = buffer.cur_offset();
                if last_offset.is_some() && cur_offset <= last_offset.unwrap() {
                    for i in (0..bb_starts.len()).rev() {
                        if bb_starts[i].is_some() && cur_offset > bb_starts[i].unwrap() {
                            break;
                        }
                        bb_starts[i] = None;
                    }
                }
                bb_starts.push(Some(cur_offset));
                last_offset = Some(cur_offset);
            }

            // PLIRON: shrink-wrapping's save point: the callee saves and
            // frame allocation, before this block's regalloc moves.
            if shrink.as_ref().is_some_and(|(sb, _)| *sb == block) {
                buffer.start_srcloc(Default::default());
                if let Some((_, rec)) = &sw_frame {
                    for inst in rec {
                        do_emit(inst, &mut disasm, &mut buffer, &mut state);
                    }
                }
                for inst in &self.abi.gen_prologue_body() {
                    do_emit(&inst, &mut disasm, &mut buffer, &mut state);
                }
                buffer.end_srcloc();
            }

            if let Some(block_start) = I::gen_block_start(
                self.block_order.is_indirect_branch_target(block),
                is_forward_edge_cfi_enabled,
            ) {
                do_emit(&block_start, &mut disasm, &mut buffer, &mut state);
            }

            // Post-alloc use/def registers per inst, recorded by
            // `apply_allocs` below: `get_operands` skips operands that
            // are already physical regs, so they can't be collected
            // after the fact. Needed by pair-fusion hazard checks.
            let apply_allocs = |insts: &mut Vec<I>,
                                preg_ops: &mut Vec<(SmallVec<[Reg; 4]>, SmallVec<[Reg; 4]>)>,
                                iix: InsnIndex| {
                // Update the operands for this inst using the
                // allocations from the regalloc result.
                let mut allocs = regalloc.inst_allocs(iix).iter();
                let (mut uses, mut defs): (SmallVec<[Reg; 4]>, SmallVec<[Reg; 4]>) =
                    (smallvec![], smallvec![]);
                // PLIRON XZRFOLD: ordinal of the operand the visitor is
                // invoked for — the same sequence `xzr_fold_scan`
                // enumerated — so a marked stream-store data use takes
                // the architectural zero register instead of its
                // allocation (the operand is still yielded and still
                // consumes its allocation entry; only the written value
                // changes).
                let mut zord = 0u32;
                insts[iix.index()].get_operands(
                    &mut |reg: &mut Reg, constraint, kind, pos| {
                        let alloc =
                            allocs.next().expect("enough allocations for all operands");
                        let this_ord = zord;
                        zord += 1;
                        let mut anymem_stack = false;

                        if !zuses.is_empty()
                            && zuses.contains(&(iix.index() as u32, this_ord))
                            && kind == OperandKind::Use
                        {
                            if let Some(zr) = zreg {
                                *reg = Reg::from(zr);
                            }
                        } else if let Some(alloc) = alloc.as_reg() {
                            let alloc: Reg = alloc.into();
                            if let OperandConstraint::FixedReg(rreg) = constraint {
                                debug_assert_eq!(Reg::from(rreg), alloc);
                            }
                            *reg = alloc;
                        } else if let Some(alloc) = alloc.as_stack() {
                            // PLIRON X64_ANYMEM: leave an early-use `Any`
                            // stack operand unwritten and publish its byte
                            // offset; the x64 visitor rewrites the enclosing
                            // `GprMem` to the spill amode synchronously.
                            anymem_stack = constraint == OperandConstraint::Any
                                && kind == OperandKind::Use
                                && pos == OperandPos::Early;
                            if anymem_stack {
                                let off = self.abi.get_spillslot_offset(alloc);
                                let off = i32::try_from(off)
                                    .expect("x64 anymem spill offset does not fit i32");
                                set_anymem_spill_offset(i64::from(off));
                            } else {
                                let alloc: Reg = alloc.into();
                                *reg = alloc;
                            }
                        }
                        if !anymem_stack {
                            match kind {
                                OperandKind::Def => defs.push(*reg),
                                OperandKind::Use => uses.push(*reg),
                            }
                        }
                    },
                );
                clear_anymem_spill_offset();
                preg_ops[iix.index()] = (uses, defs);
                debug_assert!(allocs.next().is_none());
            };

            let ti = std::time::Instant::now();
            let mut items: SmallVec<[InstOrEdit; 64]> =
                regalloc.block_insts_and_edits(&self, block).collect();
            t_items += ti.elapsed();

            // PLIRON EDGEHOIST (`PLIRON_EDGEHOIST=1`): this block ends
            // `b.cc T, F` where one edge E is a pure move+jump edge
            // block (a split critical edge, typically a loop
            // back-edge). The loop path then pays an unconditional
            // `b H` per trip on top of the conditional. Hoist E's
            // moves ahead of the conditional, retarget it at E's
            // destination H, and let the exit block fall through —
            // `moves; b.cc H`, one taken branch, the shape LLVM's
            // MachineBlockPlacement picks. Two orientations:
            //
            //   taken=E:  `b.cc E, F` → `moves; b.cc H` + fallthrough F
            //   taken=F:  `b.cc F, E` → `moves; b.!cc H` + fallthrough
            //             through the now-empty E
            //
            // Only when no hoisted move destination is a location the
            // other block needs at its entry (`edgehoist_demanded`),
            // and — for the inverted form — E must be mergeable away
            // (single pred) since the exit path falls through its slot.
            static EDGEHOIST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static EH_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static EH_FN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
            let eh_trace = *EH_TRACE
                .get_or_init(|| std::env::var("PLIRON_EH_TRACE").is_ok());
            if *EDGEHOIST
                .get_or_init(|| pliron_mode("PLIRON_EDGEHOIST", 1) != 0)
                && EH_FN
                    .get_or_init(|| std::env::var("PLIRON_EH_FN").ok())
                    .as_deref()
                    .map(|pat| {
                        let cur = crate::PLIRON_FN_NAME.with(|s| s.borrow().clone());
                        match pat.strip_prefix('!') {
                            Some(neg) => !cur.contains(neg),
                            None => cur.contains(pat),
                        }
                    })
                    .unwrap_or(true)
            {
                'eh: {
                    let Some(&InstOrEdit::Inst(tix)) = items.last() else {
                        break 'eh;
                    };
                    let Some((taken, not_taken)) =
                        self.insts[tix.index()].cond_br_targets()
                    else {
                        break 'eh;
                    };
                    // (edge label, exit label, invert?)
                    let mut cand = None;
                    for &(el, xl, inv) in
                        &[(taken, not_taken, false), (not_taken, taken, true)]
                    {
                        let (ei, xi) = (el.index(), xl.index());
                        if ei >= self.num_blocks() || xi >= self.num_blocks() || ei == xi
                        {
                            continue;
                        }
                        // Already merged (EDGEMERGE dup or BJALIAS): its
                        // label has an alias already.
                        if merged[ei] || noret_dead.as_ref().is_some_and(|d| d[ei]) {
                            if eh_trace {
                                eprintln!("EH b{} e=b{}: merged/dead", block.index(), ei);
                            }
                            continue;
                        }
                        let (e, x) = (BlockIndex::new(ei), BlockIndex::new(xi));
                        let er = self.block_ranges.get(ei);
                        if er.len() != 1 || !self.block_params(e).is_empty() {
                            if eh_trace {
                                eprintln!(
                                    "EH b{} e=b{}: len {} params {}",
                                    block.index(),
                                    ei,
                                    er.len(),
                                    self.block_params(e).len()
                                );
                            }
                            continue;
                        }
                        let Some(hl) = self.insts[er.start].uncond_br_target()
                        else {
                            if eh_trace {
                                eprintln!("EH b{} e=b{}: not jmp", block.index(), ei);
                            }
                            continue;
                        };
                        // PLIRON: retargeting the branch past the save
                        // block would skip the callee saves.
                        if hl.index() == ei
                            || self.block_order.is_indirect_branch_target(e)
                            || sw_block == Some(e)
                        {
                            continue;
                        }
                        let es = self.block_succs(e);
                        if es.len() != 1 || hl.index() != es[0].index() {
                            if eh_trace {
                                eprintln!("EH b{} e=b{}: succs", block.index(), ei);
                            }
                            continue;
                        }
                        let t_items: SmallVec<[InstOrEdit; 8]> =
                            regalloc.block_insts_and_edits(&self, e).collect();
                        let Some((&InstOrEdit::Inst(jix), edits)) = t_items.split_last()
                        else {
                            continue;
                        };
                        if jix.index() != er.start
                            || !edits
                                .iter()
                                .all(|it| matches!(it, InstOrEdit::Edit(_)))
                        {
                            if eh_trace {
                                eprintln!("EH b{} e=b{}: impure", block.index(), ei);
                            }
                            continue;
                        }
                        // PLIRON (`PLIRON_EH_FREQ`, default `1` on all targets
                        // since 2026-12-20, x86-64 since 2026-12-14, `=0` off):
                        // the hoisted moves run on both ways out of the block,
                        // so hoisting pays only when E is the way usually taken.
                        // An edge colder than the other one (a loop exit whose
                        // edge block spills cold-call live ranges or reloads
                        // what the code after the loop wants) keeps its block:
                        // the loop would run those moves on every trip to save
                        // the exit one jump. `=1` any edge explicitly cold or
                        // under half the block's frequency; `=2` only edges
                        // whose moves touch the stack; `=3` as 2 and under
                        // an eighth of the block's frequency.
                        static EH_FREQ: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
                        let eh_freq = *EH_FREQ.get_or_init(|| pliron_mode("PLIRON_EH_FREQ", 1));
                        let cold_edge = self.block_order.is_cold(e)
                            && !self.block_order.is_cold(block);
                        let freq_cold = match (
                            self.block_freq.get(ei),
                            self.block_freq.get(block.index()),
                        ) {
                            (Some(&fe), Some(&fb)) => {
                                fe * (if eh_freq == 3 { 8.0 } else { 2.0 }) < fb
                            }
                            _ => false,
                        };
                        if eh_freq != 0
                            && !edits.is_empty()
                            && (cold_edge || freq_cold)
                            && (eh_freq == 1
                                || edits.iter().any(|it| {
                                    matches!(it, InstOrEdit::Edit(Edit::Move { from, to })
                                        if from.is_stack() || to.is_stack())
                                }))
                        {
                            continue;
                        }
                        // PLIRON_EH_LIVEIN=0 (measurement control):
                        // revert to the old conservative vreg-based
                        // demand analysis that bailed on live-in
                        // blockparam args. Default 1: the physical
                        // may-liveness scan `edgehoist_clobbers`.
                        static EH_LIVEIN: std::sync::OnceLock<bool> =
                            std::sync::OnceLock::new();
                        let new_analysis = *EH_LIVEIN
                            .get_or_init(|| pliron_mode("PLIRON_EH_LIVEIN", 1) != 0);
                        let mut demand = crate::FxHashSet::default();
                        if new_analysis {
                            let writes: crate::FxHashSet<Allocation> = edits
                                .iter()
                                .filter_map(|it| {
                                    let InstOrEdit::Edit(Edit::Move { from, to }) = it else {
                                        return None;
                                    };
                                    (*from != *to).then_some(*to)
                                })
                                .collect();
                            if self.edgehoist_clobbers(regalloc, x, &writes) {
                                if eh_trace {
                                    eprintln!("EH b{} e=b{} x=b{}: demand", block.index(), ei, xi);
                                }
                                continue;
                            }
                        } else {
                            let Some(d) = self.edgehoist_demanded(regalloc, x)
                            else {
                                if eh_trace {
                                    eprintln!("EH b{} e=b{} x=b{}: demand", block.index(), ei, xi);
                                }
                                continue;
                            };
                            demand = d;
                        }
                        // The hoisted moves run before B's terminator:
                        // none may write a location the branch itself
                        // reads (aarch64 cbz/tbz test a register; x64
                        // JmpCond reads only flags, so this is a no-op
                        // there).
                        let mut br_uses: SmallVec<[Allocation; 4]> =
                            SmallVec::new();
                        for (op, a) in self
                            .inst_operands(tix)
                            .iter()
                            .zip(regalloc.inst_allocs(tix).iter())
                        {
                            if op.kind() == OperandKind::Use {
                                br_uses.push(*a);
                            }
                        }
                        if edits.iter().any(|it| {
                            let InstOrEdit::Edit(Edit::Move { from, to }) = it else {
                                return true;
                            };
                            *from != *to && (br_uses.contains(to) || demand.contains(to))
                        }) {
                            if eh_trace {
                                eprintln!(
                                    "EH b{} e=b{} x=b{}: clobber branch-use {:?}",
                                    block.index(),
                                    ei,
                                    xi,
                                    br_uses
                                );
                            }
                            continue;
                        }
                        cand = Some((e, el, hl, inv, edits.len()));
                        break;
                    }
                    let Some((e, el, hl, inv, nedits)) = cand else {
                        break 'eh;
                    };
                    // E can only stop emitting when nobody else can
                    // reach its label: a single CFG pred (this block)
                    // and no EDGEMERGE/BJALIAS duplicates — those
                    // blocks' preds resolve through E's label and would
                    // skip the shared moves entirely (`canon_dups`, the
                    // selmul Option::fmt miscompile). Without the merge
                    // E keeps its own slot — reachable for any other
                    // preds, dead bytes otherwise.
                    let mergeable = self.block_preds(e).len() == 1
                        && canon_dups[e.index()].is_empty()
                        && sw_block != Some(e);
                    if eh_trace {
                        let mut pst = state.clone();
                        let edits_dbg: Vec<String> = regalloc
                            .block_insts_and_edits(&self, e)
                            .filter_map(|it| match it {
                                InstOrEdit::Edit(Edit::Move { from, to }) => {
                                    Some(format!("{:?}->{:?}", from, to))
                                }
                                _ => None,
                            })
                            .collect();
                        eprintln!(
                            "EH b{} e={:?} h={:?} inv={} n={} local={} :: {} | {:?} [{}]",
                            block.index(),
                            e,
                            hl,
                            inv,
                            nedits,
                            eh_local,
                            self.insts[tix.index()].pretty_print_inst(&mut pst),
                            edits_dbg,
                            crate::PLIRON_FN_NAME.with(|s| s.borrow().clone()),
                        );
                    }
                    // PLIRON_EH_BISECT=N: allow only the first N
                    // hoists (debug aid; unstable across compiles —
                    // prefer EH_FN+EH_LOCAL).
                    static EH_BISECT: std::sync::OnceLock<u64> =
                        std::sync::OnceLock::new();
                    let eh_lim = *EH_BISECT.get_or_init(|| {
                        std::env::var("PLIRON_EH_BISECT")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(u64::MAX)
                    });
                    static EH_N: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    if EH_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= eh_lim
                        || eh_local >= eh_local_lim
                    {
                        break 'eh;
                    }
                    eh_local += 1;
                    if inv {
                        self.insts[tix.index()].invert_cond_br();
                    }
                    self.insts[tix.index()].set_cond_br_taken(hl);
                    let at = items.len() - 1;
                    let t_items: SmallVec<[InstOrEdit; 8]> =
                        regalloc.block_insts_and_edits(&self, e).collect();
                    for (i, it) in t_items.iter().take(nedits).enumerate() {
                        items.insert(at + i, it.clone());
                    }
                    // Only merge E out while its label is still
                    // unbound — an earlier-emitted E already wrote its
                    // bytes (`alias_label` ICEs on a bound label).
                    if mergeable && order_pos[e.index()] > oi {
                        merged[e.index()] = true;
                        buffer.alias_label(el, hl);
                    }
                }
            }
            if mcp && mcpbb {
                if let Some(pb) = prev_block.replace(block) {
                    out_class[pb.index()] = Some(std::mem::take(&mut vclass));
                }
                // A `None` out-state for an already-emitted pred means it
                // was merged or skipped: its true exit state is not
                // separately tracked, so it contributes nothing.
                let mut seeded = false;
                let mut feed = |p: BlockIndex, vclass: &mut FxHashMap<Reg, u32>| {
                    match (order_pos[p.index()] < oi)
                        .then(|| out_class[p.index()].as_ref())
                        .flatten()
                    {
                        Some(out) if !seeded => {
                            vclass.clone_from(out);
                            seeded = true;
                            true
                        }
                        Some(out) => {
                            vclass.retain(|k, v| out.get(k) == Some(v));
                            true
                        }
                        None => false,
                    }
                };
                let mut ok = true;
                for &p in self.block_preds(block).iter() {
                    ok &= feed(p, &mut vclass);
                }
                // A merged block's label aliases to this block (an
                // EDGEMERGE canon or a BJALIAS jump-through target): its
                // preds' edges enter here too, so the seed must also
                // satisfy their exit states.
                for &d in &canon_dups[block.index()] {
                    for &p in self.block_preds(d).iter() {
                        ok &= feed(p, &mut vclass);
                    }
                }
                if !ok {
                    vclass.clear();
                }
            } else {
                vclass.clear();
            }

            // PLIRON: when this block unconditionally branches to the next
            // emitted block and that block is a loop header, skip the jump
            // and emit the header's alignment pad at this block's end
            // instead — the block then falls through the NOPs to the aligned
            // header rather than executing a trampoline branch over them
            // (MachBuffer can only fold a jump into the following label when
            // they're byte-adjacent, which pre-label padding breaks).
            // Not when the header's own code is skipped (`merged`: a
            // bare-jump header aliased to its target by `PLIRON_BJALIAS`,
            // an `EDGEMERGE` duplicate): the fallthrough would land in
            // whatever block is emitted next (blind-sig under a profile:
            // `rsa::internals::blind` fell into the wrong loop).
            let skip_jmp = final_order
                .get(oi + 1)
                .filter(|nb| loop_head[nb.index()] && !merged[nb.index()])
                .and_then(|_nb| {
                    let succs =
                        &self.block_succs[self.block_succ_range.get(block.index())];
                    let range = self.block_ranges.get(block.index());
                    (succs.len() == 1
                        && succs[0].index() == _nb.index()
                        && range.end > range.start
                        && self.insts[InsnIndex::new(range.end - 1).index()].is_term()
                            == MachTerminator::Branch)
                    .then(|| InsnIndex::new(range.end - 1))
                });

            // Apply allocations eagerly: the peepholes below inspect
            // physical registers, and `preg_ops` must be fully
            // populated before their hazard checks run.
            let ti = std::time::Instant::now();
            for it in &items {
                if let &InstOrEdit::Inst(iix) = it {
                    if !applied[iix.index()] {
                        apply_allocs(&mut self.insts, &mut preg_ops, iix);
                        applied[iix.index()] = true;
                    }
                }
            }
            t_apply += ti.elapsed();
            let ti = std::time::Instant::now();

            // PLIRON: flag twins (`PLIRON_FLAGTWIN=0` disables). `add d,
            // a, b` followed in the block by `adds xzr, a, b` (`cmn`, the
            // carry test of the same sum) becomes `adds d, a, b`, and the
            // later compare goes: lowering can't keep flags live across
            // instructions, so a sum used both as a value and for its
            // carry computes twice (num-bigint-dig's `mac_with_carry` in
            // montgomery's inner loop: `add; str; cmn; cinc`). Every inst
            // in between must neither read nor write flags, nor write
            // `a`/`b`; `d` must not be `a` or `b`; no regalloc edit may
            // sit between them.
            static FLAGTWIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let flagtwin = *FLAGTWIN
                .get_or_init(|| std::env::var("PLIRON_FLAGTWIN").as_deref() != Ok("0"));
            for k in 0..items.len() {
                if !flagtwin {
                    break;
                }
                let InstOrEdit::Inst(iix) = items[k] else {
                    continue;
                };
                if squashed[iix.index()] || !self.insts[iix.index()].flag_twin_candidate() {
                    continue;
                }
                let (au, ad) = preg_ops[iix.index()].clone();
                // PLIRON: a `madd rd, a, b, c` candidate twins with a later
                // `cmn {mulres, c}` — `mulres`'s def must be `mul` on the
                // same multiplicands, and the value must still be live
                // here. Scan back for the def; the fused `adds rd,
                // mulres, c` reads `(mulres, c)` instead of `(a, b, c)`.
                let madd = self.insts[iix.index()].madd_mul_operands().and_then(|(rn, rm, ra)| {
                    let mut back = k;
                    while back > 0 {
                        back -= 1;
                        let InstOrEdit::Inst(bix) = items[back] else {
                            break;
                        };
                        if squashed[bix.index()] {
                            break;
                        }
                        if let Some(mrd) = self.insts[bix.index()].mul_def_with_operands(rn, rm) {
                            // Between the mul and the madd nothing may
                            // redefine the product or the inputs.
                            let clean = items[back + 1..k].iter().all(|it| {
                                let InstOrEdit::Inst(gix) = it else { return false };
                                !preg_ops[gix.index()]
                                    .1
                                    .iter()
                                    .any(|r| r == &mrd || r == &rn || r == &rm || r == &ra)
                            });
                            return clean.then_some((mrd, ra));
                        }
                        // A redefine of a multiplicand means an earlier
                        // `mul` can no longer be the product's def.
                        let (_, bd) = &preg_ops[bix.index()];
                        if bd.iter().any(|r| r == &rn || r == &rm) {
                            break;
                        }
                    }
                    None
                });
                // The regs the fused inst reads — the gap to the flag
                // user must not redefine them, and `rd` must not be one
                // (the flag-setting form's compare reads it otherwise).
                let gap_uses: SmallVec<[Reg; 4]> = match madd {
                    Some((mulres, ra)) => smallvec![mulres, ra],
                    None => au.clone(),
                };
                if ad.iter().any(|r| gap_uses.contains(r)) {
                    continue;
                }
                for j in k + 1..(k + 16).min(items.len()) {
                    let InstOrEdit::Inst(nix) = items[j] else {
                        break;
                    };
                    if squashed[nix.index()] {
                        break;
                    }
                    let fused = match madd {
                        Some((mulres, _)) => self.insts[iix.index()]
                            .flag_twin_madd(&self.insts[nix.index()], mulres),
                        None => self.insts[iix.index()].flag_twin(&self.insts[nix.index()]),
                    };
                    if let Some(fused) = fused {
                        self.insts[iix.index()] = fused;
                        self.insts[nix.index()] = I::gen_nop(0);
                        squashed[nix.index()] = true;
                        break;
                    }
                    let (_, gd) = &preg_ops[nix.index()];
                    if !self.insts[nix.index()].nzcv_free()
                        || gd.iter().any(|r| gap_uses.contains(r))
                    {
                        break;
                    }
                }
            }

            // PLIRON (`PLIRON_CSETBR=1`, opt-in): a materialized flag
            // consumed only by a branch — the shape `uadd_overflow` +
            // `brif` leaves (`adds; cset of,hs; tst of,#0xff; b.ne`,
            // ISel can't look through a multi-result def) — collapses
            // to `b.cc`: the cset froze the flags at its position, so
            // deleting the zero-test and the cset leaves the branch
            // testing the flag `of` sampled — as long as nothing else
            // on (cset, branch) writes nzcv and the materialized bool
            // isn't redefined. Two arm shapes:
            //   `cset f,cc; tst/cmp f; b.{ne,eq}` → `b.cc` (the `tst`
            //   is itself a flag write — the fuse works by *removing*
            //   it, which makes the flag the cset sampled the one the
            //   branch tests)
            //   `cset f,cc; cbz/cbnz f` → `b.cc` (direct reg test)
            // Regalloc edge moves are flag-free and may sit in either
            // gap. When `f` has no other use (inst operands +
            // block-param `edit_vregs`), the cset dies too.
            static CSETBR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *CSETBR.get_or_init(|| pliron_mode("PLIRON_CSETBR", 1) != 0) {
                let mut vuse: Option<FxHashMap<usize, u32>> = None;
                for k in 0..items.len() {
                    let InstOrEdit::Inst(bix) = items[k] else {
                        continue;
                    };
                    if squashed[bix.index()] {
                        continue;
                    }
                    // (cset-ix, fused branch, zero-test-ix to kill)
                    let mut hit: Option<(InsnIndex, I, Option<InsnIndex>)> = None;
                    'find: {
                        if let Some(rn) = self.insts[bix.index()].flag_tested_reg() {
                            // Direct arm: `rn`'s def must be the cset.
                            for j in (k.saturating_sub(15)..k).rev() {
                                match items[j] {
                                    InstOrEdit::Inst(cix) => {
                                        if squashed[cix.index()] {
                                            break;
                                        }
                                        if preg_ops[cix.index()].1.iter().any(|r| *r == rn) {
                                            hit = self.insts[bix.index()]
                                                .flag_test_on_cset(&self.insts[cix.index()])
                                                .map(|f| (cix, f, None));
                                            break;
                                        }
                                        if !self.insts[cix.index()].nzcv_free() {
                                            break;
                                        }
                                    }
                                    // A move writes no flags; one that
                                    // writes `rn` is its def.
                                    InstOrEdit::Edit(Edit::Move { to, .. }) => {
                                        if to.as_reg() == rn.to_real_reg().map(PReg::from)
                                        {
                                            break;
                                        }
                                    }
                                }
                            }
                            break 'find;
                        }
                        if !self.insts[bix.index()].flag_cc_branch() {
                            break 'find;
                        }
                        // Indirect arm: the branch's flag producer is
                        // the first flag-touching inst going back; it
                        // must be a zero-test of the cset's result.
                        let mut s = None;
                        for j in (k.saturating_sub(15)..k).rev() {
                            match items[j] {
                                InstOrEdit::Inst(cix) => {
                                    if squashed[cix.index()] {
                                        break;
                                    }
                                    if self.insts[cix.index()].nzcv_free() {
                                        continue;
                                    }
                                    s = Some((j, cix));
                                    break;
                                }
                                InstOrEdit::Edit(Edit::Move { .. }) => {}
                            }
                        }
                        let Some((sj, six)) = s else {
                            break 'find;
                        };
                        let Some(zr) = self.insts[six.index()].flag_zero_test() else {
                            break 'find;
                        };
                        // `zr`'s def must be the cset; the gap must be
                        // flag-clean (a writer would change what the
                        // branch inherits once the test is removed).
                        for j in (sj.saturating_sub(15)..sj).rev() {
                            match items[j] {
                                InstOrEdit::Inst(cix) => {
                                    if squashed[cix.index()] {
                                        break;
                                    }
                                    if preg_ops[cix.index()].1.iter().any(|r| *r == zr) {
                                        hit = self.insts[bix.index()]
                                            .flag_branch_cset_fuse(
                                                &self.insts[six.index()],
                                                &self.insts[cix.index()],
                                            )
                                            .map(|f| (cix, f, Some(six)));
                                        break;
                                    }
                                    if !self.insts[cix.index()].nzcv_free() {
                                        break;
                                    }
                                }
                                InstOrEdit::Edit(Edit::Move { to, .. }) => {
                                    if to.as_reg() == zr.to_real_reg().map(PReg::from) {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let Some((cix, fused, zero_test)) = hit else {
                        continue;
                    };
                    self.insts[bix.index()] = fused;
                    if let Some(six) = zero_test {
                        self.insts[six.index()] = I::gen_nop(0);
                        squashed[six.index()] = true;
                    }
                    // Kill the cset too when the branch was its last
                    // use (inst operands + edit move sources).
                    let counts = vuse.get_or_insert_with(|| {
                        let mut m: FxHashMap<usize, u32> = FxHashMap::default();
                        for op in &self.operands {
                            if op.kind() == OperandKind::Use {
                                *m.entry(op.vreg().vreg()).or_default() += 1;
                            }
                        }
                        for ev in &regalloc.edit_vregs {
                            if let Some(v) = ev {
                                *m.entry(v.vreg()).or_default() += 1;
                            }
                        }
                        m
                    });
                    let dead = self
                        .inst_operands(cix)
                        .iter()
                        .find(|o| o.kind() == OperandKind::Def)
                        .is_some_and(|o| counts.get(&o.vreg().vreg()).copied() == Some(1));
                    if dead {
                        self.insts[cix.index()] = I::gen_nop(0);
                        squashed[cix.index()] = true;
                    }
                }
            }

            // Pair fusion (e.g. `ldp`/`stp`): the partner must follow
            // with no regalloc edit between them — a move there could
            // clobber either inst's registers. A gap of pure-ALU insts
            // is also fine: the fused inst can emit at either end of
            // the gap as long as no gap inst touches a register the
            // pair touches, reads one it defines, or (partner-up) is
            // read by the partner after this inst's defs land.
            static NO_FUSE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let no_fuse = *NO_FUSE.get_or_init(|| {
                std::env::var("PLIRON_NO_PAIRSTFUSE").map_or(false, |v| v == "1")
            });
            for k in 0..items.len() {
                if no_fuse {
                    break;
                }
                let InstOrEdit::Inst(iix) = items[k] else {
                    continue;
                };
                if squashed[iix.index()] {
                    continue;
                }
                let mut j = k + 1;
                let mut gap: SmallVec<[InsnIndex; 8]> = smallvec![];
                'fuse: loop {
                    let Some(&InstOrEdit::Inst(nix)) = items.get(j) else {
                        break;
                    };
                    if squashed[nix.index()] {
                        break;
                    }
                    if let Some(fused) = self.insts[iix.index()]
                        .fuse_with_next(&self.insts[nix.index()], &state)
                    {
                        if gap.is_empty() {
                            // The partner still can't read this inst's
                            // defs: the fused pair samples every operand
                            // before either def lands. Two distinct vregs
                            // may share the partner's base preg with this
                            // inst's dest (e.g. `ldr x0,[x0]` then
                            // `ldr x1,[x0+8]` after regalloc reuses x0) —
                            // `ldp x0,x1,[x0]` would read the pre-load
                            // value for the second address.
                            let (_, pd) = &preg_ops[iix.index()];
                            let (pu2, _) = &preg_ops[nix.index()];
                            if !pu2.iter().any(|r| pd.contains(r)) {
                                // Union the partner's operand sets onto
                                // the surviving slot — the fused pair
                                // defines rt2 as well, and the post-index
                                // sweep must see that def.
                                let (u2, d2) = preg_ops[nix.index()].clone();
                                let (u, d) = &mut preg_ops[iix.index()];
                                for r in u2 {
                                    if !u.contains(&r) {
                                        u.push(r);
                                    }
                                }
                                for r in d2 {
                                    if !d.contains(&r) {
                                        d.push(r);
                                    }
                                }
                                self.insts[iix.index()] = fused;
                                self.insts[nix.index()] = I::gen_nop(0);
                                squashed[nix.index()] = true;
                            }
                            break 'fuse;
                        }
                        // Two placements: the pair can emit early at
                        // iix's slot (partner moves up) or late at
                        // nix's slot (this inst moves down). The
                        // typical demand-lowered order `fmul; str`
                        // needs the down placement — the partner's
                        // producers sit in the gap.
                        let (pu, pd) = &preg_ops[iix.index()];
                        let (pu2, pd2) = &preg_ops[nix.index()];
                        // Partner up: no gap inst may write a reg the
                        // partner touches, nor read one the partner
                        // defines. The partner also can't read this
                        // inst's defs — pair operands are read before
                        // either def lands.
                        let ok_up = !pu2.iter().any(|r| pd.contains(r))
                            && gap.iter().all(|&b| {
                                let (bu, bd) = &preg_ops[b.index()];
                                !bd.iter().any(|r| {
                                    pu2.contains(r) || pd2.contains(r)
                                }) && !bu.iter().any(|r| pd2.contains(r))
                            });
                        // This inst down: no gap inst may write a reg
                        // this inst touches, nor read one this inst
                        // defines — and the partner may not read this
                        // inst's defs either.
                        let ok_down = !pu2.iter().any(|r| pd.contains(r))
                            && gap.iter().all(|&b| {
                                let (bu, bd) = &preg_ops[b.index()];
                                !bd.iter().any(|r| {
                                    pu.contains(r) || pd.contains(r)
                                }) && !bu.iter().any(|r| pd.contains(r))
                            });
                        if ok_down {
                            // Union operand sets onto the surviving
                            // slot so the post-index sweep sees the
                            // pair's full register footprint: partner
                            // uses as uses, partner defs (e.g. the pair's
                            // rt2) as defs.
                            let (u, d) = preg_ops[iix.index()].clone();
                            let (u2, d2) = &mut preg_ops[nix.index()];
                            for r in u {
                                if !u2.contains(&r) {
                                    u2.push(r);
                                }
                            }
                            for r in d {
                                if !d2.contains(&r) {
                                    d2.push(r);
                                }
                            }
                            self.insts[iix.index()] = I::gen_nop(0);
                            self.insts[nix.index()] = fused;
                            squashed[iix.index()] = true;
                        } else if ok_up {
                            let (u2, d2) = preg_ops[nix.index()].clone();
                            let (u, d) = &mut preg_ops[iix.index()];
                            for r in u2 {
                                if !u.contains(&r) {
                                    u.push(r);
                                }
                            }
                            for r in d2 {
                                if !d.contains(&r) {
                                    d.push(r);
                                }
                            }
                            self.insts[iix.index()] = fused;
                            self.insts[nix.index()] = I::gen_nop(0);
                            squashed[nix.index()] = true;
                        }
                        break 'fuse;
                    }
                    if !self.insts[nix.index()].pair_fusion_crossable() {
                        break;
                    }
                    gap.push(nix);
                    j += 1;
                    if gap.len() > 8 {
                        break;
                    }
                }
            }

            // Post-index rewrite: a run of loads/stores on one base at
            // successive offsets, followed by `add base, base, #C`,
            // folds the pointer bump into post-indexed writebacks —
            // each access keeps its address since `wb_i = o_{i+1} - o_i`
            // telescopes, the last taking `C - o_n` — and the add is
            // deleted. Between the first access and the add, the base
            // may only be read by chain members (their offsets anchor
            // the writeback chain) and written by the add itself.
            for i in 0..items.len() {
                if no_fuse {
                    break;
                }
                let InstOrEdit::Inst(iix) = items[i] else {
                    continue;
                };
                if squashed[iix.index()] {
                    continue;
                }
                let Some((base, off, ty)) = self.insts[iix.index()].mem_signed_offset()
                else {
                    continue;
                };
                // Post-indexed access is always `[base]` — the chain
                // must start at offset 0.
                if off != 0 {
                    continue;
                }
                // An access that writes its own base reg is legal with
                // a plain offset, but post-index writeback with
                // `Rn ∈ {Rt, Rt2}` is unpredictable — leave it alone.
                if preg_ops[iix.index()].1.iter().any(|r| *r == base) {
                    continue;
                }
                let mut chain: SmallVec<[(InsnIndex, i64, Type); 8]> =
                    smallvec![(iix, off, ty)];
                let mut add_ix = None;
                let mut j = i + 1;
                let mut budget = 64;
                while j < items.len() && budget > 0 {
                    match items[j] {
                        InstOrEdit::Edit(Edit::Move { from, to }) => {
                            let base_p = base.to_real_reg().map(PReg::from);
                            if from.as_reg() == base_p || to.as_reg() == base_p {
                                break;
                            }
                        }
                        InstOrEdit::Inst(jix) => {
                            if squashed[jix.index()] {
                                j += 1;
                                continue;
                            }
                            let (uses, defs) = &preg_ops[jix.index()];
                            if defs.iter().any(|r| *r == base) {
                                if let Some((r, _)) =
                                    self.insts[jix.index()].self_add_imm()
                                    && r == base
                                {
                                    add_ix = Some(jix);
                                }
                                break;
                            }
                            if uses.iter().any(|r| *r == base) {
                                match self.insts[jix.index()].mem_signed_offset() {
                                    Some((r, o, ty)) if r == base => {
                                        chain.push((jix, o, ty));
                                    }
                                    _ => break,
                                }
                            }
                        }
                    }
                    j += 1;
                    budget -= 1;
                }
                let Some(add_ix) = add_ix else { continue };
                let Some((_, c)) = self.insts[add_ix.index()].self_add_imm()
                else {
                    continue;
                };
                let n = chain.len();
                // PLIRON: one writeback per chain (`PLIRON_POSTIDX_ONEWB=0`
                // restores the telescoping chain). Telescoping writebacks (`str [b], #4; str [b],
                // #4; str [b], #4; str [b], #8`) make every access's
                // address wait on the previous access's writeback, so a
                // loop storing a 20-byte struct per iteration (brotli's
                // `BrotliInitZopfliNodes`) carries a 4-cycle recurrence
                // through the base where the `add` it replaced cost one.
                // Instead the last offset-0 member `k` takes the whole
                // bump `#C` and the members after it are re-addressed to
                // `[base + (o_m - C)]` (`stur`), as LLVM's loop-strength
                // reduction lays the same loop out; members before `k`
                // keep their offsets. Refused (the `add` stays) when a
                // re-addressed offset does not encode.
                static ONE_WB: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let one_wb = *ONE_WB.get_or_init(|| {
                    std::env::var("PLIRON_POSTIDX_ONEWB").map_or(true, |v| v != "0")
                });
                if one_wb {
                    let Some(k) = chain.iter().rposition(|&(_, o, _)| o == 0) else {
                        continue;
                    };
                    let kix = chain[k].0;
                    if preg_ops[kix.index()].1.iter().any(|r| *r == base) {
                        continue;
                    }
                    if !self.insts[kix.index()].post_index_imm_ok(c) {
                        continue;
                    }
                    if chain[k + 1..]
                        .iter()
                        .any(|&(ix, o, _)| !self.insts[ix.index()].mem_offset_ok(o - c))
                    {
                        continue;
                    }
                    if c != 0 {
                        self.insts[kix.index()].set_post_index(c);
                        preg_ops[kix.index()].1.push(base);
                        for &(ix, o, _) in &chain[k + 1..] {
                            self.insts[ix.index()].set_mem_offset(o - c);
                        }
                    }
                    self.insts[add_ix.index()] = I::gen_nop(0);
                    squashed[add_ix.index()] = true;
                    continue;
                }
                let mut wbs: SmallVec<[i64; 8]> = SmallVec::new();
                for m in 0..n {
                    let next = if m + 1 < n { chain[m + 1].1 } else { c };
                    let wb = next - chain[m].1;
                    if !self.insts[chain[m].0.index()].post_index_imm_ok(wb) {
                        wbs.clear();
                        break;
                    }
                    wbs.push(wb);
                }
                if wbs.len() != n {
                    continue;
                }
                for (m, &(ix, off, _)) in chain.iter().enumerate() {
                    // PLIRON: a zero step at offset 0 (a load and a store at
                    // the base before the bump) is the plain access;
                    // post-index `#0` would only add a writeback. Only at
                    // offset 0: the chain's offsets are from the original
                    // base, which the writebacks before `m` have already
                    // advanced by `off` (cmp3 caught `off != 0`).
                    if wbs[m] == 0 && off == 0 {
                        continue;
                    }
                    self.insts[ix.index()].set_post_index(wbs[m]);
                    preg_ops[ix.index()].1.push(base);
                }
                self.insts[add_ix.index()] = I::gen_nop(0);
                squashed[add_ix.index()] = true;
            }

            // PLIRON (`PLIRON_POSTIDXNEG=1`, opt-in): re-address the
            // single memory use of `sub tmp, base, #C` as
            // `[base + (off - C)]` and delete the subtraction. This is
            // the post-index sweep's out-of-block residue: once the
            // writeback has made `base` the post-bump pointer, a field
            // access behind it is materialized as exactly this `sub`;
            // LLVM uses a negative-offset `ldur`/`stur` instead. The
            // result vreg must have exactly one use in the whole
            // function (instruction operands plus branch arguments and
            // edge moves), so deleting the subtraction cannot strand a
            // live-out or a second consumer. The gap scan is conservative
            // about either input being redefined, calls (whose implicit
            // clobbers are not in `preg_ops`), and regalloc moves. The
            // target access is a plain signed/unsigned-offset access —
            // `mem_signed_offset` never matches a writeback form — so it
            // is never the writeback-defining instruction itself.
            static POSTIDXNEG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *POSTIDXNEG
                .get_or_init(|| std::env::var("PLIRON_POSTIDXNEG").as_deref() == Ok("1"))
            {
                for k in 0..items.len() {
                    let InstOrEdit::Inst(six) = items[k] else {
                        continue;
                    };
                    if squashed[six.index()] {
                        continue;
                    }
                    let Some((tmp, base, subimm)) = self.insts[six.index()].sub_imm()
                    else {
                        continue;
                    };
                    let Some(def_v) = self
                        .inst_operands(six)
                        .iter()
                        .find(|o| o.kind() == OperandKind::Def)
                        .map(|o| o.vreg().vreg())
                    else {
                        continue;
                    };
                    let counts = postidxneg_vuse.get_or_insert_with(|| {
                        let mut m: FxHashMap<usize, u32> = FxHashMap::default();
                        for op in &self.operands {
                            if op.kind() == OperandKind::Use {
                                *m.entry(op.vreg().vreg()).or_default() += 1;
                            }
                        }
                        for ev in &regalloc.edit_vregs {
                            if let Some(v) = ev {
                                *m.entry(v.vreg()).or_default() += 1;
                            }
                        }
                        // Branch blockparam arguments are uses too, but
                        // are not instruction operands in regalloc2's
                        // model. Counting them twice when an edge move
                        // also names the same source is conservative
                        // (it can only make the rewrite refuse).
                        for b in 0..self.num_blocks() {
                            let block = BlockIndex::new(b);
                            let term = self.block_insns(block).last();
                            if !self.is_branch(term) {
                                continue;
                            }
                            for s in 0..self.block_succs(block).len() {
                                for a in self.branch_blockparams(block, term, s) {
                                    *m.entry(a.vreg()).or_default() += 1;
                                }
                            }
                        }
                        m
                    });
                    if counts.get(&def_v).copied() != Some(1) {
                        continue;
                    }
                    let tmp_p = tmp.to_real_reg().map(PReg::from);
                    let base_p = base.to_real_reg().map(PReg::from);
                    let mut hit = None;
                    let mut budget = 64;
                    for j in k + 1..items.len() {
                        if budget == 0 {
                            break;
                        }
                        budget -= 1;
                        match items[j] {
                            InstOrEdit::Edit(Edit::Move { from, to }) => {
                                if to.as_reg() == tmp_p
                                    || to.as_reg() == base_p
                                    || from.as_reg() == tmp_p
                                {
                                    break;
                                }
                            }
                            InstOrEdit::Inst(mix) => {
                                if squashed[mix.index()] {
                                    continue;
                                }
                                let uses_def_v = self.inst_operands(mix).iter().any(|o| {
                                    o.kind() == OperandKind::Use && o.vreg().vreg() == def_v
                                });
                                if uses_def_v {
                                    if let Some((mb, off, _)) =
                                        self.insts[mix.index()].mem_signed_offset()
                                        && mb == tmp
                                        && let Some(newoff) = off.checked_sub(subimm)
                                        && self.insts[mix.index()].mem_offset_ok(newoff)
                                    {
                                        hit = Some((mix, newoff));
                                    }
                                    break;
                                }
                                let (uses, defs) = &preg_ops[mix.index()];
                                if defs.iter().any(|r| *r == tmp || *r == base)
                                    || uses.iter().any(|r| *r == tmp)
                                    || self.insts[mix.index()].call_type() != CallType::None
                                    || self.insts[mix.index()].is_term() != MachTerminator::None
                                {
                                    break;
                                }
                            }
                        }
                    }
                    let Some((mix, newoff)) = hit else {
                        continue;
                    };
                    self.insts[mix.index()].set_mem_base_offset(base, newoff);
                    for r in &mut preg_ops[mix.index()].0 {
                        if *r == tmp {
                            *r = base;
                        }
                    }
                    self.insts[six.index()] = I::gen_nop(0);
                    squashed[six.index()] = true;
                }
            }

            t_fuse += ti.elapsed();
            // PLIRON: code follows this block, so a call that cannot
            // return needs no trap after it (`TrapCode::NORETURN_CALL`).
            // PLIRON (`PLIRON_DEADCONST`, default on, `=0` off): a constant or
            // address definition whose register nothing reads before it is
            // overwritten is not emitted. A spilled constant is
            // rematerialized at every reload and its spill store is dropped
            // (`dead_slots`), which leaves the definition itself dead:
            // pulldown-cmark's `parse_block` ran `mov x22, #0x12; mov x22,
            // #0x19` and a dozen such pairs on every call. Backward liveness
            // of physical registers over the block's instructions and edits
            // (every register live at the block's end); a spill into a dead
            // slot reads nothing, a rematerialized reload writes its
            // register.
            if let Some(m) = &remat_def
                && deadconst_on()
            {
                let mut live = [!0u64; 4];
                let bit = |r: regalloc2::PReg| (r.index() / 64, 1u64 << (r.index() % 64));
                for it in items.iter().rev() {
                    match it {
                        InstOrEdit::Edit(Edit::Move { from, to }) => {
                            if from.is_reg() && to.as_stack().is_some_and(|sl| dead_slots.contains(&sl.index())) {
                                continue;
                            }
                            if let Some(r) = to.as_reg() {
                                let (w, b) = bit(r);
                                live[w] &= !b;
                            }
                            if let Some(r) = from.as_reg() {
                                let (w, b) = bit(r);
                                live[w] |= b;
                            }
                        }
                        InstOrEdit::Inst(iix) => {
                            let ops = &self.operands[self.operand_ranges.get(iix.index())];
                            let allocs = regalloc.inst_allocs(*iix);
                            if let ([op], [a]) = (ops, allocs)
                                && op.kind() == regalloc2::OperandKind::Def
                                && m.get(&op.vreg().vreg()) == Some(&iix.index())
                                && !squashed[iix.index()]
                                && let Some(r) = a.as_reg()
                            {
                                let (w, b) = bit(r);
                                if live[w] & b == 0 {
                                    squashed[iix.index()] = true;
                                }
                                live[w] &= !b;
                                continue;
                            }
                            for (op, a) in ops.iter().zip(allocs) {
                                if op.kind() == regalloc2::OperandKind::Def
                                    && let Some(r) = a.as_reg()
                                {
                                    let (w, b) = bit(r);
                                    live[w] &= !b;
                                }
                            }
                            if let Some(cl) = self.clobbers.get(iix) {
                                for r in *cl {
                                    let (w, b) = bit(r);
                                    live[w] &= !b;
                                }
                            }
                            for (op, a) in ops.iter().zip(allocs) {
                                if op.kind() == regalloc2::OperandKind::Use
                                    && let Some(r) = a.as_reg()
                                {
                                    let (w, b) = bit(r);
                                    live[w] |= b;
                                }
                            }
                        }
                    }
                }
            }
            // PLIRON TAILDUP: this block ends `b T` with T a duplicable
            // body — drop the jump and replay T's items inline; the
            // copy's own `b` then carries the edge. `td_copy_start`
            // marks the tail of `items` as copies so `inst_offsets`
            // keeps recording T's insts at T's own site (they emit
            // there for T's other preds). Skipped for cold blocks —
            // duplicating into a cold path is size for nothing — and
            // for a `b` to the next block in emission order, which
            // MachBuffer already folds for free.
            let mut td_copy_start = usize::MAX;
            if !td_items.is_empty() && !self.block_order.is_cold(block) {
                let dbg = std::env::var_os("PLIRON_TAILDUP_DBG").is_some();
                if let Some(&InstOrEdit::Inst(jix)) = items.last() {
                    if let Some(tl) = self.insts[jix.index()].uncond_br_target() {
                        let succs = self.block_succs(block);
                        if succs.len() == 1 && tl == MachLabel::from_block(succs[0]) {
                            tdp += 1;
                            let t = succs[0].index();
                            if dbg && t < td_items.len() {
                                let r = self.block_ranges.get(t);
                                eprintln!(
                                    "TD b{} -> b{}: next={:?} len={} term={:?} succs={} merged={} cdup={} ok={} [{}]",
                                    block.index(),
                                    t,
                                    final_order.get(oi + 1),
                                    r.len(),
                                    if r.len() > 0 {
                                        self.insts[r.end - 1].is_term()
                                    } else {
                                        MachTerminator::None
                                    },
                                    self.block_succs(succs[0]).len(),
                                    merged[t],
                                    canon_dups[t].len(),
                                    td_items[t].is_some(),
                                    crate::PLIRON_FN_NAME.with(|s| s.borrow().clone())
                                );
                            }
                        }
                    }
                }
                let copy = if let Some(&InstOrEdit::Inst(jix)) = items.last() {
                    self.insts[jix.index()].uncond_br_target().and_then(|tl| {
                        let succs = self.block_succs(block);
                        (succs.len() == 1
                            && tl == MachLabel::from_block(succs[0])
                            && succs[0].index() < td_items.len()
                            && succs[0] != block
                            && final_order.get(oi + 1) != Some(&succs[0]))
                        .then(|| td_items[succs[0].index()].clone())
                        .flatten()
                    })
                } else {
                    None
                };
                // PLIRON TAILDUP_BUDGET: stop splicing once the function's
                // duplicated total reaches the cap.
                let copy = copy.filter(|tits| td_used + tits.len() <= td_budget);
                if let Some(tits) = copy {
                    items.pop();
                    td_copy_start = items.len();
                    td_used += tits.len();
                    items.extend(tits.iter().cloned());
                    td_count += 1;
                    // Apply allocations to spliced instructions unconditionally
                    // before EMITCSE / flags_dead_after / RELOADFOLD inspect
                    // `preg_ops` (previously only done under `SUPPORTS_RELOADFOLD`,
                    // leaving `preg_ops` empty for TAILDUP copies on aarch64 and
                    // when `PLIRON_X64_RELOADFOLD=0`).
                    for it in &items[td_copy_start..] {
                        if let &InstOrEdit::Inst(iix) = it {
                            if !applied[iix.index()] {
                                apply_allocs(&mut self.insts, &mut preg_ops, iix);
                                applied[iix.index()] = true;
                            }
                        }
                    }
                }
            }

            // PLIRON TAILDUP: `block` itself may be a TAILDUP source whose
            // `InstIndex`es are replayed into predecessor blocks; neither
            // spliced copies (`pos >= td_copy_start`) nor the source block
            // may mutate `self.insts[ix]` in place.
            let block_is_td_source = td_items.get(block.index()).is_some_and(Option::is_some);

            // PLIRON X64_RELOADFOLD (`PLIRON_X64_RELOADFOLD=0` off,
            // default on): fold a spill reload into the memory operand of
            // the single instruction it feeds. Nothing between the reload
            // and that instruction may touch the reloaded register or write
            // the slot; the register must be the instruction's only use of
            // that physical register and must be overwritten before any
            // later read. The liveness proof is one reverse scan over the
            // block: 0 means unknown/live-out, 1 means an overwrite comes
            // first, and 2 means a read comes first.
            if reloadfold_enabled {
                let edit_index_of = |e: &Edit| -> Option<usize> {
                    let sz = core::mem::size_of::<(regalloc2::ProgPoint, Edit)>();
                    if regalloc.edits.is_empty() || sz == 0 {
                        return None;
                    }
                    let base = regalloc.edits.as_ptr() as usize;
                    let off = core::mem::offset_of!((regalloc2::ProgPoint, Edit), 1);
                    let at = (e as *const Edit) as usize;
                    let end = base + regalloc.edits.len() * sz;
                    if at < base + off || at >= end {
                        return None;
                    }
                    let rel = at - base - off;
                    (rel % sz == 0).then_some(rel / sz)
                };
                // inst item position -> (reload edit position, preg, spill offset).
                // Collect candidates in one forward scan. `active` holds
                // reloads since the last instruction; every edit invalidates
                // exactly the active reloads whose register it touches or whose
                // slot it writes, so the scan stays linear even when a block
                // edge has a large parallel-move group.
                let mut candidates: FxHashMap<usize, Vec<(usize, PReg, i32)>> =
                    FxHashMap::default();
                let mut active: FxHashMap<usize, (PReg, regalloc2::SpillSlot, i32)> =
                    FxHashMap::default();
                let mut active_order: Vec<usize> = Vec::new();
                let mut by_preg: FxHashMap<PReg, usize> = FxHashMap::default();
                let mut by_slot: FxHashMap<regalloc2::SpillSlot, Vec<usize>> =
                    FxHashMap::default();
                for k in 0..items.len() {
                    match items[k] {
                        InstOrEdit::Inst(iix) => {
                            if !active.is_empty() {
                                if !squashed[iix.index()] {
                                    for edit_pos in active_order.drain(..) {
                                        let Some((rpreg, _, spill_offset)) = active.remove(&edit_pos)
                                        else {
                                            continue;
                                        };
                                        let rreg = Reg::from(rpreg);
                                        let (uses, defs) = &preg_ops[iix.index()];
                                        let rreg_uses =
                                            uses.iter().filter(|r| **r == rreg).count();
                                        if (rreg_uses == 1
                                            || (rreg_uses == 2
                                                && uses.len() == 2
                                                && defs.is_empty()))
                                            && !defs.iter().any(|r| *r == rreg)
                                        {
                                            candidates
                                                .entry(k)
                                                .or_default()
                                                .push((edit_pos, rpreg, spill_offset));
                                        }
                                    }
                                    active.clear();
                                } else {
                                    active.clear();
                                    active_order.clear();
                                }
                                by_preg.clear();
                                by_slot.clear();
                            }
                        }
                        InstOrEdit::Edit(edit @ Edit::Move { from, to }) => {
                            // Invalidate earlier reloads before considering
                            // this edit as a candidate: in execution order it
                            // comes after them.
                            let mut invalid = SmallVec::<[usize; 4]>::new();
                            for p in [from.as_reg(), to.as_reg()].into_iter().flatten() {
                                if let Some(&id) = by_preg.get(&p) {
                                    invalid.push(id);
                                }
                            }
                            if let Some(slot) = to.as_stack()
                                && let Some(ids) = by_slot.get(&slot)
                            {
                                invalid.extend(ids.iter().copied());
                            }
                            for id in invalid {
                                if let Some((rpreg, slot, _)) = active.remove(&id) {
                                    if by_preg.get(&rpreg) == Some(&id) {
                                        by_preg.remove(&rpreg);
                                    }
                                    if let Some(ids) = by_slot.get_mut(&slot)
                                        && let Some(pos) = ids.iter().position(|x| *x == id)
                                    {
                                        ids.swap_remove(pos);
                                    }
                                }
                            }

                            let (Some(slot), Some(rpreg)) = (from.as_stack(), to.as_reg())
                            else {
                                continue;
                            };
                            // A reload that emission would rematerialize is not a
                            // memory reload at all; its slot may be dead or unwritten.
                            if let Some(m) = remat_def.as_ref() {
                                let Some(ei) = edit_index_of(edit) else {
                                    continue;
                                };
                                let edit_vreg = regalloc.edit_vregs.get(ei).copied().flatten();
                                if edit_vreg.and_then(|v| m.get(&v.vreg())).is_some() {
                                    continue;
                                }
                            }
                            let Ok(spill_offset) =
                                i32::try_from(self.abi.get_spillslot_offset(slot))
                            else {
                                continue;
                            };
                            active.insert(k, (rpreg, slot, spill_offset));
                            active_order.push(k);
                            by_preg.insert(rpreg, k);
                            by_slot.entry(slot).or_default().push(k);
                        }
                    }
                }
                if !candidates.is_empty() {
                    let mut dead_after = [0u8; PReg::NUM_INDEX];
                    let has_internal_term = items
                        .iter()
                        .take(items.len().saturating_sub(1))
                        .any(|it| matches!(it, InstOrEdit::Inst(iix) if self.insts[iix.index()].is_term() != MachTerminator::None));
                    if !has_internal_term
                        && let Some(liveout) = reloadfold_liveout.as_ref()
                    {
                        for (i, state) in dead_after.iter_mut().enumerate() {
                            // Not live-out is as good as overwritten-before-
                            // read for this proof. Live-out remains unknown.
                            *state = if liveout[block.index()].contains(PReg::from_index(i)) {
                                0
                            } else {
                                1
                            };
                        }
                    }
                    let mut folded = crate::FxHashSet::default();
                    for pos in (0..items.len()).rev() {
                        match items[pos] {
                            InstOrEdit::Edit(Edit::Move { from: ef, to: et }) => {
                                // A destination overwrite makes the old value
                                // dead; a source read makes it live. Source
                                // wins if both names are the same (a no-op
                                // move still reads in regalloc's model).
                                if let Some(p) = et.as_reg() {
                                    dead_after[p.index()] = 1;
                                }
                                if let Some(p) = ef.as_reg() {
                                    dead_after[p.index()] = 2;
                                }
                            }
                            InstOrEdit::Inst(ix) => {
                                if squashed[ix.index()] {
                                    continue;
                                }
                                // PLIRON: never mutate a TAILDUP-shared
                                // `InstIndex` in place — spliced copies and
                                // the source block share `self.insts[ix]`.
                                if pos < td_copy_start && !block_is_td_source {
                                    if let Some(cands) = candidates.get(&pos) {
                                        for &(edit_pos, rpreg, spill_offset) in cands {
                                            if dead_after[rpreg.index()] == 1
                                                && self.insts[ix.index()].fold_reload_operand(
                                                    Reg::from(rpreg),
                                                    spill_offset,
                                                )
                                            {
                                                folded.insert(edit_pos);
                                            }
                                        }
                                    }
                                }
                                let (uses, defs) = &preg_ops[ix.index()];
                                for r in defs {
                                    if let Some(rr) = r.to_real_reg() {
                                        dead_after[rr.preg().index()] = 1;
                                    }
                                }
                                if let Some(cl) = self.clobbers.get(&ix) {
                                    for p in cl {
                                        dead_after[p.index()] = 1;
                                    }
                                }
                                // Uses are read before defs in a tied
                                // read/write operand, so process them last.
                                for r in uses {
                                    if let Some(rr) = r.to_real_reg() {
                                        dead_after[rr.preg().index()] = 2;
                                    }
                                }
                                // A terminator is a control-flow barrier:
                                // TAILDUP may have spliced the fallthrough
                                // successor into `items`, but an overwrite
                                // there does not cover the terminator's other
                                // successors. Conservatively treat every reg
                                // as live when scanning backwards across it.
                                if self.insts[ix.index()].is_term() != MachTerminator::None
                                    && pos + 1 != items.len()
                                {
                                    for state in &mut dead_after {
                                        // Keep reads (2) and the unknown
                                        // live-out state (0); an overwrite
                                        // on the fallthrough path does not
                                        // cover other successors.
                                        if *state == 1 {
                                            *state = 0;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !folded.is_empty() {
                        if td_copy_start != usize::MAX {
                            td_copy_start -= folded.iter().filter(|&&p| p < td_copy_start).count();
                        }
                        items = items
                            .iter()
                            .enumerate()
                            .filter(|(pos, _)| !folded.contains(pos))
                            .map(|(_, it)| it.clone())
                            .collect();
                    }
                }
            }

            // PLIRON X64_TWOADDR: fold a register-allocation copy feeding
            // a two-address integer instruction into a three-address form
            // (x64 `lea`). The edit stream is immutable, so record item
            // indexes to suppress; the replacement stays at the arithmetic
            // instruction's own item and therefore keeps its srcloc,
            // safepoint and debug-tag handling. The flag scan is bounded:
            // a miss only loses the fold, keeping emission linear.
            static X64_TWOADDR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let twoaddr = *X64_TWOADDR
                .get_or_init(|| std::env::var("PLIRON_X64_TWOADDR").as_deref() != Ok("0"));
            let mut twoaddr_suppressed = Vec::new();
            if twoaddr {
                twoaddr_suppressed = vec![false; items.len()];
                for k in 0..items.len().saturating_sub(1) {
                    // PLIRON: never mutate a TAILDUP-shared `InstIndex` in
                    // place — both spliced copies and the source block share
                    // `self.insts[nix]`.
                    if k + 1 >= td_copy_start || block_is_td_source {
                        continue;
                    }
                    let InstOrEdit::Edit(Edit::Move { from, to }) = items[k] else {
                        continue;
                    };
                    let (Some(from), Some(to)) = (from.as_reg(), to.as_reg()) else {
                        continue;
                    };
                    if from == to {
                        continue;
                    }
                    let Some(&InstOrEdit::Inst(nix)) = items.get(k + 1) else {
                        continue;
                    };
                    if squashed[nix.index()] {
                        continue;
                    }
                    let from_rreg = Reg::from(from);
                    let to_rreg = Writable::from_reg(Reg::from(to));
                    let ty = I::canonical_type_for_rc(from.class());
                    let mv = I::gen_move(to_rreg, from_rreg, ty);
                    let Some(fused) =
                        mv.fuse_ra_move_with_next(&self.insts[nix.index()], &state)
                    else {
                        continue;
                    };

                    let mut live = self.insts[nix.index()].cond_flag_effect().valid;
                    if live == 0 {
                        continue;
                    }
                    let mut flags_dead = false;
                    let mut scanned = 0usize;
                    for item in &items[k + 2..] {
                        scanned += 1;
                        if scanned > 48 {
                            break;
                        }
                        match item {
                            // Register moves, spill stores and reload loads do
                            // not affect x64 flags. Be conservative for all
                            // non-register edits, though: a reload may be
                            // rematerialized into a flag-writing instruction
                            // later in emission.
                            InstOrEdit::Edit(Edit::Move { from, to }) => {
                                if from.as_reg().is_none() || to.as_reg().is_none() {
                                    break;
                                }
                            }
                            InstOrEdit::Inst(ix) => {
                                if squashed[ix.index()] {
                                    continue;
                                }
                                let inst = &self.insts[ix.index()];
                                // No valid implicit flag chain crosses a
                                // return/tail-call or an unconditional branch.
                                if matches!(
                                    inst.is_term(),
                                    MachTerminator::Ret | MachTerminator::RetCall
                                ) || inst.uncond_br_target().is_some()
                                {
                                    flags_dead = true;
                                    break;
                                }
                                let ef = inst.cond_flag_effect();
                                if ef.unknown || (ef.reads & live) != 0 {
                                    break;
                                }
                                live &= !ef.writes;
                                if live == 0 {
                                    flags_dead = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !flags_dead {
                        continue;
                    }
                    self.insts[nix.index()] = fused;
                    twoaddr_suppressed[k] = true;
                }
            }

            // PLIRON (`PLIRON_EDITPAIR_SORT`, default on since 2026-12-25, `=0`
            // off; aarch64): `EDITPAIR` fuses
            // only neighbouring edits, and regalloc2 orders a group of
            // spills around a call by its own bookkeeping: `stur [sp,
            // #0x50]; stur [sp, #0x30]; stur [sp, #0x58]` pairs nothing.
            // A run of consecutive spills (reg -> slot, distinct slots) or
            // of consecutive reloads (slot -> reg, distinct registers)
            // reads nothing another member writes, so any order is the
            // same; sorted by slot, adjacent slots become neighbours.
            // Reg-reg moves end a run, so `twoaddr_suppressed` (which
            // marks only those) keeps its positions; runs stop at
            // `td_copy_start`; runs over `EPSORT_MAX` stay as they are.
            // Before EMITCSE: `mirror_dead` records item positions.
            static EPSORT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let epsort = editpair
                && I::PLIRON_PAIRS_EDITS
                && *EPSORT
                    .get_or_init(|| std::env::var("PLIRON_EDITPAIR_SORT").as_deref() != Ok("0"));
            if epsort {
                pliron_epsort_runs(&mut items, td_copy_start);
            }

            static X64_ZERO_FLAGS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let zero_flags = *X64_ZERO_FLAGS
                .get_or_init(|| std::env::var("PLIRON_X64_ZERO_FLAGS").as_deref() != Ok("0"));

            // PLIRON EMITCSE: see the `out_mirror`/`poison_entry` block
            // above. `items` is final here (EDGEHOIST splices, TAILDUP
            // copies, fold/suppress sets are all decided): seed `mirror`
            // from the sole proven predecessor's exit map, then walk the
            // pre-terminator items — a `slot -> preg` move whose preg
            // already mirrors the slot is suppressed, a `preg -> slot`
            // store of identical content likewise; defs and clobbers
            // kill a preg's fact, a store to a slot kills all mirrors of
            // it. Edits after the first terminator are edge-specific
            // moves or spliced tails, so the scan stops there.
            let mut mirror_dead: crate::FxHashSet<usize> = crate::FxHashSet::default();
            if emitcse {
                let mut mirror: crate::FxHashMap<PReg, regalloc2::SpillSlot> =
                    crate::FxHashMap::default();
                if let [p] = self.block_preds(block) {
                    if canon_dups[block.index()].is_empty()
                        && !poison_entry[block.index()]
                        && sw_block != Some(block)
                        && !self.block_order.is_indirect_branch_target(block)
                        && let Some(m) = &out_mirror[p.index()]
                    {
                        mirror.clone_from(m);
                    }
                }
                'mcse: for (k, it) in items.iter().enumerate() {
                    match it {
                        InstOrEdit::Edit(Edit::Move { from, to }) => {
                            if twoaddr_suppressed.get(k).copied().unwrap_or(false) {
                                continue;
                            }
                            match (
                                from.as_reg(),
                                from.as_stack(),
                                to.as_reg(),
                                to.as_stack(),
                            ) {
                                (_, Some(s), Some(r), _) => {
                                    // A `dead_slots` reload is rematerialized, AND a
                                    // rematerializable vreg may share spill slot `s`
                                    // with a non-remat vreg (so `s` is NOT in
                                    // `dead_slots`). Either way, emission executes
                                    // `rematerialize(r)` instead of reading `s`: it
                                    // must never be dropped as a mirror hit or
                                    // recorded as mirroring `s`.
                                    let is_remat = pliron_emitcse_is_remat_reload(
                                        &self.insts,
                                        regalloc,
                                        remat_def.as_ref(),
                                        it,
                                        r,
                                    );
                                    if dead_slots.contains(&s.index()) || is_remat {
                                        mirror.remove(&r);
                                    } else if mirror.get(&r) == Some(&s) {
                                        mirror_dead.insert(k);
                                    } else {
                                        mirror.insert(r, s);
                                    }
                                }
                                (Some(r), _, _, Some(s)) => {
                                    // A store to `dead_slots` is never emitted, so
                                    // `r` does not mirror `s`.
                                    if dead_slots.contains(&s.index()) {
                                        mirror.retain(|_, v| *v != s);
                                    } else if mirror.get(&r) == Some(&s) {
                                        mirror_dead.insert(k);
                                    } else {
                                        mirror.retain(|_, v| *v != s);
                                        mirror.insert(r, s);
                                    }
                                }
                                (Some(r1), _, Some(r2), _) => {
                                    if let Some(s) = mirror.get(&r1).copied() {
                                        if mirror.get(&r2) == Some(&s) {
                                            mirror_dead.insert(k);
                                        } else {
                                            mirror.insert(r2, s);
                                        }
                                    } else {
                                        mirror.remove(&r2);
                                    }
                                }
                                (_, _, _, Some(s)) => {
                                    mirror.retain(|_, v| *v != s);
                                }
                                _ => {}
                            }
                        }
                        InstOrEdit::Inst(ix) => {
                            // A terminator's own writes run on every
                            // out-edge so they apply below before the
                            // break; the edge-specific edits after it
                            // are not part of the exit state.
                            if !squashed[ix.index()] {
                                debug_assert!(
                                    applied[ix.index()],
                                    "EMITCSE read preg_ops before apply_allocs for {ix:?}"
                                );
                                for r in &preg_ops[ix.index()].1 {
                                    if let Some(ss) = r.to_spillslot() {
                                        // An `Any`-constraint stack def:
                                        // the inst itself writes the slot.
                                        mirror.retain(|_, v| *v != ss);
                                    } else if let Some(rr) = r.to_real_reg() {
                                        mirror.remove(&rr.preg());
                                    }
                                }
                                if let Some(cl) = self.clobbers.get(ix) {
                                    for p in *cl {
                                        mirror.remove(&p);
                                    }
                                }
                            }
                            if self.insts[ix.index()].is_term() != MachTerminator::None {
                                break 'mcse;
                            }
                        }
                    }
                }
                out_mirror[block.index()] = Some(mirror);
            }

            let code_follows = oi + 1 < final_order.len();
            let brange = self.block_ranges.get(block.index());
            let mut k = 0usize;
            while k < items.len() {
                let flags_dead_after = |pos: usize, this_insts: &[I]| -> bool {
                    let mut live: u8 = 0x1f;
                    let mut scanned = 0usize;
                    for j in (pos + 1)..items.len() {
                        scanned += 1;
                        if scanned > 48 {
                            break;
                        }
                        if twoaddr_suppressed.get(j).copied().unwrap_or(false) {
                            continue;
                        }
                        match items[j] {
                            InstOrEdit::Edit(Edit::Move { .. }) => {}
                            InstOrEdit::Inst(jx) => {
                                if squashed[jx.index()] {
                                    continue;
                                }
                                let inst = &this_insts[jx.index()];
                                if matches!(
                                    inst.is_term(),
                                    MachTerminator::Ret | MachTerminator::RetCall
                                ) {
                                    return true;
                                }
                                if inst.uncond_br_target().is_some() {
                                    return !flagx
                                        || (flag_state.get().is_none()
                                            && flag_known.get().0 == 0);
                                }
                                let ef = inst.cond_flag_effect();
                                if ef.unknown || (ef.reads & live) != 0 {
                                    return false;
                                }
                                live &= !ef.writes;
                                if live == 0 {
                                    return true;
                                }
                            }
                        }
                    }
                    false
                };

                // PLIRON (`PLIRON_X64_ALU_ZF_FLAGS`): verify that eliding the
                // `Cmp` at `pos` against a `SetsPartialCmp` producer with
                // `valid_mask` cannot be observed by any later flag reader
                // before all bits outside `valid_mask` (e.g. CF/OF) are
                // overwritten.
                let partial_flags_safe_after =
                    |pos: usize, valid_mask: u8, this_insts: &[I], applied_ref: &[bool]| -> bool {
                        if valid_mask == 0xff {
                            return true;
                        }
                        let valid_all = match items[pos] {
                            InstOrEdit::Inst(i) => this_insts[i.index()].cond_flag_effect().valid,
                            InstOrEdit::Edit(_) => return false,
                        };
                        if valid_all == 0 {
                            return false;
                        }
                        let mut dirty = valid_all & !valid_mask;
                        if dirty == 0 {
                            return true;
                        }
                        for j in (pos + 1)..items.len() {
                            if twoaddr_suppressed.get(j).copied().unwrap_or(false)
                                || mirror_dead.contains(&j)
                            {
                                continue;
                            }
                            match items[j] {
                                InstOrEdit::Edit(_) => {}
                                InstOrEdit::Inst(jx) => {
                                    if squashed[jx.index()] || Some(jx) == skip_jmp {
                                        continue;
                                    }
                                    if !applied_ref[jx.index()] {
                                        return false;
                                    }
                                    let inst = &this_insts[jx.index()];
                                    if inst.is_term() == MachTerminator::Ret {
                                        return true;
                                    }
                                    let Some(reads) = inst.flag_reads_exact() else {
                                        return false;
                                    };
                                    if (reads & dirty) != 0 {
                                        return false;
                                    }
                                    // A conditional branch terminator whose
                                    // condition reads only valid bits ends the
                                    // block cleanly (`flagx` does not propagate
                                    // partial `flag_state` across blocks).
                                    if inst.cond_br_targets().is_some()
                                        && ((j + 1)..items.len())
                                            .all(|m| matches!(items[m], InstOrEdit::Edit(_)))
                                    {
                                        return true;
                                    }
                                    if inst.uncond_br_target().is_some() {
                                        return false;
                                    }
                                    let ef = inst.cond_flag_effect();
                                    if ef.unknown {
                                        return false;
                                    }
                                    dirty &= !ef.writes;
                                    if dirty == 0 {
                                        return true;
                                    }
                                }
                            }
                        }
                        false
                    };

                let has_matching_flagdup_cmp_ahead =
                    |pos: usize,
                     this_insts: &[I],
                     preg_ops_ref: &[(SmallVec<[Reg; 4]>, SmallVec<[Reg; 4]>)],
                     applied_ref: &[bool]|
                     -> bool {
                        if !flagdup || !flagdup_fn_ok {
                            return false;
                        }
                        let Some((key, a, b, valid_mask)) = flag_state.get() else {
                            return false;
                        };
                        let mut scanned = 0usize;
                        for j in (pos + 1)..items.len() {
                            scanned += 1;
                            if scanned > 16 {
                                break;
                            }
                            if twoaddr_suppressed.get(j).copied().unwrap_or(false) {
                                continue;
                            }
                            match items[j] {
                                InstOrEdit::Edit(Edit::Move { to, .. }) => {
                                    if let Some(tp) = to.as_reg()
                                        && (tp == a || tp == b)
                                    {
                                        return false;
                                    }
                                }
                                InstOrEdit::Inst(jx) => {
                                    if squashed[jx.index()] || Some(jx) == skip_jmp {
                                        continue;
                                    }
                                    if !applied_ref[jx.index()]
                                        || this_insts[jx.index()].is_term() == MachTerminator::Ret
                                    {
                                        return false;
                                    }
                                    let ef = this_insts[jx.index()].cond_flag_effect();
                                    if ef.unknown || ef.reads != 0 {
                                        return false;
                                    }
                                    match this_insts[jx.index()].flag_kind() {
                                        FlagKind::Cmp {
                                            key: k2,
                                            a: a2,
                                            b: b2,
                                        } => {
                                            return (k2, a2, b2) == (key, a, b)
                                                && partial_flags_safe_after(
                                                    j,
                                                    valid_mask,
                                                    this_insts,
                                                    applied_ref,
                                                );
                                        }
                                        FlagKind::Neutral => {
                                            if preg_ops_ref[jx.index()].1.iter().any(|d| {
                                                matches!(
                                                    d.to_real_reg(),
                                                    Some(rr)
                                                        if PReg::from(rr) == a
                                                            || PReg::from(rr) == b
                                                )
                                            }) {
                                                return false;
                                            }
                                        }
                                        FlagKind::Other
                                        | FlagKind::SetsCmp { .. }
                                        | FlagKind::SetsPartialCmp { .. } => {
                                            let can_preserve = (zero_flags
                                                && this_insts[jx.index()]
                                                    .flag_clobber_zero_to_mov()
                                                    .is_some_and(|(d2, _)| d2 != a && d2 != b))
                                                || (alu_zf_flags
                                                    && this_insts[jx.index()]
                                                        .flag_clobber_add_to_lea()
                                                        .is_some_and(|(d2, _)| {
                                                            d2 != a && d2 != b
                                                        }));
                                            if !can_preserve {
                                                return false;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        false
                    };

                match items[k].clone() {
                    InstOrEdit::Inst(iix) => {
                        // Squashed by a pair fusion (e.g. `ldp`) below.
                        if squashed[iix.index()] {
                            k += 1;
                            continue;
                        }
                        // PLIRON: an unconditional jump to the following
                        // loop header is dropped; the header's pad emitted
                        // at this block's end carries the fallthrough.
                        if Some(iix) == skip_jmp {
                            k += 1;
                            continue;
                        }
                        // PLIRON: drop a `NORETURN_CALL` trap that sits at
                        // the return address of the call just before it
                        // (no regalloc edit, pad or island in between),
                        // as LLVM's `NoTrapAfterNoreturn` does. When code
                        // follows, the return address lands inside the
                        // next block either way. The last block keeps it
                        // so the return address stays inside the function,
                        // unless `PLIRON_NORETUDF=1` drops it too: DWARF
                        // unwinders look up call sites at `ret_addr - 1`,
                        // which still lands on the `bl`. `keep_tail_trap`
                        // targets (Windows `.pdata`) look up
                        // `begin <= ControlPc < end` instead and always
                        // keep it — a call at the very end leaves its
                        // return address outside the RUNTIME_FUNCTION.
                        static NORETUDF: std::sync::OnceLock<bool> =
                            std::sync::OnceLock::new();
                        if (code_follows
                            || (*NORETUDF.get_or_init(|| pliron_mode("PLIRON_NORETUDF", 1) != 0)
                                && !self.keep_tail_trap))
                            && self.insts[iix.index()].trap_code()
                                == Some(crate::ir::TrapCode::NORETURN_CALL)
                            && iix.index() > brange.start
                            && self.insts[iix.index() - 1].call_type() == CallType::Regular
                            && buffer.last_call_ret_addr() == Some(buffer.cur_offset())
                        {
                            k += 1;
                            continue;
                        }
                        if !self.debug_value_labels.is_empty() {
                            // If we need to produce debug info,
                            // record the offset of each instruction
                            // so that we can translate value-label
                            // ranges to machine-code offsets.

                            // Cold blocks violate monotonicity
                            // assumptions elsewhere (that
                            // instructions in inst-index order are in
                            // order in machine code), so we omit
                            // their offsets here. Value-label range
                            // generation below will skip empty ranges
                            // and ranges with to-offsets of zero.
                            // PLIRON TAILDUP: a spliced copy
                            // (`k >= td_copy_start`) is not the inst's
                            // canonical site — T's own block records it.
                            if !self.block_order.is_cold(block) && k < td_copy_start {
                                inst_offsets[iix.index()] = buffer.cur_offset();
                            }
                        }

                        // Update the srcloc at this point in the buffer.
                        let srcloc = self.srclocs[iix.index()];
                        if cur_srcloc != Some(srcloc) {
                            if cur_srcloc.is_some() {
                                buffer.end_srcloc();
                            }
                            buffer.start_srcloc(srcloc);
                            cur_srcloc = Some(srcloc);
                        }

                        // If this is a safepoint, compute a stack map
                        // and pass it to the emit state.
                        let stack_map_disasm = if self.insts[iix.index()].is_safepoint() {
                            let (user_stack_map, user_stack_map_disasm) = {
                                // The `user_stack_maps` is keyed by reverse
                                // instruction index, so we must flip the
                                // index. We can't put this into a helper method
                                // due to borrowck issues because parts of
                                // `self` are borrowed mutably elsewhere in this
                                // function.
                                let index = iix.to_backwards_insn_index(self.num_insts());
                                let user_stack_map = self.user_stack_maps.remove(&index);
                                let user_stack_map_disasm = if want_disasm {
                                    user_stack_map.as_ref().map(|m| format!("  ; {m:?}"))
                                } else {
                                    None
                                };
                                (user_stack_map, user_stack_map_disasm)
                            };

                            state.pre_safepoint(user_stack_map);

                            user_stack_map_disasm
                        } else {
                            None
                        };

                        // Place debug tags in the emission buffer
                        // either at the offset prior to the
                        // instruction or after the instruction,
                        // depending on whether this is a call. See
                        // the documentation on [`MachDebugTagPos`]
                        // for details on why.
                        let mut debug_tag_disasm = None;
                        let mut place_debug_tags =
                            |this: &VCode<I>, pos: MachDebugTagPos, buffer: &mut MachBuffer<I>| {
                                // As above, translate the forward instruction
                                // index to a backward index for the lookup.
                                let debug_tag_range = {
                                    let index = iix.to_backwards_insn_index(this.num_insts());
                                    this.debug_tags.get(&index)
                                };
                                if let Some(range) = debug_tag_range {
                                    let start = usize::try_from(range.start).unwrap();
                                    let end = usize::try_from(range.end).unwrap();
                                    let tags = &this.debug_tag_pool[start..end];

                                    if want_disasm {
                                        debug_tag_disasm =
                                            Some(format!("  ; ^-- debug @ {pos:?}: {tags:?}"));
                                    }
                                    buffer.push_debug_tags(pos, tags);
                                }
                            };
                        let debug_tag_pos =
                            if self.insts[iix.index()].call_type() == CallType::Regular {
                                MachDebugTagPos::Post
                            } else {
                                MachDebugTagPos::Pre
                            };

                        if debug_tag_pos == MachDebugTagPos::Pre {
                            place_debug_tags(&self, debug_tag_pos, &mut buffer);
                        }

                        // If the instruction we are about to emit is
                        // a return, place an epilogue at this point
                        // (and don't emit the return; the actual
                        // epilogue will contain it).
                        if self.insts[iix.index()].is_term() == MachTerminator::Ret
                            && shrink.as_ref().is_some_and(|(_, full)| !full[block.index()])
                        {
                            // PLIRON: a return before shrink-wrapping's
                            // save point: frame record only, never the
                            // shared (full) epilogue.
                            let epi = if sw_frame.is_some() {
                                self.abi.gen_return_bare()
                            } else {
                                self.abi.gen_epilogue_frame_only()
                            };
                            for inst in &epi {
                                do_emit(inst, &mut disasm, &mut buffer, &mut state);
                            }
                        } else if self.insts[iix.index()].is_term() == MachTerminator::Ret {
                            log::trace!("emitting epilogue");
                            let epi = self.abi.gen_epilogue();
                            // PLIRON: shared epilogue (`PLIRON_EPIMERGE`).
                            let epi_ok = match epimerge {
                                0 => false,
                                1 => {
                                    epi.len() >= 5
                                        || (epi.len() >= 3 && self.block_order.is_cold(block))
                                }
                                // `=4|5`: cold exits only, by cold mark
                                // or a static freq of <= 2% of entry.
                                // `block_freq` absent -> treat as hot
                                // (the `=1` merge set, roughly).
                                4 | 5 => {
                                    (epi.len() >= 2
                                        && (self.block_order.is_cold(block)
                                            || self
                                                .block_freq
                                                .get(block.index())
                                                .copied()
                                                .unwrap_or(1.0)
                                                <= 0.02))
                                        || (epimerge == 5 && epi.len() >= 5)
                                }
                                _ => epi.len() >= 2,
                            };
                            if epi_ok {
                                if epi_site == Some(block) {
                                    // PLIRON `=3`: the hottest `return`
                                    // hosts the shared epilogue and falls
                                    // through to it.
                                    buffer.bind_label(
                                        epi_label.unwrap(),
                                        state.ctrl_plane_mut(),
                                    );
                                    state.on_new_block();
                                    for inst in epi {
                                        do_emit(&inst, &mut disasm, &mut buffer, &mut state);
                                    }
                                } else if let Some(l) = epi_label {
                                    do_emit(&I::gen_jump(l), &mut disasm, &mut buffer, &mut state);
                                } else {
                                    let l = buffer.get_label();
                                    buffer.bind_label(l, state.ctrl_plane_mut());
                                    state.on_new_block();
                                    epi_label = Some(l);
                                    for inst in epi {
                                        do_emit(&inst, &mut disasm, &mut buffer, &mut state);
                                    }
                                }
                            } else {
                                for inst in epi {
                                    do_emit(&inst, &mut disasm, &mut buffer, &mut state);
                                }
                            }
                        } else {
                            if !applied[iix.index()] {
                                let ti = std::time::Instant::now();
                                apply_allocs(&mut self.insts, &mut preg_ops, iix);
                                t_allocs += ti.elapsed();
                                applied[iix.index()] = true;
                            }

                            // PLIRON: a `try_call` into a noreturn callee
                            // whose continuation is a lone `NORETURN_CALL`
                            // trap emits nothing after the call.
                            if code_follows {
                                self.insts[iix.index()].elide_noreturn_continuation();
                            }

                            log::trace!("emitting: {:?}", self.insts[iix.index()]);

                            // PLIRON FLAGX: snapshot the flag state
                            // going into this inst — for the block's
                            // last inst (its terminator) that is the
                            // block-exit state the single-pred
                            // propagation reads — and note a flag
                            // conditional branch for edge polarity.
                            if flagx {
                                inst_entry.set(
                                    flag_state
                                        .get()
                                        .filter(|s| s.3 == 0xff)
                                        .map(|(k, a, b, _)| (k, a, b)),
                                );
                                term_br.set(self.insts[iix.index()].flag_branch());
                            }

                            // Emit the instruction!
                            let mut dead_mov = false;
                            if mcp {
                                if let Some((wd, ws)) = self.insts[iix.index()].is_move() {
                                    let (d, s) = (wd.to_reg(), ws);
                                    match (mcp_key(d), mcp_key(s)) {
                                        // `mov x,x` is a no-op at full
                                        // width (`is_move` only matches
                                        // Size64); emit nothing.
                                        (Some(_), _) if d == s => {
                                            mcp_dead += 1;
                                            dead_mov = true;
                                        }
                                        (Some(dk), Some(sk))
                                            if vclass.contains_key(&dk)
                                                && vclass.get(&dk) == vclass.get(&sk) =>
                                        {
                                            mcp_dead += 1;
                                            dead_mov = true;
                                        }
                                        (Some(dk), sk) => {
                                            let sc = match sk {
                                                Some(sk) => *vclass
                                                    .entry(sk)
                                                    .or_insert_with(|| {
                                                        next_class += 1;
                                                        next_class
                                                    }),
                                                // Source untracked: the dest
                                                // gets a fresh class rather
                                                // than an untracked one.
                                                None => {
                                                    next_class += 1;
                                                    next_class
                                                }
                                            };
                                            vclass.insert(dk, sc);
                                        }
                                        (None, _) => {}
                                    }
                                } else if self.insts[iix.index()].call_type()
                                    != CallType::None
                                {
                                    vclass.clear();
                                } else {
                                    for &d in &preg_ops[iix.index()].1 {
                                        if mcp_key(d).is_some() {
                                            next_class += 1;
                                            vclass.insert(d, next_class);
                                        } else {
                                            vclass.remove(&d);
                                        }
                                    }
                                }
                            }
                            // PLIRON FLAGDUP: a compare/test whose exact
                            // flag state is still tracked is dead. For
                            // flag-preserving insts, additionally drop
                            // the tracked state if they rewrite one of
                            // the compare's operand pregs (`Other` insts
                            // clear it inside `do_emit`; a recorded `Cmp`
                            // is (re)established there on emit).
                            let mut dead_cmp = false;
                            if flagdup && !dead_mov {
                                match self.insts[iix.index()].flag_kind() {
                                    FlagKind::Cmp { key, a, b } => {
                                        // Form gate (`PLIRON_FLAGDUP_FORMS`):
                                        // tag byte low nibble classifies
                                        // reg-reg cmp (1-8) / test (9-c) /
                                        // reg-imm cmp (0x11-0x17) /
                                        // reg-imm test (0x19-0x1c).
                                        let form_bit = match key & 0xff {
                                            0x01..=0x08 => 0x1,
                                            0x09..=0x0c => 0x2,
                                            0x11..=0x17 => 0x4,
                                            _ => 0x8,
                                        };
                                        if flagdup_forms & form_bit != 0
                                            && flagdup_fn_ok
                                            && let Some((sk, sa, sb, vm)) = flag_state.get()
                                            && ((sk, sa, sb) == (key, a, b)
                                                || (cas_flags
                                                    && I::cas_zf_cmp_matches(
                                                        sk, sa, sb, vm, key, a, b,
                                                    )))
                                            && partial_flags_safe_after(
                                                k,
                                                vm,
                                                &self.insts,
                                                &applied,
                                            )
                                        {
                                            let n = FLAGDUP_COUNT.fetch_add(
                                                1,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            if std::env::var("PLIRON_FLAGDUP_TRACE")
                                                .is_ok()
                                            {
                                                eprintln!(
                                                    "FLAGDUP elide #{n} {} block{} iix{}: {}",
                                                    crate::PLIRON_FN_NAME
                                                        .with(|s| s.borrow().clone()),
                                                    block.index(),
                                                    iix.index(),
                                                    self.insts[iix.index()]
                                                        .pretty_print_inst(&mut state)
                                                );
                                            }
                                            let ln = flagdup_local_n.get();
                                            if n < flagdup_bisect && ln < flagdup_local {
                                                flagdup_local_n.set(ln + 1);
                                                dead_cmp = true;
                                            }
                                        }
                                    }
                                    FlagKind::Neutral => {
                                        if let Some((_, a, b, _)) = flag_state.get() {
                                            if preg_ops[iix.index()].1.iter().any(
                                                |d| {
                                                    matches!(
                                                        d.to_real_reg(),
                                                        Some(rr)
                                                            if PReg::from(rr) == a
                                                                || PReg::from(rr) == b
                                                    )
                                                },
                                            ) {
                                                flag_state.set(None);
                                            }
                                        }
                                    }
                                    FlagKind::Other
                                    | FlagKind::SetsCmp { .. }
                                    | FlagKind::SetsPartialCmp { .. } => {}
                                }
                            }
                            // PLIRON FLAGX: a `cmov`-class inst whose
                            // condition the propagated flag bits decide
                            // is a no-op under a false outcome (its
                            // not-taken value is already in place).
                            if flagx && !dead_mov && !dead_cmp {
                                let (km, kv) = flag_known.get();
                                if flagdup_fn_ok
                                    && self.insts[iix.index()].flag_cc_eval(km, kv)
                                        == Some(false)
                                {
                                    if std::env::var("PLIRON_FLAGX_TRACE").is_ok() {
                                        eprintln!(
                                            "FLAGX elide {} block{} iix{}: {}",
                                            crate::PLIRON_FN_NAME
                                                .with(|s| s.borrow().clone()),
                                            block.index(),
                                            iix.index(),
                                            self.insts[iix.index()]
                                                .pretty_print_inst(&mut state)
                                        );
                                    }
                                    dead_cmp = true;
                                }
                            }
                            if !dead_mov && !dead_cmp && zero_reuse {
                                if let Some(p) = self.insts[iix.index()].is_zero_def()
                                    && let Some(b) = zbit(p)
                                    && (zero_gprs & b) != 0
                                    && zero_flags_live
                                {
                                    dead_cmp = true;
                                } else if let Some(p) = self.insts[iix.index()].is_xmm_zero_def()
                                    && let Some(b) = zbit(p)
                                    && (zero_xmms & b) != 0
                                {
                                    dead_cmp = true;
                                }
                            }
                            if !dead_mov && !dead_cmp {
                                let mut alt_zero: Option<I> = None;
                                let mut keep_lea = false;
                                if zero_flags {
                                    if let Some((dst_p, mov_z)) =
                                        self.insts[iix.index()].flag_clobber_zero_to_mov()
                                    {
                                        if let Some((_, a, b, _)) = flag_state.get()
                                            && dst_p != a
                                            && dst_p != b
                                            && has_matching_flagdup_cmp_ahead(
                                                k,
                                                &self.insts,
                                                &preg_ops,
                                                &applied,
                                            )
                                        {
                                            alt_zero = Some(mov_z);
                                        }
                                    } else if let Some(xor_z) =
                                        self.insts[iix.index()].zero_mov_to_flag_clobber()
                                        && !has_matching_flagdup_cmp_ahead(
                                            k,
                                            &self.insts,
                                            &preg_ops,
                                            &applied,
                                        )
                                        && flags_dead_after(k, &self.insts)
                                    {
                                        alt_zero = Some(xor_z);
                                    }
                                }
                                if alt_zero.is_none() && alu_zf_flags {
                                    if let Some((dst_p, lea_inst)) =
                                        self.insts[iix.index()].flag_clobber_add_to_lea()
                                        && let Some((_, a, b, _)) = flag_state.get()
                                        && dst_p != a
                                        && dst_p != b
                                        && has_matching_flagdup_cmp_ahead(
                                            k,
                                            &self.insts,
                                            &preg_ops,
                                            &applied,
                                        )
                                    {
                                        alt_zero = Some(lea_inst);
                                        keep_lea = true;
                                    }
                                }
                                if let Some(ref z) = alt_zero {
                                    let skip_az = zero_reuse
                                        && z.is_zero_def().is_some_and(|p| {
                                            zbit(p).is_some_and(|b| (zero_gprs & b) != 0)
                                                && zero_flags_live
                                        });
                                    if !skip_az {
                                        if keep_lea {
                                            PLIRON_KEEP_LEA.with(|c| c.set(true));
                                        }
                                        do_emit(z, &mut disasm, &mut buffer, &mut state);
                                        if keep_lea {
                                            PLIRON_KEEP_LEA.with(|c| c.set(false));
                                        }
                                    }
                                    if uninit_elide {
                                        for &d in &preg_ops[iix.index()].1 {
                                            if let Some(rr) = d.to_real_reg() {
                                                zclear_reg(
                                                    PReg::from(rr),
                                                    &mut uninit_gprs,
                                                    &mut uninit_xmms,
                                                );
                                            }
                                        }
                                    }
                                    if zero_reuse && !skip_az {
                                        for &d in &preg_ops[iix.index()].1 {
                                            if let Some(rr) = d.to_real_reg() {
                                                zclear_reg(
                                                    PReg::from(rr),
                                                    &mut zero_gprs,
                                                    &mut zero_xmms,
                                                );
                                            }
                                        }
                                        if let Some(p) = z.is_zero_def()
                                            && let Some(b) = zbit(p)
                                        {
                                            zero_gprs |= b;
                                            zero_flags_live = true;
                                        } else {
                                            let ef = z.cond_flag_effect();
                                            if ef.unknown || ef.writes != 0 {
                                                zero_flags_live = false;
                                            }
                                        }
                                    }
                                } else {
                                    let sw_rc = self.insts[iix.index()].is_term()
                                        == MachTerminator::RetCall
                                        && shrink
                                            .as_ref()
                                            .is_some_and(|(_, full)| !full[block.index()]);
                                    if sw_rc {
                                        PLIRON_SW_RETCALL_MODE.with(|c| {
                                            c.set(if sw_frame.is_some() { 2 } else { 1 });
                                        });
                                    }
                                    do_emit(
                                        &self.insts[iix.index()],
                                        &mut disasm,
                                        &mut buffer,
                                        &mut state,
                                    );
                                    if sw_rc {
                                        PLIRON_SW_RETCALL_MODE.with(|c| c.set(0));
                                    }
                                    if uninit_elide {
                                        let inst_ref = &self.insts[iix.index()];
                                        if inst_ref.call_type() != CallType::None
                                            || inst_ref.is_term() != MachTerminator::None
                                            || inst_ref.is_args()
                                        {
                                            uninit_gprs = 0;
                                            uninit_xmms = 0;
                                            uninit_slots.clear();
                                        } else {
                                            for &d in &preg_ops[iix.index()].1 {
                                                if let Some(rr) = d.to_real_reg() {
                                                    zclear_reg(
                                                        PReg::from(rr),
                                                        &mut uninit_gprs,
                                                        &mut uninit_xmms,
                                                    );
                                                }
                                            }
                                            if inst_ref.is_uninit_def() {
                                                for &d in &preg_ops[iix.index()].1 {
                                                    if let Some(rr) = d.to_real_reg() {
                                                        let p = PReg::from(rr);
                                                        if let Some(b) = zbit(p) {
                                                            match p.class() {
                                                                RegClass::Int => uninit_gprs |= b,
                                                                RegClass::Float => uninit_xmms |= b,
                                                                _ => {}
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if zero_reuse {
                                        let inst_ref = &self.insts[iix.index()];
                                        if inst_ref.call_type() != CallType::None
                                            || inst_ref.is_term() != MachTerminator::None
                                            || inst_ref.is_args()
                                        {
                                            zero_gprs = 0;
                                            zero_xmms = 0;
                                            zero_flags_live = false;
                                        } else {
                                            let mut mv_zero = None;
                                            if let Some((wd, ws)) = inst_ref.is_move()
                                                && let (Some(dp), Some(sp)) = (
                                                    wd.to_reg().to_real_reg().map(PReg::from),
                                                    ws.to_real_reg().map(PReg::from),
                                                )
                                                && dp.class() == RegClass::Int
                                                && sp.class() == RegClass::Int
                                                && let (Some(db), Some(sb)) =
                                                    (zbit(dp), zbit(sp))
                                            {
                                                mv_zero = Some((db, (zero_gprs & sb) != 0));
                                            }
                                            for &d in &preg_ops[iix.index()].1 {
                                                if let Some(rr) = d.to_real_reg() {
                                                    zclear_reg(
                                                        PReg::from(rr),
                                                        &mut zero_gprs,
                                                        &mut zero_xmms,
                                                    );
                                                }
                                            }
                                            if let Some((db, is_z)) = mv_zero {
                                                if is_z {
                                                    zero_gprs |= db;
                                                }
                                            } else if let Some(p) = inst_ref.is_zero_def()
                                                && let Some(b) = zbit(p)
                                            {
                                                zero_gprs |= b;
                                                zero_flags_live = true;
                                            } else if let Some(p) = inst_ref.is_xmm_zero_def()
                                                && let Some(b) = zbit(p)
                                            {
                                                zero_xmms |= b;
                                            }
                                            if inst_ref.is_zero_def().is_none() {
                                                let ef = inst_ref.cond_flag_effect();
                                                if ef.unknown || ef.writes != 0 {
                                                    zero_flags_live = false;
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            // Place post-position tags at the instruction's
                            // end, before any island that follows it.
                            if debug_tag_pos == MachDebugTagPos::Post {
                                place_debug_tags(&self, debug_tag_pos, &mut buffer);
                            }
                            emit_island_if_needed(&mut buffer, &mut state);

                            if let Some(stack_map_disasm) = stack_map_disasm {
                                disasm.push_str(&stack_map_disasm);
                                disasm.push('\n');
                            }
                            if let Some(debug_tag_disasm) = debug_tag_disasm {
                                disasm.push_str(&debug_tag_disasm);
                                disasm.push('\n');
                            }
                        }
                    }

                    InstOrEdit::Edit(edit @ Edit::Move { from, to }) => {
                        if twoaddr_suppressed.get(k).copied().unwrap_or(false)
                            || mirror_dead.contains(&k)
                        {
                            k += 1;
                            continue;
                        }
                        if uninit_elide {
                            let src_uninit = match (from.as_reg(), from.as_stack()) {
                                (Some(fr), _) => zbit(fr).is_some_and(|b| match fr.class() {
                                    RegClass::Int => (uninit_gprs & b) != 0,
                                    RegClass::Float => (uninit_xmms & b) != 0,
                                    _ => false,
                                }),
                                (None, Some(sl)) => uninit_slots.contains(&sl.index()),
                                _ => false,
                            };
                            if src_uninit {
                                match (to.as_reg(), to.as_stack()) {
                                    (Some(tr), _) => {
                                        if let Some(b) = zbit(tr) {
                                            match tr.class() {
                                                RegClass::Int => uninit_gprs |= b,
                                                RegClass::Float => uninit_xmms |= b,
                                                _ => {}
                                            }
                                        }
                                    }
                                    (None, Some(sl)) => {
                                        uninit_slots.insert(sl.index());
                                    }
                                    _ => {}
                                }
                                k += 1;
                                continue;
                            }
                            match (to.as_reg(), to.as_stack()) {
                                (Some(tr), _) => {
                                    zclear_reg(tr, &mut uninit_gprs, &mut uninit_xmms)
                                }
                                (None, Some(sl)) => {
                                    uninit_slots.remove(&sl.index());
                                }
                                _ => {}
                            }
                        }
                        // PLIRON FLAGDUP: the edit's destination may
                        // rewrite a tracked compare operand; a stack
                        // (non-reg) destination cannot.
                        if let (Some((_, a, b, _)), Some(preg)) =
                            (flag_state.get(), to.as_reg())
                        {
                            if preg == a || preg == b {
                                flag_state.set(None);
                            }
                        }
                        // PLIRON: a reload of a constant or symbol
                        // address re-executes its definition instead of
                        // the fill (see `remat_def`). Shared by the
                        // edit-pair peek below and the normal path.
                        let remat_inst = |e: &Edit, to: PReg| -> Option<I> {
                            remat_def.as_ref().and_then(|m| {
                                let base = regalloc.edits.as_ptr() as usize;
                                let at = (e as *const Edit) as usize;
                                let sz =
                                    core::mem::size_of::<(regalloc2::ProgPoint, Edit)>();
                                let off =
                                    core::mem::offset_of!((regalloc2::ProgPoint, Edit), 1);
                                let ei = (at - base - off) / sz;
                                let v = regalloc.edit_vregs.get(ei).copied().flatten()?;
                                let &di = m.get(&v.vreg())?;
                                self.insts[di]
                                    .rematerialize(Writable::from_reg(Reg::from(to)))
                            })
                        };
                        // PLIRON (`PLIRON_EDITPAIR`): two consecutive
                        // same-direction spill/reload edits to adjacent
                        // slots fuse into `ldp`/`stp`. Edit items never
                        // reach the inst-level pair fusion above, so
                        // try the generated pair here instead.
                        if editpair {
                            let gen_mem_inst = |e: &Edit| -> Option<I> {
                                let &Edit::Move { from, to } = e;
                                match (from.as_reg(), to.as_reg()) {
                                    (Some(f), None) => {
                                        let slot = to.as_stack().unwrap();
                                        (!dead_slots.contains(&slot.index())).then(|| {
                                            self.abi.gen_spill(slot, RealReg::from(f))
                                        })
                                    }
                                    (None, Some(t)) => {
                                        let slot = from.as_stack().unwrap();
                                        if remat_inst(e, t).is_some() {
                                            return None;
                                        }
                                        Some(self.abi.gen_reload(
                                            Writable::from_reg(RealReg::from(t)),
                                            slot,
                                        ))
                                    }
                                    _ => None,
                                }
                            };
                            if let Some(m1) = gen_mem_inst(edit) {
                                ep_mem += 1;
                                if let Some(&InstOrEdit::Edit(e2)) = items.get(k + 1)
                                    && let Some(m2) = gen_mem_inst(e2)
                                {
                                    ep_next += 1;
                                    let Edit::Move { to: t1, .. } = *edit;
                                    let Edit::Move { to: t2, .. } = *e2;
                                    if t1.is_stack() == t2.is_stack() {
                                        ep_dir += 1;
                                    }
                                    if let Some(fused) = m1.fuse_with_next(&m2, &state) {
                                        ep_fused += 1;
                                        // PLIRON FLAGDUP: the second
                                        // edit's destination may also
                                        // rewrite a tracked compare
                                        // operand (the first was handled
                                        // at the `Edit::Move` arm top).
                                        if let (Some((_, a, b, _)), Some(preg)) =
                                            (flag_state.get(), t2.as_reg())
                                        {
                                            if preg == a || preg == b {
                                                flag_state.set(None);
                                            }
                                        }
                                        if mcp {
                                            // The pair writes both reload
                                            // dests; freshen each so later
                                            // movs don't dedup against a
                                            // stale class.
                                            for e in [edit, e2] {
                                                let Edit::Move { to, .. } = e;
                                                if let Some(t) = to.as_reg() {
                                                    let tr = Reg::from(t);
                                                    if mcp_key(tr).is_some() {
                                                        next_class += 1;
                                                        vclass.insert(
                                                            tr, next_class,
                                                        );
                                                    } else {
                                                        vclass.remove(&tr);
                                                    }
                                                }
                                            }
                                        }
                                        do_emit(&fused, &mut disasm, &mut buffer, &mut state);
                                        if zero_reuse {
                                            for e in [edit, e2] {
                                                let Edit::Move { to, .. } = e;
                                                if let Some(t) = to.as_reg() {
                                                    zclear_reg(t, &mut zero_gprs, &mut zero_xmms);
                                                }
                                            }
                                            let ef = fused.cond_flag_effect();
                                            if ef.unknown || ef.writes != 0 {
                                                zero_flags_live = false;
                                            }
                                        }
                                        k += 2;
                                        continue;
                                    }
                                }
                            }
                        }
                        // Create a move/spill/reload instruction and
                        // immediately emit it.
                        match (from.as_reg(), to.as_reg()) {
                            (Some(from), Some(to)) => {
                                // Reg-to-reg move.
                                ep_r2r += 1;
                                let (srcreg, dstreg) =
                                    (Reg::from(from), Reg::from(to));
                                // regalloc2 emits `from == to` moves
                                // for vreg-metadata continuity; a
                                // same-preg move is a no-op — emit
                                // nothing (the metadata lives in
                                // `edit_vregs`, not the bytes).
                                if from == to {
                                    mcp_dead += 1;
                                } else {
                                    match mcp
                                        .then(|| (mcp_key(dstreg), mcp_key(srcreg)))
                                        .unwrap_or((None, None))
                                    {
                                        (Some(dk), Some(sk))
                                            if vclass.contains_key(&dk)
                                                && vclass.get(&dk) == vclass.get(&sk) =>
                                        {
                                            mcp_dead += 1;
                                        }
                                        (Some(dk), sk) => {
                                            let sc = match sk {
                                                Some(sk) => {
                                                    *vclass.entry(sk).or_insert_with(|| {
                                                        next_class += 1;
                                                        next_class
                                                    })
                                                }
                                                None => {
                                                    next_class += 1;
                                                    next_class
                                                }
                                            };
                                            vclass.insert(dk, sc);
                                            let from_rreg = Reg::from(from);
                                            let to_rreg = Writable::from_reg(Reg::from(to));
                                            debug_assert_eq!(from.class(), to.class());
                                            let ty = I::canonical_type_for_rc(from.class());
                                            let mv = I::gen_move(to_rreg, from_rreg, ty);
                                            do_emit(&mv, &mut disasm, &mut buffer, &mut state);
                                            if zero_reuse {
                                                zclear_reg(to, &mut zero_gprs, &mut zero_xmms);
                                                if from.class() == RegClass::Int
                                                    && to.class() == RegClass::Int
                                                    && let (Some(fb), Some(tb)) =
                                                        (zbit(from), zbit(to))
                                                    && (zero_gprs & fb) != 0
                                                {
                                                    zero_gprs |= tb;
                                                }
                                                let ef = mv.cond_flag_effect();
                                                if ef.unknown || ef.writes != 0 {
                                                    zero_flags_live = false;
                                                }
                                            }
                                        }
                                        _ => {
                                            let from_rreg = Reg::from(from);
                                            let to_rreg = Writable::from_reg(Reg::from(to));
                                            debug_assert_eq!(from.class(), to.class());
                                            let ty = I::canonical_type_for_rc(from.class());
                                            let mv = I::gen_move(to_rreg, from_rreg, ty);
                                            do_emit(&mv, &mut disasm, &mut buffer, &mut state);
                                            if zero_reuse {
                                                zclear_reg(to, &mut zero_gprs, &mut zero_xmms);
                                                if from.class() == RegClass::Int
                                                    && to.class() == RegClass::Int
                                                    && let (Some(fb), Some(tb)) =
                                                        (zbit(from), zbit(to))
                                                    && (zero_gprs & fb) != 0
                                                {
                                                    zero_gprs |= tb;
                                                }
                                                let ef = mv.cond_flag_effect();
                                                if ef.unknown || ef.writes != 0 {
                                                    zero_flags_live = false;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            (Some(from), None) => {
                                // Spill from register to spillslot.
                                let to = to.as_stack().unwrap();
                                if !dead_slots.contains(&to.index()) {
                                    let from_rreg = RealReg::from(from);
                                    let spill = self.abi.gen_spill(to, from_rreg);
                                    do_emit(&spill, &mut disasm, &mut buffer, &mut state);
                                }
                            }
                            (None, Some(to)) => {
                                // Load from spillslot to register.
                                let from = from.as_stack().unwrap();
                                if mcp {
                                    let tr = Reg::from(to);
                                    if mcp_key(tr).is_some() {
                                        next_class += 1;
                                        vclass.insert(tr, next_class);
                                    } else {
                                        vclass.remove(&tr);
                                    }
                                }
                                let to_rreg = Writable::from_reg(RealReg::from(to));
                                if let Some(r) = remat_inst(edit, to) {
                                    let chosen = if zero_flags
                                        && let Some(xor_z) = r.zero_mov_to_flag_clobber()
                                        && !has_matching_flagdup_cmp_ahead(
                                            k,
                                            &self.insts,
                                            &preg_ops,
                                            &applied,
                                        )
                                        && flags_dead_after(k, &self.insts)
                                    {
                                        xor_z
                                    } else {
                                        r
                                    };
                                    let skip_z = zero_reuse
                                        && (chosen.is_zero_def().is_some_and(|p| {
                                            zbit(p).is_some_and(|b| (zero_gprs & b) != 0)
                                                && zero_flags_live
                                        }) || chosen.is_xmm_zero_def().is_some_and(|p| {
                                            zbit(p).is_some_and(|b| (zero_xmms & b) != 0)
                                        }));
                                    if !skip_z {
                                        do_emit(&chosen, &mut disasm, &mut buffer, &mut state);
                                        if uninit_elide
                                            && chosen.is_uninit_def()
                                            && let Some(b) = zbit(to)
                                        {
                                            match to.class() {
                                                RegClass::Int => uninit_gprs |= b,
                                                RegClass::Float => uninit_xmms |= b,
                                                _ => {}
                                            }
                                        }
                                        if zero_reuse {
                                            zclear_reg(to, &mut zero_gprs, &mut zero_xmms);
                                            if let Some(p) = chosen.is_zero_def()
                                                && let Some(b) = zbit(p)
                                            {
                                                zero_gprs |= b;
                                                zero_flags_live = true;
                                            } else if let Some(p) = chosen.is_xmm_zero_def()
                                                && let Some(b) = zbit(p)
                                            {
                                                zero_xmms |= b;
                                            } else {
                                                let ef = chosen.cond_flag_effect();
                                                if ef.unknown || ef.writes != 0 {
                                                    zero_flags_live = false;
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    let reload = self.abi.gen_reload(to_rreg, from);
                                    do_emit(&reload, &mut disasm, &mut buffer, &mut state);
                                    if zero_reuse {
                                        zclear_reg(to, &mut zero_gprs, &mut zero_xmms);
                                        let ef = reload.cond_flag_effect();
                                        if ef.unknown || ef.writes != 0 {
                                            zero_flags_live = false;
                                        }
                                    }
                                }
                            }
                            (None, None) => {
                                panic!("regalloc2 should have eliminated stack-to-stack moves!");
                            }
                        }
                    }
                }
                k += 1;
            }

            if cur_srcloc.is_some() {
                buffer.end_srcloc();
                cur_srcloc = None;
            }

            // PLIRON: for a skipped header jump, land the pad here — the
            // block falls through it to the aligned header label.
            if !cost_nopad && skip_jmp.is_some() {
                // PLIRON_ALIGNFT: this pad sits on the head's
                // fallthrough entry too (the `b` it replaces landed the
                // same way). When the block is inside a loop span the
                // pad costs per trip: `=1` drops it (the head lands
                // unaligned); `=2` covers it with a `b` to the head —
                // one executed instruction on the hot entry, the NOPs
                // become dead bytes, and the head keeps its alignment
                // for the backedge, which binds after the pad.
                let hot = alignft != 0 && loop_span[oi] > 0;
                if alignft == 2 && hot && (buffer.cur_offset() & 15) != 0 {
                    let j =
                        I::gen_jump(MachLabel::from_block(final_order[oi + 1]));
                    j.emit(&mut buffer, &self.emit_info, &mut Default::default());
                }
                if !(alignft == 1 && hot) {
                    while buffer.cur_offset() & 15 != 0 {
                        let pad = 16 - (buffer.cur_offset() & 15) as usize;
                        let nop = I::gen_nop(pad);
                        nop.emit(&mut buffer, &self.emit_info, &mut Default::default());
                    }
                }
            }

            // Insert padding, if configured, to stress the `MachBuffer`'s
            // relocation and island calculations.
            //
            // Padding can get quite large during fuzzing though so place a
            // total cap on it where when a per-function threshold is exceeded
            // the padding is turned back down to zero. This avoids a small-ish
            // test case generating a GB+ memory footprint in Cranelift for
            // example.
            if !bb_padding.is_empty() {
                // The padding bytes go directly into the buffer without
                // passing through `do_emit`, so check the deadline invariant
                // *before* writing them: if the padding would push the
                // worst-case end of an island past any pending deadline,
                // drain pending fixups via an island now. We're between
                // blocks, so no jump-around is needed.
                let padding_len = bb_padding.len() as u32 + I::LabelUse::ALIGN - 1;
                let lookahead = I::worst_case_size() + I::worst_case_island_growth();
                if buffer.island_needed(padding_len + lookahead) {
                    buffer.emit_island(padding_len + lookahead, ctrl_plane);
                }

                buffer.put_data(&bb_padding);
                buffer.align_to(I::LabelUse::ALIGN);
                total_bb_padding += bb_padding.len();
                if total_bb_padding > (150 << 20) {
                    bb_padding = Vec::new();
                }
            }
        }

        debug_assert!(
            self.user_stack_maps.is_empty(),
            "any stack maps should have been consumed by instruction emission, still have: {:#?}",
            self.user_stack_maps,
        );

        // Do any optimizations on branches at tail of buffer, as if we had
        // bound one last label.
        t_loop += t_loop0.elapsed();
        let ti = std::time::Instant::now();
        buffer.optimize_branches(ctrl_plane);
        let t_obr = ti.elapsed();

        // emission state is not needed anymore, move control plane back out
        *ctrl_plane = state.take_ctrl_plane();

        let func_body_len = buffer.cur_offset();
        if want_cost {
            let (mut cost, mut once) = (0.0, 0.0);
            for (k, &(o, f, p0)) in cost_starts.iter().enumerate() {
                let (end, p1) = cost_starts.get(k + 1).map_or((func_body_len, pad_cum), |x| (x.0, x.2));
                let c = f * f64::from(end.saturating_sub(o).saturating_sub(p1.saturating_sub(p0))) / 4.0;
                cost += c;
                // Blocks that run at most once per call (outside loops).
                if f <= 1.0 + 1e-6 {
                    once += c;
                }
            }
            PLIRON_LAST_COST.with(|c| c.set(Some([cost, once])));
        }

        // Create `bb_edges` and final (filtered) `bb_starts`.
        let mut bb_edges = vec![];
        let mut bb_offsets = vec![];
        if flags.machine_code_cfg_info() {
            for block in 0..self.num_blocks() {
                if bb_starts[block].is_none() {
                    // Block was deleted by MachBuffer; skip.
                    continue;
                }
                let from = bb_starts[block].unwrap();

                bb_offsets.push(from);
                // Resolve each `succ` label and add edges.
                let succs = self.block_succs(BlockIndex::new(block));
                for &succ in succs.iter() {
                    let to = buffer.resolve_label_offset(MachLabel::from_block(succ));
                    bb_edges.push((from, to));
                }
            }
        }

        self.monotonize_inst_offsets(&mut inst_offsets[..], func_body_len);
        let value_labels_ranges =
            self.compute_value_labels_ranges(regalloc, &inst_offsets[..], func_body_len);

        // Store metadata about frame layout in the MachBuffer.
        buffer.set_frame_layout(self.abi.frame_slot_metadata());

        // PLIRON: on `keep_tail_trap` targets the function may not end at
        // a call's return address — the `.pdata` entry must contain it.
        // Whichever elision (dead blocks, `code_follows` trap drops)
        // emptied the tail, append the trap opcode so `EndAddress` covers
        // the return address.
        if self.keep_tail_trap
            && buffer.last_call_ret_addr() == Some(buffer.cur_offset())
        {
            buffer.put_data(I::TRAP_OPCODE);
        }

        let ti = std::time::Instant::now();
        let buf = buffer.finish(&self.constants, ctrl_plane);
        let t_fin = ti.elapsed();
        // PLIRON FLAGDUP_TRACE: running elision total (bisect aid).
        if std::env::var("PLIRON_FLAGDUP_TRACE").is_ok() {
            eprintln!(
                "FLAGDUP total {}",
                FLAGDUP_COUNT.load(std::sync::atomic::Ordering::Relaxed)
            );
        }
        if eprof {
            // PLIRON: the Cell counters (upstream 0.138 split-closure
            // adaptation) print through plain shadow bindings.
            let t_inst = t_inst.get();
            let t_island = t_island.get();
            let n_islands = n_islands.get();
            eprintln!(
                "eprof frame={t_frame:?} loop={t_loop:?} items={t_items:?} apply={t_apply:?} fuse={t_fuse:?} inst={t_inst:?} allocs={t_allocs:?} island={t_island:?}({n_islands}) obr={t_obr:?} fin={t_fin:?} ep={ep_mem}/{ep_next}/{ep_dir}/{ep_fused} r2r={ep_r2r} mcp={mcp_dead} td={td_count} tdp={tdp} tda={tda}"
            );
        }

        Ok(EmitResult {
            buffer: buf,
            bb_offsets,
            bb_edges,
            disasm: if want_disasm { Some(disasm) } else { None },
            value_labels_ranges,
        })
    }

    /// PLIRON: the `PLIRON_EDGEMERGE` key of a block that is only regalloc
    /// edits and an operand-less jump: (edits, successor, indirect-target
    /// flag). Two blocks with one key emit the same code. `None` for any
    /// other block, the entry, and loop heads.
    fn edge_merge_key(
        &self,
        regalloc: &regalloc2::Output,
        block: BlockIndex,
        loop_head: &[bool],
        ra_edits_per_block: &[u32],
        allow_inst: bool,
        remat_def: Option<&crate::FxHashMap<usize, usize>>,
    ) -> Option<(EdgeKey, bool)> {
        let bi = block.index();
        if block == self.entry || loop_head[bi] {
            return None;
        }
        let range = self.block_ranges.get(bi);
        if allow_inst {
            if range.len() == 0 || range.len() > 8 {
                return None;
            }
        } else if ra_edits_per_block[bi] == 0 || range.end != range.start + 1 {
            return None;
        }
        let iix = InsnIndex::new(range.end - 1);
        let succs = self.block_succs(block);
        if succs.len() != 1
            || self.insts[iix.index()].is_term() != MachTerminator::Branch
            || !regalloc.inst_allocs(iix).is_empty()
        {
            return None;
        }
        let edit_base = regalloc.edits.as_ptr() as usize;
        let edit_sz = core::mem::size_of::<(regalloc2::ProgPoint, Edit)>();
        let edit_off = core::mem::offset_of!((regalloc2::ProgPoint, Edit), 1);
        let mut items: SmallVec<[EdgeItem; 4]> = smallvec![];
        let mut used_inst = false;
        for it in regalloc.block_insts_and_edits(self, block) {
            match it {
                InstOrEdit::Edit(edit @ Edit::Move { from, to }) => {
                    let remat = if from.is_stack()
                        && let Some(preg) = to.as_reg()
                    {
                        remat_def.and_then(|m| {
                            let at = (edit as *const Edit) as usize;
                            let ei = (at - edit_base - edit_off) / edit_sz;
                            let v = regalloc.edit_vregs.get(ei).copied().flatten()?;
                            let &di = m.get(&v.vreg())?;
                            self.insts[di]
                                .rematerialize(Writable::from_reg(Reg::from(preg)))
                                .is_some()
                                .then_some(di)
                        })
                    } else {
                        None
                    };
                    items.push(EdgeItem::Move(*from, *to, remat));
                }
                InstOrEdit::Inst(i) if i == iix => {}
                InstOrEdit::Inst(i) if allow_inst => {
                    let key = self.insts[i.index()]
                        .pliron_edge_inst_key(regalloc.inst_allocs(i))?;
                    items.push(EdgeItem::Inst(key));
                    used_inst = true;
                }
                _ => return None,
            }
        }
        if items.is_empty() {
            return None;
        }
        Some((
            (items, succs[0], self.block_order.is_indirect_branch_target(block)),
            used_inst,
        ))
    }

    /// PLIRON EDGEHOIST measurement control (`PLIRON_EH_LIVEIN=0`): the
    /// old conservative vreg-based demand analysis, kept verbatim to
    /// A/B the physical may-liveness scan against it. Locations (pregs
    /// or stack slots) that must hold particular values at `b`'s entry —
    /// the set a hoisted edge-block move may not clobber. Walks `b` and
    /// its successors (bounded): every vreg used before its in-block def
    /// reads the location it was in at `b`'s entry, and every edit reads
    /// its source location, so all of those are demanded. A live-in
    /// vreg bound to a successor's param cannot have its entry location
    /// named without whole-function liveness, so the analysis bails
    /// (`None`) — the caller then keeps the edge block.
    fn edgehoist_demanded(
        &self,
        regalloc: &regalloc2::Output,
        b: BlockIndex,
    ) -> Option<crate::FxHashSet<Allocation>> {
        let mut demand = crate::FxHashSet::default();
        let mut work: SmallVec<[BlockIndex; 8]> = smallvec![b];
        let mut seen = crate::FxHashSet::default();
        static EHD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let ehd = *EHD.get_or_init(|| std::env::var("PLIRON_EH_TRACE").is_ok());
        while let Some(x) = work.pop() {
            if !seen.insert(x) || seen.len() > 8 {
                return None;
            }
            let xr = self.block_ranges.get(x.index());
            if xr.len() == 0 {
                return None;
            }
            // `defined` is deliberately per-block: a vreg defined on a
            // parallel path does not mask a live-in use on this one.
            let mut defined: crate::FxHashSet<VReg> = crate::FxHashSet::default();
            for it in regalloc.block_insts_and_edits(self, x) {
                match it {
                    InstOrEdit::Edit(Edit::Move { from, .. }) => {
                        // Any edit in the walk reads a location whose
                        // content at `b`'s entry must be preserved
                        // (conservatively includes edits serving
                        // values defined inside `b`).
                        demand.insert(*from);
                    }
                    InstOrEdit::Inst(iix) => {
                        // Uses first, then defs: a use of a vreg with no
                        // earlier in-block def reads an entry location.
                        // Block params are live-in vregs, so they are
                        // covered by the same rule.
                        for (op, a) in self
                            .inst_operands(iix)
                            .iter()
                            .zip(regalloc.inst_allocs(iix).iter())
                        {
                            if op.kind() == OperandKind::Use && !defined.contains(&op.vreg()) {
                                demand.insert(*a);
                            }
                        }
                        for op in self.inst_operands(iix) {
                            if op.kind() == OperandKind::Def {
                                defined.insert(op.vreg());
                            }
                        }
                    }
                }
            }
            // Out-edges: an arg bound to a successor's param that isn't
            // defined inside this block could be a value live into `b`
            // carried in-place — its entry location can't be named
            // locally, so bail. Every successor is walked (bounded by
            // `seen`) since a value live through `b` may be demanded
            // anywhere downstream without an edit marking it.
            let term = InsnIndex::new(xr.end - 1);
            for (k, s) in self.block_succs(x).iter().enumerate() {
                let si = s.index();
                if si >= self.num_blocks() {
                    continue;
                }
                for v in self.branch_blockparams(x, term, k) {
                    if !defined.contains(v) {
                        if ehd {
                            eprintln!("  EHD b{}->b{}: live-in arg", x.index(), si);
                        }
                        return None;
                    }
                }
                work.push(*s);
            }
        }
        Some(demand)
    }

    /// PLIRON EDGEHOIST: may any hoisted write in `writes` clobber a
    /// location whose contents are read on the exit path starting at `b`?
    ///
    /// This is a small forward may-liveness scan over physical locations,
    /// not vregs. A hoisted move is unsafe only if one of its destination
    /// pregs/spill slots is read before that location is rewritten on some
    /// exit path. Scanning physical locations side-steps the old block-param
    /// problem directly: a live-in value forwarded in place is seen at its
    /// first downstream use; a forwarded value that is reallocated on an
    /// edge is seen as the source of that edge's move edit; and a value that
    /// is neither used nor moved need not be preserved. Uses are tested
    /// before defs in each instruction/edit, so use-before-def is still
    /// conservative. The scan is monotonic (bits are only added to block
    /// inputs) and additionally capped; hitting an unknown shape answers
    /// `true`, which merely keeps the original edge block.
    fn edgehoist_clobbers(
        &self,
        regalloc: &regalloc2::Output,
        b: BlockIndex,
        writes: &crate::FxHashSet<Allocation>,
    ) -> bool {
        if writes.is_empty() {
            return false;
        }
        static EHD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let ehd = *EHD.get_or_init(|| std::env::var("PLIRON_EH_TRACE").is_ok());
        static EH_WALK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let scan_cap = *EH_WALK.get_or_init(|| {
            std::env::var("PLIRON_EH_WALK")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(256)
        });

        let mut inputs: FxHashMap<BlockIndex, crate::FxHashSet<Allocation>> =
            FxHashMap::default();
        inputs.insert(b, writes.clone());
        let mut work: SmallVec<[BlockIndex; 8]> = smallvec![b];
        let mut scans = 0usize;
        while let Some(x) = work.pop() {
            scans += 1;
            if scans > scan_cap {
                if ehd {
                    eprintln!("  EHD b{}: scan cap", x.index());
                }
                return true;
            }
            let Some(input) = inputs.get(&x).cloned() else {
                continue;
            };
            if input.is_empty() {
                continue;
            }
            let xr = self.block_ranges.get(x.index());
            if xr.len() == 0 {
                if ehd {
                    eprintln!("  EHD b{}: empty", x.index());
                }
                return true;
            }
            let mut live = input;
            for it in regalloc.block_insts_and_edits(self, x) {
                match it {
                    InstOrEdit::Edit(Edit::Move { from, to }) => {
                        // A same-location edit is allocator metadata, not a
                        // machine read/write. Otherwise its source is read
                        // before its destination is written (the resolver has
                        // already serialised any parallel-copy cycle).
                        if from != to {
                            if live.contains(from) {
                                if ehd {
                                    eprintln!(
                                        "  EHD b{}: edit reads {:?}",
                                        x.index(),
                                        from
                                    );
                                }
                                return true;
                            }
                            live.remove(to);
                        }
                    }
                    InstOrEdit::Inst(iix) => {
                        // Conservatively treat all uses as preceding all
                        // defs in a machine instruction.
                        for (op, a) in self
                            .inst_operands(iix)
                            .iter()
                            .zip(regalloc.inst_allocs(iix).iter())
                        {
                            if op.kind() == OperandKind::Use && live.contains(a) {
                                if ehd {
                                    eprintln!(
                                        "  EHD b{}: inst{} reads {:?}",
                                        x.index(),
                                        iix.index(),
                                        a
                                    );
                                }
                                return true;
                            }
                        }
                        for (op, a) in self
                            .inst_operands(iix)
                            .iter()
                            .zip(regalloc.inst_allocs(iix).iter())
                        {
                            if op.kind() == OperandKind::Def {
                                live.remove(a);
                            }
                        }
                    }
                }
            }
            if live.is_empty() {
                continue;
            }
            for s in self.block_succs(x) {
                if s.index() >= self.num_blocks() {
                    // Never happens (regalloc2 blocks are 1:1 with vcode
                    // blocks), but an unscanned successor is exactly the
                    // unsound case: answer conservatively.
                    return true;
                }
                let ent = inputs.entry(*s).or_default();
                let old = ent.len();
                ent.extend(live.iter().copied());
                if ent.len() != old {
                    work.push(*s);
                }
            }
        }
        false
    }

    fn monotonize_inst_offsets(&self, inst_offsets: &mut [CodeOffset], func_body_len: u32) {
        if self.debug_value_labels.is_empty() {
            return;
        }

        // During emission, branch removal can make offsets of instructions incorrect.
        // Consider the following sequence: [insi][jmp0][jmp1][jmp2][insj]
        // It will be recorded as (say):    [30]  [34]  [38]  [42]  [<would be 46>]
        // When the jumps get removed we are left with (in "inst_offsets"):
        // [insi][jmp0][jmp1][jmp2][insj][...]
        // [30]  [34]  [38]  [42]  [34]
        // Which violates the monotonicity invariant. This method sets offsets of these
        // removed instructions such as to make them appear zero-sized:
        // [insi][jmp0][jmp1][jmp2][insj][...]
        // [30]  [34]  [34]  [34]  [34]
        //
        let mut next_offset = func_body_len;
        for inst_index in (0..(inst_offsets.len() - 1)).rev() {
            let inst_offset = inst_offsets[inst_index];

            // Not all instructions get their offsets recorded.
            if inst_offset == NO_INST_OFFSET {
                continue;
            }

            if inst_offset > next_offset {
                trace!(
                    "Fixing code offset of the removed Inst {}: {} -> {}",
                    inst_index, inst_offset, next_offset
                );
                inst_offsets[inst_index] = next_offset;
                continue;
            }

            next_offset = inst_offset;
        }
    }

    fn compute_value_labels_ranges(
        &self,
        regalloc: &regalloc2::Output,
        inst_offsets: &[CodeOffset],
        func_body_len: u32,
    ) -> ValueLabelsRanges {
        if self.debug_value_labels.is_empty() {
            return ValueLabelsRanges::default();
        }

        if trace_log_enabled!() {
            self.log_value_labels_ranges(regalloc, inst_offsets);
        }

        let mut value_labels_ranges: ValueLabelsRanges = HashMap::new();
        let prog_point_to_inst = |prog_point: ProgPoint| {
            let mut inst = prog_point.inst();
            if prog_point.pos() == InstPosition::After {
                inst = inst.next();
            }
            inst.index()
        };
        // PLIRON: regalloc reports a label only while its vreg is live;
        // `extend_debug_locations` keeps it until the location is
        // overwritten, as LLVM's LiveDebugValues does.
        let locs = self.extend_debug_locations(regalloc, &prog_point_to_inst);
        for (label, from_inst_index, to_inst_index, alloc) in locs {
            let label = ValueLabel::from_u32(label);
            let ranges = value_labels_ranges.entry(label).or_insert_with(|| vec![]);
            let inst_to_offset = |inst_index: usize| {
                // Skip over cold blocks.
                for offset in &inst_offsets[inst_index..] {
                    if *offset != NO_INST_OFFSET {
                        return *offset;
                    }
                }
                func_body_len
            };
            let from_offset = inst_to_offset(from_inst_index);
            let to_offset = inst_to_offset(to_inst_index);

            // Empty ranges or unavailable offsets can happen
            // due to cold blocks and branch removal (see above).
            if from_offset == to_offset {
                continue;
            }

            let loc = if let Some(preg) = alloc.as_reg() {
                LabelValueLoc::Reg(Reg::from(preg))
            } else {
                #[cfg(not(feature = "unwind"))]
                continue;

                #[cfg(feature = "unwind")]
                {
                    let slot = alloc.as_stack().unwrap();
                    let slot_offset = self.abi.get_spillslot_offset(slot);
                    let slot_base_to_caller_sp_offset = self.abi.slot_base_to_caller_sp_offset();
                    let caller_sp_to_cfa_offset =
                        crate::isa::unwind::systemv::caller_sp_to_cfa_offset();
                    // NOTE: this is a negative offset because it's relative to the caller's SP
                    let cfa_to_sp_offset =
                        -((slot_base_to_caller_sp_offset + caller_sp_to_cfa_offset) as i64);
                    LabelValueLoc::CFAOffset(cfa_to_sp_offset + slot_offset)
                }
            };

            // Coalesce adjacent ranges that for the same location
            // to minimize output size here and for the consumers.
            if let Some(last_loc_range) = ranges.last_mut() {
                if last_loc_range.loc == loc && last_loc_range.end == from_offset {
                    trace!(
                        "Extending debug range for {:?} in {:?} to Inst {} ({})",
                        label, loc, to_inst_index, to_offset
                    );
                    last_loc_range.end = to_offset;
                    continue;
                }
            }

            trace!(
                "Recording debug range for {:?} in {:?}: [Inst {}..Inst {}) [{}..{})",
                label, loc, from_inst_index, to_inst_index, from_offset, to_offset
            );

            ranges.push(ValueLocRange {
                loc,
                start: from_offset,
                end: to_offset,
            });
        }

        value_labels_ranges
    }

    /// PLIRON: regalloc's debug locations as `(label, from, to, alloc)`
    /// instruction ranges, each extended past the end of its vreg's
    /// liveness for as long as nothing overwrites the location: a dead
    /// value's register still holds it (LLVM's LiveDebugValues). Within a
    /// block a location ends at an instruction that defines it, clobbers
    /// it (calls) or moves into it (regalloc edits), and at the end of the
    /// label's assignment (the next value with that label in linear
    /// order, `debug_value_labels`). A block entered only from blocks
    /// before it in layout order starts with the locations all of them
    /// end with (a back edge, unvisited yet, gives none). `PLIRON_DBGEXT=0`
    /// keeps regalloc's ranges as they are. Debug info only: no code
    /// changes.
    fn extend_debug_locations(
        &self,
        regalloc: &regalloc2::Output,
        pp: &dyn Fn(ProgPoint) -> usize,
    ) -> Vec<(u32, usize, usize, regalloc2::Allocation)> {
        use regalloc2::Allocation;
        static EXT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let raw: Vec<(u32, usize, usize, Allocation)> = regalloc
            .debug_locations
            .iter()
            .map(|&(l, f, t, a)| (l, pp(f), pp(t), a))
            .filter(|r| r.1 < r.2)
            .collect();
        if !*EXT.get_or_init(|| std::env::var("PLIRON_DBGEXT").as_deref() != Ok("0")) {
            return raw;
        }
        let n = self.num_insts();
        // Each label's assignment intervals, sorted (`debug_value_labels`
        // is sorted by vreg; re-sort per label by start).
        let mut assign: FxHashMap<u32, Vec<(usize, usize)>> = FxHashMap::default();
        for &(_, from, to, l) in &self.debug_value_labels {
            assign.entry(l).or_default().push((from.index(), to.index()));
        }
        for v in assign.values_mut() {
            v.sort_unstable();
        }
        let bound_of = |l: u32, i: usize| -> usize {
            let Some(v) = assign.get(&l) else { return i };
            match v.partition_point(|&(f, _)| f <= i) {
                0 => i,
                k => {
                    let (f, t) = v[k - 1];
                    if f <= i && i < t { t } else { i }
                }
            }
        };
        // Locations of interest, and where each is overwritten: `kills[k]`
        // = allocations invalid from instruction `k` on.
        let mut interest: crate::FxHashSet<Allocation> = Default::default();
        interest.reserve(raw.len().min(64));
        for r in &raw {
            interest.insert(r.3);
        }
        let mut kills: Vec<smallvec::SmallVec<[Allocation; 2]>> = vec![Default::default(); n + 1];
        for i in 0..n {
            let inst = InsnIndex::new(i);
            for (op, &a) in self.inst_operands(inst).iter().zip(regalloc.inst_allocs(inst)) {
                if op.kind() == OperandKind::Def && interest.contains(&a) {
                    kills[i + 1].push(a);
                }
            }
            let cl = self.inst_clobbers(inst);
            if cl != PRegSet::default() {
                for &a in &interest {
                    if let Some(r) = a.as_reg()
                        && cl.contains(r)
                    {
                        kills[i + 1].push(a);
                    }
                }
            }
        }
        for &(p, ref e) in &regalloc.edits {
            let Edit::Move { to, .. } = e;
            if interest.contains(to) {
                let k = if p.pos() == InstPosition::After { p.inst().index() + 1 } else { p.inst().index() };
                kills[k.min(n)].push(*to);
            }
        }
        // Regalloc's ranges as starts: at their first instruction and again
        // at each block start they cover.
        let nb = self.num_blocks();
        let bstart: Vec<usize> = (0..nb).map(|b| self.block_insns(BlockIndex::new(b)).first().index()).collect();
        let mut starts: FxHashMap<usize, Vec<(u32, Allocation, usize)>> = FxHashMap::default();
        for &(l, f, t, a) in &raw {
            starts.entry(f).or_default().push((l, a, t));
            let k0 = bstart.partition_point(|&s| s <= f);
            for &s in &bstart[k0..] {
                if s >= t {
                    break;
                }
                starts.entry(s).or_default().push((l, a, t));
            }
        }
        // label -> (alloc, assignment end, regalloc range end, open since)
        type St = FxHashMap<u32, (Allocation, usize, usize, usize)>;
        let mut out = Vec::new();
        let mut outs: Vec<Option<Vec<(u32, Allocation, usize)>>> = vec![None; nb];
        for b in 0..nb {
            let bi = BlockIndex::new(b);
            let r = self.block_insns(bi);
            let (s0, e0) = (r.first().index(), r.last().index() + 1);
            let mut st: St = St::default();
            let preds = self.block_preds(bi);
            if !preds.is_empty() && preds.iter().all(|p| p.index() < b) {
                let mut first = true;
                let mut acc: FxHashMap<u32, (Allocation, usize)> = FxHashMap::default();
                for p in preds {
                    let o = outs[p.index()].as_deref().unwrap_or(&[]);
                    if first {
                        acc = o.iter().map(|&(l, a, bd)| (l, (a, bd))).collect();
                        first = false;
                    } else {
                        let m: FxHashMap<u32, (Allocation, usize)> = o.iter().map(|&(l, a, bd)| (l, (a, bd))).collect();
                        acc.retain(|l, v| match m.get(l) {
                            Some(&(a, bd)) if a == v.0 => {
                                v.1 = v.1.min(bd);
                                true
                            }
                            _ => false,
                        });
                    }
                }
                for (l, (a, bd)) in acc {
                    if s0 < bd {
                        st.insert(l, (a, bd, 0, s0));
                    }
                }
            }
            // Pending assignment ends and, per location, the labels in it:
            // each instruction looks only at what can end there.
            let mut ends: FxHashMap<usize, Vec<u32>> = FxHashMap::default();
            let mut by_alloc: FxHashMap<Allocation, Vec<u32>> = FxHashMap::default();
            for (&l, &(a, bd, _, _)) in &st {
                ends.entry(bd).or_default().push(l);
                by_alloc.entry(a).or_default().push(l);
            }
            let close = |st: &mut St, out: &mut Vec<_>, l: u32, i: usize| {
                if let Some((a, _, _, since)) = st.remove(&l)
                    && since < i
                {
                    out.push((l, since, i, a));
                }
            };
            for i in s0..e0 {
                if let Some(ls) = ends.remove(&i) {
                    for l in ls {
                        if st.get(&l).is_some_and(|v| v.1 <= i) {
                            close(&mut st, &mut out, l, i);
                        }
                    }
                }
                for a in &kills[i] {
                    let Some(ls) = by_alloc.get_mut(a) else { continue };
                    ls.retain(|&l| match st.get(&l) {
                        Some(v) if v.0 == *a => {
                            if v.2 <= i {
                                close(&mut st, &mut out, l, i);
                                false
                            } else {
                                true
                            }
                        }
                        _ => false,
                    });
                }
                if let Some(ss) = starts.get(&i) {
                    for &(l, a, t) in ss {
                        match st.get_mut(&l) {
                            Some(v) if v.0 == a => v.2 = v.2.max(t),
                            _ => {
                                close(&mut st, &mut out, l, i);
                                let bd = bound_of(l, i).max(t);
                                st.insert(l, (a, bd, t, i));
                                ends.entry(bd).or_default().push(l);
                                by_alloc.entry(a).or_default().push(l);
                            }
                        }
                    }
                }
            }
            for (&l, &(a, _, _, since)) in &st {
                if since < e0 {
                    out.push((l, since, e0, a));
                }
            }
            outs[b] = Some(st.into_iter().map(|(l, (a, bd, _, _))| (l, a, bd)).collect());
        }
        out.sort_unstable_by_key(|&(l, f, _, _)| (l, f));
        out
    }

    fn log_value_labels_ranges(&self, regalloc: &regalloc2::Output, inst_offsets: &[CodeOffset]) {
        debug_assert!(trace_log_enabled!());

        // What debug labels do we have? Note we'll skip those that have not been
        // allocated any location at all. They will show up as numeric gaps in the table.
        let mut labels = vec![];
        for &(label, _, _, _) in &regalloc.debug_locations {
            if Some(&label) == labels.last() {
                continue;
            }
            labels.push(label);
        }

        // Reformat the data on what VRegs were the VLs assigned to by lowering, since
        // the array we have is sorted by VReg, and we want it sorted by VL for easy
        // access in the loop below.
        let mut vregs = vec![];
        for &(vreg, start, end, label) in &self.debug_value_labels {
            if matches!(labels.binary_search(&label), Ok(_)) {
                vregs.push((label, start, end, vreg));
            }
        }
        vregs.sort_unstable_by(
            |(l_label, l_start, _, _), (r_label, r_start, _, _)| match l_label.cmp(r_label) {
                Ordering::Equal => l_start.cmp(r_start),
                cmp => cmp,
            },
        );

        #[derive(PartialEq)]
        enum Mode {
            Measure,
            Emit,
        }
        #[derive(PartialEq)]
        enum Row {
            Head,
            Line,
            Inst(usize, usize),
        }

        let mut widths = vec![0; 3 + 2 * labels.len()];
        let mut row = String::new();
        let mut output_row = |row_kind: Row, mode: Mode| {
            let mut column_index = 0;
            row.clear();

            macro_rules! output_cell_impl {
                ($fill:literal, $span:literal, $($cell_fmt:tt)*) => {
                    let column_start = row.len();
                    {
                        row.push('|');
                        write!(row, $($cell_fmt)*).unwrap();
                    }

                    let next_column_index = column_index + $span;
                    let expected_width: usize = widths[column_index..next_column_index].iter().sum();
                    if mode == Mode::Measure {
                        let actual_width = row.len() - column_start;
                        if actual_width > expected_width {
                            widths[next_column_index - 1] += actual_width - expected_width;
                        }
                    } else {
                        let column_end = column_start + expected_width;
                        while row.len() != column_end {
                            row.push($fill);
                        }
                    }
                    column_index = next_column_index;
                };
            }
            macro_rules! output_cell {
                ($($cell_fmt:tt)*) => {
                    output_cell_impl!(' ', 1, $($cell_fmt)*);
                };
            }

            match row_kind {
                Row::Head => {
                    output_cell!("BB");
                    output_cell!("Inst");
                    output_cell!("IP");
                    for label in &labels {
                        output_cell_impl!(' ', 2, "{:?}", ValueLabel::from_u32(*label));
                    }
                }
                Row::Line => {
                    debug_assert!(mode == Mode::Emit);
                    for _ in 0..3 {
                        output_cell_impl!('-', 1, "");
                    }
                    for _ in &labels {
                        output_cell_impl!('-', 2, "");
                    }
                }
                Row::Inst(block_index, inst_index) => {
                    debug_assert!(inst_index < self.num_insts());
                    if self.block_ranges.get(block_index).start == inst_index {
                        output_cell!("B{}", block_index);
                    } else {
                        output_cell!("");
                    }
                    output_cell!("Inst {inst_index} ");
                    output_cell!("{} ", inst_offsets[inst_index]);

                    for label in &labels {
                        // First, the VReg.
                        use regalloc2::Inst;
                        let vreg_cmp = |inst: usize,
                                        vreg_label: &u32,
                                        range_start: &Inst,
                                        range_end: &Inst| {
                            match vreg_label.cmp(&label) {
                                Ordering::Equal => {
                                    if range_end.index() <= inst {
                                        Ordering::Less
                                    } else if range_start.index() > inst {
                                        Ordering::Greater
                                    } else {
                                        Ordering::Equal
                                    }
                                }
                                cmp => cmp,
                            }
                        };
                        let vreg_index =
                            vregs.binary_search_by(|(l, s, e, _)| vreg_cmp(inst_index, l, s, e));
                        if let Ok(vreg_index) = vreg_index {
                            let mut prev_vreg = None;
                            if inst_index > 0 {
                                let prev_vreg_index = vregs.binary_search_by(|(l, s, e, _)| {
                                    vreg_cmp(inst_index - 1, l, s, e)
                                });
                                if let Ok(prev_vreg_index) = prev_vreg_index {
                                    prev_vreg = Some(vregs[prev_vreg_index].3);
                                }
                            }

                            let vreg = vregs[vreg_index].3;
                            if Some(vreg) == prev_vreg {
                                output_cell!("*");
                            } else {
                                output_cell!("{}", vreg);
                            }
                        } else {
                            output_cell!("");
                        }

                        // Second, the allocated location.
                        let inst_prog_point = ProgPoint::before(Inst::new(inst_index));
                        let range_index = regalloc.debug_locations.binary_search_by(
                            |(range_label, range_start, range_end, _)| match range_label.cmp(label)
                            {
                                Ordering::Equal => {
                                    if *range_end <= inst_prog_point {
                                        Ordering::Less
                                    } else if *range_start > inst_prog_point {
                                        Ordering::Greater
                                    } else {
                                        Ordering::Equal
                                    }
                                }
                                cmp => cmp,
                            },
                        );
                        if let Ok(range_index) = range_index {
                            // Live at this instruction, print the location.
                            if let Some(reg) = regalloc.debug_locations[range_index].3.as_reg() {
                                output_cell!("{:?}", Reg::from(reg));
                            } else {
                                output_cell!("Stk");
                            }
                        } else {
                            // Not live at this instruction.
                            output_cell!("");
                        }
                    }
                }
            }
            row.push('|');

            if mode == Mode::Emit {
                trace!("{}", row.as_str());
            }
        };

        for block_index in 0..self.num_blocks() {
            for inst_index in self.block_ranges.get(block_index) {
                output_row(Row::Inst(block_index, inst_index), Mode::Measure);
            }
        }
        output_row(Row::Head, Mode::Measure);

        output_row(Row::Head, Mode::Emit);
        output_row(Row::Line, Mode::Emit);
        for block_index in 0..self.num_blocks() {
            for inst_index in self.block_ranges.get(block_index) {
                output_row(Row::Inst(block_index, inst_index), Mode::Emit);
            }
        }
    }

    /// Get the IR block for a BlockIndex, if one exists.
    pub fn bindex_to_bb(&self, block: BlockIndex) -> Option<ir::Block> {
        self.block_order.lowered_order()[block.index()].orig_block()
    }

    /// Get the user stack map associated with the given forward instruction index.
    pub fn get_user_stack_map(&self, inst: InsnIndex) -> Option<&ir::UserStackMap> {
        let index = inst.to_backwards_insn_index(self.num_insts());
        self.user_stack_maps.get(&index)
    }
}

impl<I: VCodeInst> core::ops::Index<InsnIndex> for VCode<I> {
    type Output = I;
    fn index(&self, idx: InsnIndex) -> &Self::Output {
        &self.insts[idx.index()]
    }
}

impl<I: VCodeInst> RegallocFunction for VCode<I> {
    fn num_insts(&self) -> usize {
        self.insts.len()
    }

    fn is_remat(&self, vreg: usize) -> bool {
        self.remat_vregs.get(vreg).copied().unwrap_or(false)
    }

    fn no_param_merge(&self, block: BlockIndex) -> bool {
        self.no_merge_block == Some(block)
    }

    fn block_hotness(&self, block: BlockIndex) -> Option<f32> {
        self.block_freq.get(block.index()).copied()
    }

    // PLIRON: register copies, for regalloc2's `PLIRON_RA2_POTTS_COPY`.
    fn pliron_move(&self, insn: InsnIndex) -> Option<(regalloc2::VReg, regalloc2::VReg)> {
        let (d, s) = self.insts[insn.index()].is_move()?;
        Some((s.to_virtual_reg()?.into(), d.to_reg().to_virtual_reg()?.into()))
    }

    // PLIRON: the frontend's cold marks, for `PLIRON_RA2_COLDSPLIT`.
    fn block_is_cold(&self, block: BlockIndex) -> bool {
        self.block_order.is_cold(block)
    }

    fn num_blocks(&self) -> usize {
        self.block_ranges.len()
    }

    fn entry_block(&self) -> BlockIndex {
        self.entry
    }

    fn block_insns(&self, block: BlockIndex) -> InstRange {
        let range = self.block_ranges.get(block.index());
        InstRange::new(InsnIndex::new(range.start), InsnIndex::new(range.end))
    }

    fn block_succs(&self, block: BlockIndex) -> &[BlockIndex] {
        let range = self.block_succ_range.get(block.index());
        &self.block_succs[range]
    }

    fn block_preds(&self, block: BlockIndex) -> &[BlockIndex] {
        let range = self.block_pred_range.get(block.index());
        &self.block_preds[range]
    }

    fn block_params(&self, block: BlockIndex) -> &[VReg] {
        // As a special case we don't return block params for the entry block, as all the arguments
        // will be defined by the `Inst::Args` instruction.
        if block == self.entry {
            return &[];
        }

        let range = self.block_params_range.get(block.index());
        &self.block_params[range]
    }

    fn branch_blockparams(&self, block: BlockIndex, _insn: InsnIndex, succ_idx: usize) -> &[VReg] {
        let succ_range = self.branch_block_arg_succ_range.get(block.index());
        debug_assert!(succ_idx < succ_range.len());
        let branch_block_args = self.branch_block_arg_range.get(succ_range.start + succ_idx);
        &self.branch_block_args[branch_block_args]
    }

    fn is_ret(&self, insn: InsnIndex) -> bool {
        match self.insts[insn.index()].is_term() {
            // We treat blocks terminated by an unconditional trap like a return for regalloc.
            MachTerminator::None => self.insts[insn.index()].is_trap(),
            MachTerminator::Ret | MachTerminator::RetCall => true,
            MachTerminator::Branch => false,
        }
    }

    fn is_branch(&self, insn: InsnIndex) -> bool {
        match self.insts[insn.index()].is_term() {
            MachTerminator::Branch => true,
            _ => false,
        }
    }

    fn inst_operands(&self, insn: InsnIndex) -> &[Operand] {
        let range = self.operand_ranges.get(insn.index());
        &self.operands[range]
    }

    fn inst_clobbers(&self, insn: InsnIndex) -> PRegSet {
        self.clobbers.get(&insn).cloned().unwrap_or_default()
    }

    fn num_vregs(&self) -> usize {
        self.vreg_types.len()
    }

    fn debug_value_labels(&self) -> &[(VReg, InsnIndex, InsnIndex, u32)] {
        &self.debug_value_labels
    }

    fn spillslot_size(&self, regclass: RegClass) -> usize {
        self.abi.get_spillslot_size(regclass) as usize
    }

    // PLIRON: x64's rsp-relative spill slots are cheapest nearest the bottom
    // of the spill area; the same static frame-layout preference names that
    // target. AArch64 keeps the fp-oriented high-slot pairing layout.
    fn spillslots_prefer_low(&self) -> bool {
        <I::ABIMachineSpec as ABIMachineSpec>::spills_first()
    }

    fn allow_multiple_vreg_defs(&self) -> bool {
        // At least the s390x backend requires this, because the
        // `Loop` pseudo-instruction aggregates all Operands so pinned
        // vregs (RealRegs) may occur more than once.
        true
    }
}

impl<I: VCodeInst> Debug for VRegAllocator<I> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(f, "VRegAllocator {{")?;

        let mut alias_keys = self.vreg_aliases.keys().cloned().collect::<Vec<_>>();
        alias_keys.sort_unstable();
        for key in alias_keys {
            let dest = self.vreg_aliases.get(&key).unwrap();
            writeln!(f, "  {:?} := {:?}", Reg::from(key), Reg::from(*dest))?;
        }

        writeln!(f, "}}")
    }
}

impl<I: VCodeInst> fmt::Debug for VCode<I> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(f, "VCode {{")?;
        writeln!(f, "  Entry block: {}", self.entry.index())?;

        let mut state = Default::default();

        for block in 0..self.num_blocks() {
            let block = BlockIndex::new(block);
            writeln!(
                f,
                "Block {}({:?}):",
                block.index(),
                self.block_params(block)
            )?;
            if let Some(bb) = self.bindex_to_bb(block) {
                writeln!(f, "    (original IR block: {bb})")?;
            }
            for (succ_idx, succ) in self.block_succs(block).iter().enumerate() {
                writeln!(
                    f,
                    "    (successor: Block {}({:?}))",
                    succ.index(),
                    self.branch_blockparams(block, InsnIndex::new(0) /* dummy */, succ_idx)
                )?;
            }
            for inst in self.block_ranges.get(block.index()) {
                writeln!(
                    f,
                    "  Inst {}: {}",
                    inst,
                    self.insts[inst].pretty_print_inst(&mut state)
                )?;
                if let Some(user_stack_map) = self.get_user_stack_map(InsnIndex::new(inst)) {
                    writeln!(f, "    {user_stack_map:?}")?;
                }
            }
        }

        writeln!(f, "}}")?;
        Ok(())
    }
}

/// This structure manages VReg allocation during the lifetime of the VCodeBuilder.
pub struct VRegAllocator<I> {
    /// VReg IR-level types.
    vreg_types: Vec<Type>,

    /// VReg aliases. When the final VCode is built we rewrite all
    /// uses of the keys in this table to their replacement values.
    ///
    /// We use these aliases to rename an instruction's expected
    /// result vregs to the returned vregs from lowering, which are
    /// usually freshly-allocated temps.
    vreg_aliases: FxHashMap<regalloc2::VReg, regalloc2::VReg>,

    /// A deferred error, to be bubbled up to the top level of the
    /// lowering algorithm. We take this approach because we cannot
    /// currently propagate a `Result` upward through ISLE code (the
    /// lowering rules) or some ABI code.
    deferred_error: Option<CodegenError>,

    /// The type of instruction that this allocator makes registers for.
    _inst: core::marker::PhantomData<I>,
}

impl<I: VCodeInst> VRegAllocator<I> {
    /// Make a new VRegAllocator.
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = first_user_vreg_index() + capacity;
        let mut vreg_types = Vec::with_capacity(capacity);
        vreg_types.resize(first_user_vreg_index(), types::INVALID);
        Self {
            vreg_types,
            vreg_aliases: FxHashMap::with_capacity_and_hasher(capacity, Default::default()),
            deferred_error: None,
            _inst: core::marker::PhantomData::default(),
        }
    }

    /// Allocate a fresh ValueRegs.
    pub fn alloc(&mut self, ty: Type) -> CodegenResult<ValueRegs<Reg>> {
        if self.deferred_error.is_some() {
            return Err(CodegenError::CodeTooLarge);
        }
        let v = self.vreg_types.len();
        let (regclasses, tys) = I::rc_for_type(&ty)?;

        // Check that new indices are in-bounds for regalloc2's
        // VReg/Operand representation.
        if v + regclasses.len() > VReg::MAX {
            return Err(CodegenError::CodeTooLarge);
        }

        // Check that new indices are in-bounds for our Reg
        // bit-packing on top of the RA2 types, which represents
        // spillslots as well.
        let check = |vreg: regalloc2::VReg| -> CodegenResult<Reg> {
            Reg::from_virtual_reg_checked(vreg).ok_or(CodegenError::CodeTooLarge)
        };

        let regs: ValueRegs<Reg> = match regclasses {
            &[rc0] => ValueRegs::one(check(VReg::new(v, rc0))?),
            &[rc0, rc1] => ValueRegs::two(check(VReg::new(v, rc0))?, check(VReg::new(v + 1, rc1))?),
            // We can extend this if/when we support 32-bit targets; e.g.,
            // an i128 on a 32-bit machine will need up to four machine regs
            // for a `Value`.
            _ => panic!("Value must reside in 1 or 2 registers"),
        };
        for (&reg_ty, &reg) in tys.iter().zip(regs.regs().iter()) {
            let vreg = reg.to_virtual_reg().unwrap();
            debug_assert_eq!(self.vreg_types.len(), vreg.index());
            self.vreg_types.push(reg_ty);
        }

        Ok(regs)
    }

    /// Allocate a fresh ValueRegs, deferring any out-of-vregs
    /// errors. This is useful in places where we cannot bubble a
    /// `CodegenResult` upward easily, and which are known to be
    /// invoked from within the lowering loop that checks the deferred
    /// error status below.
    pub fn alloc_with_deferred_error(&mut self, ty: Type) -> ValueRegs<Reg> {
        match self.alloc(ty) {
            Ok(x) => x,
            Err(e) => {
                self.deferred_error = Some(e);
                self.bogus_for_deferred_error(ty)
            }
        }
    }

    /// Take any deferred error that was accumulated by `alloc_with_deferred_error`.
    pub fn take_deferred_error(&mut self) -> Option<CodegenError> {
        self.deferred_error.take()
    }

    /// Produce an bogus VReg placeholder with the proper number of
    /// registers for the given type. This is meant to be used with
    /// deferred allocation errors (see `Lower::alloc_tmp()`).
    fn bogus_for_deferred_error(&self, ty: Type) -> ValueRegs<Reg> {
        let (regclasses, _tys) = I::rc_for_type(&ty).expect("must have valid type");
        match regclasses {
            &[rc0] => ValueRegs::one(VReg::new(0, rc0).into()),
            &[rc0, rc1] => ValueRegs::two(VReg::new(0, rc0).into(), VReg::new(1, rc1).into()),
            _ => panic!("Value must reside in 1 or 2 registers"),
        }
    }

    /// Rewrite any mention of `from` into `to`.
    pub fn set_vreg_alias(&mut self, from: Reg, to: Reg) {
        let from = from.into();
        let resolved_to = self.resolve_vreg_alias(to.into());
        // Disallow cycles (see below).
        assert_ne!(resolved_to, from);

        let old_alias = self.vreg_aliases.insert(from, resolved_to);
        debug_assert_eq!(old_alias, None);
    }

    fn resolve_vreg_alias(&self, mut vreg: regalloc2::VReg) -> regalloc2::VReg {
        // We prevent cycles from existing by resolving targets of
        // aliases eagerly before setting them. If the target resolves
        // to the origin of the alias, then a cycle would be created
        // and the alias is disallowed. Because of the structure of
        // SSA code (one instruction can refer to another's defs but
        // not vice-versa, except indirectly through
        // phis/blockparams), cycles should not occur as we use
        // aliases to redirect vregs to the temps that actually define
        // them.
        while let Some(to) = self.vreg_aliases.get(&vreg) {
            vreg = *to;
        }
        vreg
    }

    #[inline]
    fn debug_assert_no_vreg_aliases(&self, mut list: impl Iterator<Item = VReg>) {
        debug_assert!(list.all(|vreg| !self.vreg_aliases.contains_key(&vreg)));
    }
}

/// This structure tracks the large constants used in VCode that will be emitted separately by the
/// [MachBuffer].
///
/// First, during the lowering phase, constants are inserted using
/// [VCodeConstants.insert]; an intermediate handle, `VCodeConstant`, tracks what constants are
/// used in this phase. Some deduplication is performed, when possible, as constant
/// values are inserted.
///
/// Secondly, during the emission phase, the [MachBuffer] assigns [MachLabel]s for each of the
/// constants so that instructions can refer to the value's memory location. The [MachBuffer]
/// then writes the constant values to the buffer.
#[derive(Default)]
pub struct VCodeConstants {
    constants: PrimaryMap<VCodeConstant, VCodeConstantData>,
    pool_uses: HashMap<Constant, VCodeConstant>,
    well_known_uses: HashMap<*const [u8], VCodeConstant>,
    u64s: HashMap<[u8; 8], VCodeConstant>,
    /// PLIRON (`PLIRON_VCONST_DEDUP=1`, opt-in): deduplicate
    /// `VCodeConstantData::Generated` entries by byte content so repeated
    /// `vconst`/`emit_u128_*_const` literals share one constant-pool slot.
    generated_uses: HashMap<ConstantData, VCodeConstant>,
}
impl VCodeConstants {
    /// Initialize the structure with the expected number of constants.
    pub fn with_capacity(expected_num_constants: usize) -> Self {
        Self {
            constants: PrimaryMap::with_capacity(expected_num_constants),
            pool_uses: HashMap::with_capacity(expected_num_constants),
            well_known_uses: HashMap::new(),
            u64s: HashMap::new(),
            generated_uses: HashMap::new(),
        }
    }

    /// Insert a constant; using this method indicates that a constant value will be used and thus
    /// will be emitted to the `MachBuffer`. The current implementation can deduplicate constants
    /// that are [VCodeConstantData::Pool] or [VCodeConstantData::WellKnown] but not
    /// [VCodeConstantData::Generated].
    pub fn insert(&mut self, data: VCodeConstantData) -> VCodeConstant {
        match data {
            VCodeConstantData::Generated(_) => {
                static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let dedup =
                    *ON.get_or_init(|| std::env::var("PLIRON_VCONST_DEDUP").as_deref() != Ok("0"));
                self.insert_generated(data, dedup)
            }
            VCodeConstantData::Pool(constant, _) => match self.pool_uses.get(&constant) {
                None => {
                    let vcode_constant = self.constants.push(data);
                    self.pool_uses.insert(constant, vcode_constant);
                    vcode_constant
                }
                Some(&vcode_constant) => vcode_constant,
            },
            VCodeConstantData::WellKnown(data_ref) => {
                match self.well_known_uses.entry(data_ref as *const [u8]) {
                    Entry::Vacant(v) => {
                        let vcode_constant = self.constants.push(data);
                        v.insert(vcode_constant);
                        vcode_constant
                    }
                    Entry::Occupied(o) => *o.get(),
                }
            }
            VCodeConstantData::U64(value) => match self.u64s.entry(value) {
                Entry::Vacant(v) => {
                    let vcode_constant = self.constants.push(data);
                    v.insert(vcode_constant);
                    vcode_constant
                }
                Entry::Occupied(o) => *o.get(),
            },
        }
    }

    fn insert_generated(&mut self, data: VCodeConstantData, dedup: bool) -> VCodeConstant {
        if dedup {
            if let VCodeConstantData::Generated(ref d) = data {
                if let Some(&c) = self.generated_uses.get(d) {
                    return c;
                }
                let key = d.clone();
                let c = self.constants.push(data);
                self.generated_uses.insert(key, c);
                return c;
            }
        }
        self.constants.push(data)
    }

    /// Return the number of constants inserted.
    pub fn len(&self) -> usize {
        self.constants.len()
    }

    /// Iterate over the `VCodeConstant` keys inserted in this structure.
    pub fn keys(&self) -> Keys<VCodeConstant> {
        self.constants.keys()
    }

    /// Iterate over the `VCodeConstant` keys and the data (as a byte slice) inserted in this
    /// structure.
    pub fn iter(&self) -> impl Iterator<Item = (VCodeConstant, &VCodeConstantData)> {
        self.constants.iter()
    }

    /// Returns the data associated with the specified constant.
    pub fn get(&self, c: VCodeConstant) -> &VCodeConstantData {
        &self.constants[c]
    }

    /// Checks if the given [VCodeConstantData] is registered as
    /// used by the pool.
    pub fn pool_uses(&self, constant: &VCodeConstantData) -> bool {
        match constant {
            VCodeConstantData::Pool(c, _) => self.pool_uses.contains_key(c),
            _ => false,
        }
    }
}

/// A use of a constant by one or more VCode instructions; see [VCodeConstants].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VCodeConstant(u32);
entity_impl!(VCodeConstant);

/// Identify the different types of constant that can be inserted into [VCodeConstants]. Tracking
/// these separately instead of as raw byte buffers allows us to avoid some duplication.
pub enum VCodeConstantData {
    /// A constant already present in the Cranelift IR
    /// [ConstantPool](crate::ir::constant::ConstantPool).
    Pool(Constant, ConstantData),
    /// A reference to a well-known constant value that is statically encoded within the compiler.
    WellKnown(&'static [u8]),
    /// A constant value generated during lowering; the value may depend on the instruction context
    /// which makes it difficult to de-duplicate--if possible, use other variants.
    Generated(ConstantData),
    /// A constant of at most 64 bits. These are deduplicated as
    /// well. Stored as a fixed-size array of `u8` so that we do not
    /// encounter endianness problems when cross-compiling.
    U64([u8; 8]),
}
impl VCodeConstantData {
    /// Retrieve the constant data as a byte slice.
    pub fn as_slice(&self) -> &[u8] {
        match self {
            VCodeConstantData::Pool(_, d) | VCodeConstantData::Generated(d) => d.as_slice(),
            VCodeConstantData::WellKnown(d) => d,
            VCodeConstantData::U64(value) => &value[..],
        }
    }

    /// Calculate the alignment of the constant data.
    pub fn alignment(&self) -> u32 {
        if self.as_slice().len() <= 8 { 8 } else { 16 }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use core::mem::size_of;

    #[test]
    fn size_of_constant_structs() {
        assert_eq!(size_of::<Constant>(), 4);
        assert_eq!(size_of::<VCodeConstant>(), 4);
        assert_eq!(size_of::<ConstantData>(), 3 * size_of::<usize>());
        assert_eq!(size_of::<VCodeConstantData>(), 4 * size_of::<usize>());
        assert_eq!(
            size_of::<PrimaryMap<VCodeConstant, VCodeConstantData>>(),
            3 * size_of::<usize>()
        );
        // TODO The VCodeConstants structure's memory size could be further optimized.
        // With certain versions of Rust, each `HashMap` in `VCodeConstants` occupied at
        // least 48 bytes, making an empty `VCodeConstants` cost 120 bytes.
    }
}

/// PLIRON (`PLIRON_COST_NOPAD`, default on since 2026-11-22, `=0` off): the
/// frequency-weighted cost leaves out alignment pads.
fn cost_nopad_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_COST_NOPAD").as_deref() != Ok("0"))
}

/// PLIRON (`PLIRON_DEADCONST`, default on since 2026-11-22, `=0` off): drop dead rematerializable defs
/// at emission (see the emission loop).
fn deadconst_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_DEADCONST").as_deref() != Ok("0"))
}

/// PLIRON (R10 audit): whether `EMITCSE` edit `it` (`Stack -> Reg(to)`)
/// will be rematerialized at emission rather than reloaded from its spill
/// slot. Checks `remat_def` directly instead of only `dead_slots`, because
/// a rematerializable vreg can share a spill slot with a plain vreg (leaving
/// the slot out of `dead_slots`).
#[doc(hidden)]
pub fn pliron_emitcse_is_remat_reload<I: MachInst>(
    insts: &[I],
    regalloc: &regalloc2::Output,
    remat_def: Option<&crate::FxHashMap<usize, usize>>,
    it: &InstOrEdit,
    to: PReg,
) -> bool {
    let (Some(m), InstOrEdit::Edit(edit)) = (remat_def, it) else {
        return false;
    };
    let edit_sz = core::mem::size_of::<(regalloc2::ProgPoint, Edit)>();
    if regalloc.edits.is_empty() || edit_sz == 0 {
        return false;
    }
    let base = regalloc.edits.as_ptr() as usize;
    let off = core::mem::offset_of!((regalloc2::ProgPoint, Edit), 1);
    let at = (*edit as *const Edit) as usize;
    let end = base + regalloc.edits.len() * edit_sz;
    if at < base + off || at >= end {
        return false;
    }
    let ei = (at - base - off) / edit_sz;
    regalloc
        .edit_vregs
        .get(ei)
        .copied()
        .flatten()
        .and_then(|v| m.get(&v.vreg()))
        .is_some_and(|&di| insts[di].rematerialize(Writable::from_reg(Reg::from(to))).is_some())
}

/// Self-test hook for `pliron-clif-opt/tests/r10_emitcse.rs` (cranelift-codegen's
/// own test binary requires workspace-external dev-deps).
#[doc(hidden)]
pub fn pliron_emitcse_shared_slot_selftest() -> (bool, bool, bool) {
    #[cfg(feature = "arm64")]
    let inst = crate::isa::aarch64::inst::Inst::MovWide {
        op: crate::isa::aarch64::inst::MoveWideOp::MovZ,
        rd: Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int))),
        imm: crate::isa::aarch64::inst::MoveWideConst { bits: 42, shift: 0 },
        size: crate::isa::aarch64::inst::OperandSize::Size64,
    };
    #[cfg(all(not(feature = "arm64"), feature = "x86"))]
    let inst = crate::isa::x64::Inst::imm(
        crate::isa::x64::OperandSize::Size32,
        42,
        Writable::from_reg(Reg::from(regalloc2::PReg::new(0, regalloc2::RegClass::Int))),
    );
    let slot = regalloc2::SpillSlot::new(0);
    let preg = regalloc2::PReg::new(0, regalloc2::RegClass::Int);
    let v_remat = regalloc2::VReg::new(10, regalloc2::RegClass::Int);
    let v_plain = regalloc2::VReg::new(11, regalloc2::RegClass::Int);
    let pp = regalloc2::ProgPoint::before(regalloc2::Inst::new(0));
    let edits = vec![
        (pp, Edit::Move { from: Allocation::stack(slot), to: Allocation::reg(preg) }),
        (pp, Edit::Move { from: Allocation::stack(slot), to: Allocation::reg(preg) }),
    ];
    let ra = regalloc2::Output {
        edits,
        edit_vregs: vec![Some(v_remat), Some(v_plain)],
        allocs: vec![],
        inst_alloc_offsets: vec![],
        num_spillslots: 1,
        debug_locations: vec![],
        stats: Default::default(),
    };
    let insts = vec![inst];
    let mut remat_def = crate::FxHashMap::default();
    remat_def.insert(v_remat.vreg(), 0usize);
    let it_remat = InstOrEdit::Edit(&ra.edits[0].1);
    let it_plain = InstOrEdit::Edit(&ra.edits[1].1);
    let outside = Edit::Move { from: Allocation::stack(slot), to: Allocation::reg(preg) };
    let it_out = InstOrEdit::Edit(&outside);
    (
        pliron_emitcse_is_remat_reload(&insts, &ra, Some(&remat_def), &it_remat, preg),
        pliron_emitcse_is_remat_reload(&insts, &ra, Some(&remat_def), &it_plain, preg),
        pliron_emitcse_is_remat_reload(&insts, &ra, Some(&remat_def), &it_out, preg),
    )
}

/// PLIRON (`PLIRON_EDITPAIR_SORT`): sort each run of consecutive spill
/// edits (reg -> slot, distinct slots) and each run of consecutive reload
/// edits (slot -> reg, distinct registers) in `items[..lim]` by slot, so
/// `EDITPAIR` meets adjacent slots as neighbours. Members of such a run
/// read nothing another member writes. Any other item (an instruction, a
/// reg-reg move, a slot-to-slot move) ends a run; runs longer than
/// `EPSORT_MAX` are left alone. Returns the number of runs reordered.
pub(crate) fn pliron_epsort_runs(items: &mut [InstOrEdit<'_>], lim: usize) -> usize {
    const EPSORT_MAX: usize = 32;
    // (is a spill, slot index, register)
    fn kind(it: &InstOrEdit<'_>) -> Option<(bool, usize, PReg)> {
        let InstOrEdit::Edit(Edit::Move { from, to }) = it else {
            return None;
        };
        match (from.as_reg(), to.as_reg()) {
            (Some(f), None) => Some((true, to.as_stack()?.index(), f)),
            (None, Some(t)) => Some((false, from.as_stack()?.index(), t)),
            _ => None,
        }
    }
    let lim = items.len().min(lim);
    let mut sorted_runs = 0;
    let mut i = 0usize;
    while i < lim {
        let Some((dir, _, _)) = kind(&items[i]) else {
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while j < lim && kind(&items[j]).map(|k| k.0) == Some(dir) {
            j += 1;
        }
        let n = j - i;
        if (2..=EPSORT_MAX).contains(&n) {
            let keys: SmallVec<[(usize, PReg); EPSORT_MAX]> = items[i..j]
                .iter()
                .map(|it| {
                    let (_, s, r) = kind(it).unwrap();
                    (s, r)
                })
                .collect();
            let distinct = (0..n).all(|a| {
                (a + 1..n).all(|b| {
                    if dir {
                        keys[a].0 != keys[b].0
                    } else {
                        keys[a].1 != keys[b].1
                    }
                })
            });
            let sorted = keys.windows(2).all(|w| w[0].0 <= w[1].0);
            if distinct && !sorted {
                items[i..j].sort_by_key(|it| kind(it).unwrap().1);
                sorted_runs += 1;
            }
        }
        i = j;
    }
    sorted_runs
}

/// PLIRON: unit checks of [`pliron_epsort_runs`], run by
/// `pliron-clif-opt/tests/editpair_sort.rs` (this vendored crate's own
/// tests do not run: it is not a workspace member). Panics on a failure.
#[doc(hidden)]
pub fn pliron_epsort_selftest() {
    use regalloc2::{Allocation, Edit, Inst, InstOrEdit, PReg, RegClass, SpillSlot};

    fn r(n: usize) -> Allocation {
        Allocation::reg(PReg::new(n, RegClass::Int))
    }
    fn s(n: usize) -> Allocation {
        Allocation::stack(SpillSlot::new(n))
    }
    fn mv(from: Allocation, to: Allocation) -> Edit {
        Edit::Move { from, to }
    }
    /// The slot (spill: `to`, reload: `from`) of each edit, `None` for
    /// an instruction or a reg-reg move.
    fn slots(items: &[InstOrEdit<'_>]) -> Vec<Option<usize>> {
        items
            .iter()
            .map(|it| match it {
                InstOrEdit::Edit(Edit::Move { from, to }) => {
                    to.as_stack().or(from.as_stack()).map(|x| x.index())
                }
                InstOrEdit::Inst(_) => None,
            })
            .collect()
    }

    fn spill_run_sorted_by_slot() {
        let e = [mv(r(7), s(10)), mv(r(1), s(6)), mv(r(5), s(11)), mv(r(3), s(4))];
        let mut items: Vec<InstOrEdit> = e.iter().map(InstOrEdit::Edit).collect();
        assert_eq!(pliron_epsort_runs(&mut items, usize::MAX), 1);
        assert_eq!(slots(&items), [Some(4), Some(6), Some(10), Some(11)]);
        // Each register still goes to its own slot.
        let InstOrEdit::Edit(Edit::Move { from, .. }) = items[0] else { panic!() };
        assert_eq!(*from, r(3));
    }

    fn reload_run_sorted_and_runs_split_by_moves_and_insts() {
        let e = [
            mv(s(9), r(1)),
            mv(s(3), r(2)),
            mv(r(2), r(4)), // reg-reg move: ends the run, stays in place
            mv(s(8), r(5)),
            mv(s(2), r(6)),
            mv(r(7), s(12)), // a spill after reloads: its own run
        ];
        let mut items: Vec<InstOrEdit> = e.iter().map(InstOrEdit::Edit).collect();
        items.insert(5, InstOrEdit::Inst(Inst::new(0)));
        assert_eq!(pliron_epsort_runs(&mut items, usize::MAX), 2);
        assert_eq!(
            slots(&items),
            [Some(3), Some(9), None, Some(2), Some(8), None, Some(12)]
        );
    }

    fn duplicate_slot_or_register_is_left_alone() {
        // Two spills to one slot: the later store wins, keep the order.
        let e = [mv(r(1), s(5)), mv(r(2), s(5)), mv(r(3), s(1))];
        let mut items: Vec<InstOrEdit> = e.iter().map(InstOrEdit::Edit).collect();
        assert_eq!(pliron_epsort_runs(&mut items, usize::MAX), 0);
        assert_eq!(slots(&items), [Some(5), Some(5), Some(1)]);
        // Two reloads into one register: the later load wins.
        let e = [mv(s(5), r(1)), mv(s(2), r(1))];
        let mut items: Vec<InstOrEdit> = e.iter().map(InstOrEdit::Edit).collect();
        assert_eq!(pliron_epsort_runs(&mut items, usize::MAX), 0);
        assert_eq!(slots(&items), [Some(5), Some(2)]);
    }

    fn limit_bounds_the_run() {
        let e = [mv(r(1), s(9)), mv(r(2), s(3)), mv(r(3), s(1))];
        let mut items: Vec<InstOrEdit> = e.iter().map(InstOrEdit::Edit).collect();
        // Only the first two items are before the tail-dup copies.
        assert_eq!(pliron_epsort_runs(&mut items, 2), 1);
        assert_eq!(slots(&items), [Some(3), Some(9), Some(1)]);
    }
    spill_run_sorted_by_slot();
    reload_run_sorted_and_runs_split_by_moves_and_insts();
    duplicate_slot_or_register_is_left_alone();
    limit_bounds_the_run();
}
